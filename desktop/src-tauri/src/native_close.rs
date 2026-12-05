//! Decisions for one native window, before any session or registry discard.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, WebviewWindow};

use crate::{last_window, AppState};

#[derive(Default)]
pub(crate) struct NativeCloses {
    windows: Mutex<HashMap<String, NativeWindow>>,
    closing: AtomicUsize,
}

struct Closing<'a>(&'a AtomicUsize);
impl Drop for Closing<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct NativeWindow {
    identity: String,
    pending: Option<Pending>,
}

#[derive(Clone)]
struct Pending {
    decision: Decision,
    native_window: String,
    occupancy: String,
    reading: last_window::Reading,
    exit: Option<chan_server::NativeTerminalClaim>,
    page: Option<crate::serve::PageReading>,
}

impl Pending {
    fn current(
        &self,
        occupancy: &str,
        reading: Option<last_window::Reading>,
        exit: Option<&chan_server::NativeTerminalClaim>,
    ) -> bool {
        self.occupancy == occupancy
            && reading == Some(self.reading)
            && self
                .exit
                .as_ref()
                .is_none_or(|expected| exit == Some(expected))
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Decision {
    pub(crate) id: String,
    pub(crate) last_shown: bool,
    pub(crate) other_sessions: usize,
    terminal_exit: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MovedTerminal {
    session: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Answer {
    Closed,
    Kept,
    Stale,
}

impl NativeCloses {
    pub(crate) fn closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst) > 0
    }

    fn hold_exit(&self) -> Closing<'_> {
        self.closing.fetch_add(1, Ordering::SeqCst);
        Closing(&self.closing)
    }

    /// Called before build/navigation. A destroy retires the identity, so a
    /// later surface at the same label cannot answer the old surface's question.
    pub(crate) fn identity(&self, label: &str) -> String {
        self.windows
            .lock()
            .unwrap()
            .entry(label.to_owned())
            .or_insert_with(|| NativeWindow {
                identity: uuid::Uuid::new_v4().to_string(),
                pending: None,
            })
            .identity
            .clone()
    }

    pub(crate) fn forget(&self, label: &str) {
        self.windows.lock().unwrap().remove(label);
    }

    fn prepare(
        &self,
        label: &str,
        occupancy: String,
        reading: last_window::Reading,
        exit: Option<chan_server::NativeTerminalClaim>,
        page: Option<crate::serve::PageReading>,
    ) -> Decision {
        let native_window = self.identity(label);
        let decision = Decision {
            id: uuid::Uuid::new_v4().to_string(),
            last_shown: reading.others_shown == 0,
            other_sessions: reading.live.saturating_sub(reading.own),
            terminal_exit: exit.is_some(),
        };
        let pending = Pending {
            decision: decision.clone(),
            native_window,
            occupancy,
            reading,
            exit,
            page,
        };
        if let Some(window) = self.windows.lock().unwrap().get_mut(label) {
            window.pending = Some(pending);
        }
        decision
    }

    fn take(&self, label: &str, id: &str) -> Option<Pending> {
        let mut windows = self.windows.lock().unwrap();
        let window = windows.get_mut(label)?;
        let pending = window.pending.as_ref()?;
        if pending.decision.id != id || pending.native_window != window.identity {
            return None;
        }
        window.pending.take()
    }
}

pub(crate) fn eligible_terminal(record: &chan_server::WindowRecord) -> bool {
    record.kind == chan_server::WindowKind::Terminal
        && record.origin.is_native()
        && !record.control
        && record.tmux.is_none()
        && !record.hidden
}

fn pending_exit(state: &AppState, label: &str) -> Option<chan_server::NativeTerminalClaim> {
    let claim = if let Some(id) = label.strip_prefix("local::") {
        state.embedded()?.native_terminal_claim(id)?
    } else {
        state
            .devserver_feed
            .record_for_native_label(label)?
            .1
            .native_terminal?
    };
    (claim.pending.is_some()
        && !claim.kept
        && claim.native_window == state.native_closes.identity(label))
    .then_some(claim)
}

pub(crate) fn prepare(
    app: &AppHandle,
    label: &str,
    occupancy: String,
    terminal_exit: bool,
) -> Result<Option<Decision>, String> {
    prepare_with_page(app, label, occupancy, terminal_exit, None)
}

fn prepare_with_page(
    app: &AppHandle,
    label: &str,
    occupancy: String,
    terminal_exit: bool,
    page: Option<crate::serve::PageReading>,
) -> Result<Option<Decision>, String> {
    // The separate terminal application keeps its process-owned lifecycle.
    if !crate::serve::is_workspace_webview_label(label) && !label.starts_with("control-terminal-") {
        return Ok(None);
    }
    let state = app.state::<Arc<AppState>>();
    let reading = last_window::read_close(app, &state, label)
        .ok_or_else(|| "the native window is no longer shown".to_string())?;
    let exit = if terminal_exit {
        let Some(exit) = pending_exit(&state, label) else {
            return Ok(None);
        };
        Some(exit)
    } else {
        None
    };
    Ok(Some(
        state
            .native_closes
            .prepare(label, occupancy, reading, exit, page),
    ))
}

pub(crate) async fn answer(
    app: AppHandle,
    window: WebviewWindow,
    id: &str,
    occupancy: &str,
    close: bool,
    moved: Option<MovedTerminal>,
) -> Result<Answer, String> {
    let state = Arc::clone(app.state::<Arc<AppState>>().inner());
    let label = window.label().to_owned();
    let Some(pending) = state.native_closes.take(&label, id) else {
        return Ok(Answer::Stale);
    };
    // Both Keep and Close belong to the page and actual native reading that
    // asked. A new shell, replacement surface, hide or changed consequence
    // needs a new decision, never a reused Close and Quit answer.
    if !pending.current(
        occupancy,
        last_window::read_close(&app, &state, &label),
        pending_exit(&state, &label).as_ref(),
    ) {
        return Ok(Answer::Stale);
    }
    // An owner can destroy the surface while its asynchronous teardown is
    // still running. Hold Tauri's implicit exit until cleanup finishes; an
    // explicit app quit still follows its existing confirmed shutdown path.
    let _closing = (close && pending.decision.last_shown).then(|| state.native_closes.hold_exit());
    if let Some(exit) = pending.exit {
        let applied = if let Some(window_id) = label.strip_prefix("local::") {
            state
                .embedded()
                .ok_or("local library unavailable")?
                .answer_native_terminal_exit(window_id, &exit, !close)?
        } else {
            let (devserver_id, record) = state
                .devserver_feed
                .record_for_native_label(&label)
                .ok_or("window owner changed")?;
            let snapshot = state.devserver_feed.native_terminal_snapshot(&record)?;
            if close {
                close_remote_window(&state, &devserver_id, &record, Some(&exit)).await?
            } else {
                let conn = state
                    .devservers
                    .get(&devserver_id)
                    .ok_or("window owner disconnected")?;
                let applied =
                    crate::devserver::answer_native_terminal_exit(&conn, &record, &exit, true)
                        .await?;
                if applied {
                    let mut kept = exit.clone();
                    kept.kept = true;
                    // The server accepted Keep for this exact exit. A new feed
                    // incarnation still wins if it arrived while HTTP answered.
                    state
                        .devserver_feed
                        .set_native_terminal(&snapshot, &record, Some(kept))?;
                }
                applied
            }
        };
        if !applied {
            return Ok(Answer::Stale);
        }
        if close {
            // The owner already removed the exact row. Its feed also closes
            // this surface; destroy directly so a missed frame cannot delay it.
            window.destroy().map_err(|error| error.to_string())?;
            if pending.decision.last_shown {
                quit_after_close(&app);
            }
            return Ok(Answer::Closed);
        }
        return Ok(Answer::Kept);
    }
    if !close {
        return Ok(Answer::Kept);
    }
    if let Some(moved) = moved {
        if let Some(window_id) = label.strip_prefix("local::") {
            state
                .embedded()
                .ok_or("local library unavailable")?
                .prepare_window_move_close(window_id, moved.session.as_deref())?;
        } else if let Some((devserver_id, record)) =
            state.devserver_feed.record_for_native_label(&label)
        {
            let conn = state
                .devservers
                .get(&devserver_id)
                .ok_or("window owner disconnected")?;
            crate::devserver::prepare_window_move_close(&conn, &record, moved.session.as_deref())
                .await?;
        }
    }
    // The final shown remote surface cannot rely on a process-local retry
    // surviving quit. Complete its owning DELETE before normal shutdown.
    let page = pending.page.unwrap_or(crate::serve::PageReading::Other);
    if pending.decision.last_shown
        && label.starts_with("lib-")
        && page == crate::serve::PageReading::Other
    {
        let (devserver_id, record) = state
            .devserver_feed
            .record_for_native_label(&label)
            .ok_or("window owner changed")?;
        close_remote_window(&state, &devserver_id, &record, None).await?;
        window.destroy().map_err(|error| error.to_string())?;
        quit_after_close(&app);
        return Ok(Answer::Closed);
    }
    // Admission is complete. Registry/blob cleanup remains with its existing
    // local owner or the remote pending-delete path.
    crate::close_window_with_page(app.clone(), window, Some(page)).await?;
    if pending.decision.last_shown {
        quit_after_close(&app);
    }
    Ok(Answer::Closed)
}

pub(super) async fn close_remote_window(
    state: &AppState,
    devserver_id: &str,
    record: &chan_server::WindowRecord,
    exit: Option<&chan_server::NativeTerminalClaim>,
) -> Result<bool, String> {
    let conn = state
        .devservers
        .get(devserver_id)
        .ok_or("window owner disconnected")?;
    if let Some(exit) = exit {
        if !crate::devserver::answer_native_terminal_exit(&conn, record, exit, false).await? {
            return Ok(false);
        }
    } else {
        crate::devserver::discard_library_window(&conn, &record.window_id).await?;
    }
    // Bury before recording the landed close: feed settlement removes pending
    // deletes before publishing its new snapshot. The current view must still
    // suppress its old snapshot after that removal, including during shutdown.
    if let Some(view) = state
        .devserver_watcher_views
        .lock()
        .unwrap()
        .get(devserver_id)
    {
        view.bury(&crate::window_watcher::native_label(record));
    }
    state
        .pending_window_deletes
        .record_landed(devserver_id, record);
    Ok(true)
}

fn quit_after_close(app: &AppHandle) {
    let _ = crate::begin_normal_shutdown(app.clone(), crate::ShutdownAction::Exit(0));
}

/// A connecting/control page has no SPA modal. The same native decision is
/// answered through a safe native dialog, with navigation checked again too.
pub(crate) fn request_without_page(app: &AppHandle, label: &str, page: crate::serve::PageReading) {
    let occupancy = format!("page:{page:?}");
    let decision = match prepare_with_page(app, label, occupancy.clone(), false, Some(page)) {
        Ok(Some(decision)) => decision,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, "native close preparation failed");
            show_close_error(app, &error);
            return;
        }
    };
    let app_answer = app.clone();
    let label = label.to_owned();
    let last = decision.last_shown;
    let other_sessions = decision.other_sessions;
    let finish = move |close| {
        if crate::serve::read_page(&app_answer, &label) != page {
            return;
        }
        let Some(window) = app_answer.get_webview_window(&label) else {
            return;
        };
        tauri::async_runtime::spawn(async move {
            if let Err(error) = answer(
                app_answer.clone(),
                window,
                &decision.id,
                &occupancy,
                close,
                None,
            )
            .await
            {
                tracing::warn!(%error, "native close answer failed");
                show_close_error(&app_answer, &error);
            }
        });
    };
    if last {
        crate::native_dialog::close_window(app, &format!(
            "This is chan's last shown window. Closing it quits chan and ends {other_sessions} other live terminal sessions owned by this app."
        ), finish);
    } else {
        finish(true);
    }
}

fn show_close_error(app: &AppHandle, error: &str) {
    use tauri_plugin_dialog::DialogExt;
    app.dialog()
        .message(format!(
            "Window could not be closed: {error}. Try again when its owner is available."
        ))
        .title("Close Window")
        .show(|_| {});
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(others_shown: usize, live: usize, own: usize) -> last_window::Reading {
        last_window::Reading {
            others_shown,
            live,
            own,
        }
    }

    #[test]
    fn native_close_questions_include_zero_and_only_count_other_process_owned_sessions() {
        let closes = NativeCloses::default();
        let zero = closes.prepare("local::w", "empty".into(), reading(0, 0, 0), None, None);
        assert!(zero.last_shown);
        assert_eq!(zero.other_sessions, 0);
        let hidden = closes.prepare("local::w", "empty".into(), reading(0, 5, 2), None, None);
        assert!(hidden.last_shown);
        assert_eq!(hidden.other_sessions, 3);
        assert!(
            !closes
                .prepare("local::w", "empty".into(), reading(1, 5, 2), None, None)
                .last_shown
        );
    }

    #[test]
    fn native_close_preserves_the_connecting_page_disposition() {
        let closes = NativeCloses::default();
        for others in [0, 1] {
            let decision = closes.prepare(
                "lib-owner::w",
                "page:Connecting".into(),
                reading(others, 0, 0),
                None,
                Some(crate::serve::PageReading::Connecting),
            );
            let pending = closes.take("lib-owner::w", &decision.id).unwrap();
            assert_eq!(pending.page, Some(crate::serve::PageReading::Connecting));
        }
        let source = include_str!("native_close.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(source
            .contains("match prepare_with_page(app, label, occupancy.clone(), false, Some(page))"));
        assert!(source.contains("crate::close_window_with_page(app.clone(), window, Some(page))"));
        assert!(
            source.contains("&& page == crate::serve::PageReading::Other"),
            "only a live page may discard its remote row before quitting"
        );
    }

    #[test]
    fn native_close_answers_are_once_only_and_do_not_survive_supersession_or_rebuild() {
        let closes = NativeCloses::default();
        let first = closes.prepare("local::w", "pane-a".into(), reading(0, 0, 0), None, None);
        let second = closes.prepare("local::w", "pane-b".into(), reading(0, 0, 0), None, None);
        assert!(closes.take("local::w", &first.id).is_none());
        assert_eq!(
            closes.take("local::w", &second.id).unwrap().occupancy,
            "pane-b"
        );
        assert!(closes.take("local::w", &second.id).is_none());
        let old = closes.prepare("local::w", "pane-b".into(), reading(0, 0, 0), None, None);
        let identity = closes.identity("local::w");
        closes.forget("local::w");
        assert_ne!(closes.identity("local::w"), identity);
        assert!(closes.take("local::w", &old.id).is_none());
    }

    #[test]
    fn native_close_both_answers_require_current_occupancy_visibility_count_and_exit() {
        let closes = NativeCloses::default();
        let claim = chan_server::NativeTerminalClaim {
            native_window: closes.identity("local::w"),
            active: None,
            pending: Some(chan_server::NativeTerminalExit {
                session: "shell".into(),
                generation: 1,
            }),
            kept: false,
        };
        let decision = closes.prepare(
            "local::w",
            "pane".into(),
            reading(0, 3, 0),
            Some(claim.clone()),
            None,
        );
        let pending = closes.take("local::w", &decision.id).unwrap();
        assert!(pending.current("pane", Some(reading(0, 3, 0)), Some(&claim)));
        assert!(!pending.current("new pane", Some(reading(0, 3, 0)), Some(&claim)));
        assert!(!pending.current("pane", None, Some(&claim)));
        for changed in [reading(1, 3, 0), reading(0, 4, 0), reading(0, 3, 1)] {
            assert!(!pending.current("pane", Some(changed), Some(&claim)));
        }
        assert!(!pending.current("pane", Some(reading(0, 3, 0)), None));
        let mut next = claim.clone();
        next.pending.as_mut().unwrap().generation += 1;
        assert!(!pending.current("pane", Some(reading(0, 3, 0)), Some(&next)));
        next = claim.clone();
        next.native_window = "replacement native surface".into();
        assert!(!pending.current("pane", Some(reading(0, 3, 0)), Some(&next)));
        next = claim;
        next.kept = true;
        assert!(!pending.current("pane", Some(reading(0, 3, 0)), Some(&next)));
    }
}
