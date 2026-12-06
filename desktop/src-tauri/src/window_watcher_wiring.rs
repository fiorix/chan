//! Binds the surface-agnostic window-watcher core ([`crate::window_watcher`])
//! to the live desktop: the local library's in-process window feed and the
//! Tauri native-window surface.
//!
//! [`spawn_local_window_watcher`] runs one [`watch_loop`] for the embedded
//! local library (`"local"`). The feed snapshots
//! [`EmbeddedServer::assemble_window_records`](crate::embedded::EmbeddedServer::assemble_window_records)
//! and wakes on its aggregate change `Notify`; the surface opens windows
//! through [`serve::open_watched_local_window`] (the shared SPA builder) and
//! closes them by destroying the Tauri window. The watcher is inert until a
//! local window is minted (an empty registry reconciles to nothing); routing
//! the window-creation paths through the registry mint makes it the SOLE driver
//! of local windows, so reconnect/relaunch cannot duplicate windows and is
//! unreachable by construction.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chan_server::WindowRecord;
use tauri::{AppHandle, Emitter, Manager, Runtime, WebviewWindow};
use tokio::sync::{watch, Notify};

use crate::connection_health::{Clock, ConnectionReading, ProbePace, SystemClock};
use crate::devserver::{ConnectionRows, DevserverConn};
use crate::window_watcher::{
    native_label, watch_loop, NativeSurface, PendingDeleteAttempt, PendingDeleteState, PendingHide,
    PendingHideState, WatchLoopStop, WatcherViewState, WindowFeed,
};
use crate::{serve, AppState};

/// Library id of the embedded local-disk library.
const LOCAL_LIBRARY_ID: &str = "local";

pub(crate) fn request_devserver_reload(
    label: &str,
    connected: bool,
    view: Option<&WatcherViewState>,
) -> bool {
    connected && view.is_some_and(|view| view.request_reload(label))
}

async fn prepare_remote_navigation(
    resolve: impl std::future::Future<Output = Result<String, String>>,
    install: impl FnOnce() -> Result<(), String>,
) -> Result<String, String> {
    let url = resolve.await?;
    install()?;
    Ok(url)
}

/// How a devserver watcher should stop. Disconnect closes that devserver's
/// native windows; the control-exit path preserves ordinary windows for
/// reconnect and closes tmux windows, whose feed connection is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DevserverWatcherStop {
    Running,
    RetireKeepWindows,
    CloseWindows,
}

impl DevserverWatcherStop {
    pub(crate) fn is_stopped(self) -> bool {
        self != Self::Running
    }

    fn watch_loop_stop(self) -> Option<WatchLoopStop> {
        match self {
            Self::Running => None,
            Self::RetireKeepWindows => Some(WatchLoopStop::KeepWindows),
            Self::CloseWindows => Some(WatchLoopStop::CloseWindows),
        }
    }
}

/// How a watched window opens its SPA -- the only library-specific bit of the
/// otherwise surface-agnostic [`TauriNativeSurface`]. Local windows load the
/// in-process loopback library; remote windows load a connected devserver's SPA
/// at `host:port` (through the connecting screen, since the remote may be down).
enum WindowOpener {
    Local {
        addr: SocketAddr,
    },
    Remote {
        /// The devserver this watcher serves; navigation URLs resolve through
        /// it at open/retarget time (`devserver::window_navigation_url`).
        conn: crate::devserver::DevserverConn,
    },
}

impl WindowOpener {
    fn is_gateway(&self) -> bool {
        matches!(self, WindowOpener::Remote { conn } if conn.gateway.is_some())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteLaunchKey {
    prefix: String,
    /// Raw-tunnel devservers only: their per-tenant token is stable, and a
    /// rotation (devserver restart) invalidates the loaded page, so it forces
    /// a retarget. Gateway windows blank this field because their standing
    /// authentication is the opaque devserver-gate cookie; a token change in
    /// the feed must not trigger navigation for that session.
    token: String,
    kind: chan_server::WindowKind,
    workspace_path: Option<String>,
    ordinal: u32,
    tmux: bool,
}

impl RemoteLaunchKey {
    fn from_record(record: &WindowRecord, gateway: bool) -> Self {
        Self {
            prefix: record.prefix.clone(),
            token: if gateway {
                String::new()
            } else {
                record.token.clone()
            },
            kind: record.kind,
            workspace_path: record.workspace_path.clone(),
            ordinal: record.ordinal,
            tmux: record.tmux.is_some(),
        }
    }
}

/// The local library's window-set feed, read in-process from the embedded host.
struct LocalWindowFeed {
    state: Arc<AppState>,
    /// The aggregate change signal, captured once at spawn (a stable `Arc` the
    /// host re-hands on every call, so capturing it once is sufficient).
    change: Arc<Notify>,
}

impl WindowFeed for LocalWindowFeed {
    fn snapshot(&self) -> Vec<WindowRecord> {
        // LOCAL records only (`local_window_records`): the merged launcher set
        // includes devserver windows, but the LOCAL native watcher must only
        // reconcile LOCAL windows -- devserver windows are driven by their own
        // per-devserver watcher -- else the local reconcile would try to open
        // remote records via the local opener (and trip its same-library assert).
        self.state
            .embedded()
            .map(|embedded| embedded.local_window_records())
            .unwrap_or_default()
    }

    fn change_notify(&self) -> Arc<Notify> {
        self.change.clone()
    }
}

const RETRY_NUDGE: Duration = Duration::from_secs(15);

type BuildCompletion = serve::WindowBuildCompletion;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LaunchPhase {
    InFlight,
    Waiting,
    Applied,
}

/// Why the watcher dispatches a retarget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Retarget {
    /// The user's Reload.
    Requested,
    /// A target the window has not been sent to: a changed launch key, or a
    /// window this watcher has no attempt for.
    Changed,
    /// A waiting attempt whose dispatch deadline passed.
    Retry,
}

impl Retarget {
    /// Whether the navigation shows and raises the window. A try of the
    /// timer is quiet: it never raises a window or takes its focus.
    fn raises(self) -> bool {
        self != Retarget::Retry
    }
}

struct RemoteLaunch {
    key: RemoteLaunchKey,
    /// The key handed to this webview's open or last settled navigation.
    /// Unknown for a kept window until this watcher navigates it.
    loaded: Option<RemoteLaunchKey>,
    attempted_at: tokio::time::Instant,
    phase: LaunchPhase,
}

impl RemoteLaunch {
    fn retry_deadline(&self, now: tokio::time::Instant) -> Option<tokio::time::Instant> {
        let deadline = self.attempted_at + RETRY_NUDGE;
        match self.phase {
            LaunchPhase::Applied => None,
            // The completion wakes the loop if it finishes past this deadline.
            LaunchPhase::InFlight if deadline <= now => None,
            LaunchPhase::InFlight | LaunchPhase::Waiting => Some(deadline),
        }
    }

    fn should_retry(&self, next: &RemoteLaunchKey) -> bool {
        self.retry(next).is_some()
    }

    fn retry(&self, next: &RemoteLaunchKey) -> Option<Retarget> {
        if self.key != *next {
            Some(Retarget::Changed)
        } else if self.phase == LaunchPhase::Waiting
            && tokio::time::Instant::now() >= self.attempted_at + RETRY_NUDGE
        {
            Some(Retarget::Retry)
        } else {
            None
        }
    }
}

#[derive(Default)]
struct Launches {
    entries: HashMap<String, RemoteLaunch>,
    retired: Option<WatchLoopStop>,
    kept_builds: HashSet<String>,
}

impl Launches {
    fn retry_deadline(&self) -> Option<tokio::time::Instant> {
        let now = tokio::time::Instant::now();
        self.entries
            .values()
            .filter_map(|entry| entry.retry_deadline(now))
            .min()
    }

    fn retire(&mut self, stop: WatchLoopStop) {
        self.retired = Some(stop);
        if stop == WatchLoopStop::KeepWindows {
            self.kept_builds = self
                .entries
                .iter()
                .filter(|(_, entry)| !entry.key.tmux)
                .map(|(label, _)| label.clone())
                .collect();
        }
        self.entries.clear();
    }
}

/// Tracks native builds and retains failed attempts until their retry deadline.
#[derive(Clone)]
struct WindowBuilds {
    pending: Arc<Mutex<Launches>>,
    nudge: Arc<Notify>,
    view: Arc<WatcherViewState>,
}

impl WindowBuilds {
    fn new(nudge: Arc<Notify>, view: Arc<WatcherViewState>) -> Self {
        Self {
            pending: Arc::new(Mutex::new(Launches::default())),
            nudge,
            view,
        }
    }

    fn begin(&self, record: &WindowRecord, gateway: bool) -> bool {
        let label = native_label(record);
        let key = RemoteLaunchKey::from_record(record, gateway);
        let mut pending = self.pending.lock().unwrap();
        if pending.retired.is_some()
            || pending
                .entries
                .get(&label)
                .is_some_and(|entry| !entry.should_retry(&key))
        {
            return false;
        }
        pending.entries.insert(
            label,
            RemoteLaunch {
                key,
                loaded: None,
                attempted_at: tokio::time::Instant::now(),
                phase: LaunchPhase::InFlight,
            },
        );
        true
    }

    fn remove(&self, label: &str) {
        self.pending.lock().unwrap().entries.remove(label);
    }

    fn contains(&self, label: &str) -> bool {
        self.pending
            .lock()
            .unwrap()
            .entries
            .get(label)
            .is_some_and(|entry| entry.phase == LaunchPhase::InFlight)
    }

    fn open_labels(&self, prefix: &str, mut built: HashSet<String>) -> HashSet<String> {
        let mut pending = self.pending.lock().unwrap();
        pending.entries.retain(|label, _| !built.contains(label));
        built.extend(
            pending
                .entries
                .iter()
                .filter(|(label, entry)| {
                    label.starts_with(prefix) && entry.phase == LaunchPhase::InFlight
                })
                .map(|(label, _)| label.clone()),
        );
        built
    }

    fn retry(&self) {
        self.view.wake();
    }

    fn complete(&self, label: &str, result: Result<(), String>) {
        let error = match result {
            // Only a devserver watcher retires, and its builds settle through
            // `remote_completion`, which acts on what landing answers.
            Ok(()) => {
                self.land(label);
                return;
            }
            Err(error) => error,
        };
        let mut pending = self.pending.lock().unwrap();
        if pending.retired.is_some() {
            return;
        }
        let Some(attempt) = pending.entries.get_mut(label) else {
            return;
        };
        attempt.phase = LaunchPhase::Waiting;
        drop(pending);
        tracing::warn!(window = %label, %error, "window watcher: opening a window failed");
        self.retry();
    }

    /// Settle a build whose window now exists. False when the watcher no
    /// longer wants that window: a disconnect retired it first, and its
    /// sweep closed the windows before this one existed. Ordinary windows
    /// can survive a keep-windows stop; tmux windows require a live feed.
    fn land(&self, label: &str) -> bool {
        let mut pending = self.pending.lock().unwrap();
        if pending.retired.is_some() {
            return pending.kept_builds.remove(label);
        }
        let wanted = pending.entries.remove(label).is_some();
        drop(pending);
        self.nudge.notify_waiters();
        wanted
    }

    fn completion(&self, label: String) -> BuildCompletion {
        let builds = self.clone();
        Box::new(move |result| builds.complete(&label, result))
    }

    /// The completion of a remote build. It runs on the main thread once the
    /// builder installed the window or failed; `destroy` removes an installed
    /// window the watcher no longer wants.
    fn remote_completion(
        &self,
        label: String,
        fail: impl FnOnce(String) + Send + 'static,
        destroy: impl FnOnce() + Send + 'static,
    ) -> BuildCompletion {
        let builds = self.clone();
        Box::new(move |result| match result {
            Ok(()) => {
                if !builds.land(&label) {
                    destroy();
                }
            }
            Err(error) => fail(error),
        })
    }
}

#[derive(Default)]
struct RemoteLaunches(Mutex<Launches>);

/// Match a live holder list against this desktop's page claim. An older feed
/// without a list, or a desktop whose claim could not be minted, falls back
/// to the record's any-socket reading.
fn holds_window(record: &WindowRecord, tag: Option<&str>) -> bool {
    match (record.holders.as_deref(), tag) {
        (Some(holders), Some(tag)) => holders.iter().any(|holder| holder.as_str() == tag),
        _ => record.connected,
    }
}

impl RemoteLaunches {
    fn retarget(&self, record: &WindowRecord, gateway: bool, reload: bool) -> Option<Retarget> {
        let label = native_label(record);
        let next = RemoteLaunchKey::from_record(record, gateway);
        let state = self.0.lock().unwrap();
        if state.retired.is_some() {
            return None;
        }
        if reload {
            return Some(Retarget::Requested);
        }
        match state.entries.get(&label) {
            Some(entry) => entry.retry(&next),
            None => Some(Retarget::Changed),
        }
    }

    /// Whether a refresh dispatches a retarget, and why. `present` says
    /// whether the window's webview exists. A window still being built has
    /// none: its build owns it, and the pass after the build lands retargets
    /// it if the key moved, so no attempt is ever dispatched at an absent
    /// webview.
    ///
    /// A try of the timer ends without dispatch only when this webview was
    /// loaded with the attempt's key and its tag is among the record's live
    /// holders. A feed without a list or a desktop without a tag falls back
    /// to `connected`. Another client's socket alone cannot end this retry.
    fn admit(
        &self,
        record: &WindowRecord,
        gateway: bool,
        reload: bool,
        present: bool,
    ) -> Option<Retarget> {
        if !present {
            return None;
        }
        let retarget = self.retarget(record, gateway, reload)?;
        if retarget == Retarget::Retry
            && holds_window(record, serve::desktop_holder_tag())
            && self.apply_if_loaded(record, gateway)
        {
            return None;
        }
        Some(retarget)
    }

    /// End a waiting attempt only if this webview was loaded with its key.
    fn apply_if_loaded(&self, record: &WindowRecord, gateway: bool) -> bool {
        let next = RemoteLaunchKey::from_record(record, gateway);
        let mut state = self.0.lock().unwrap();
        if let Some(attempt) = state.entries.get_mut(&native_label(record)) {
            if attempt.key == next
                && attempt.phase == LaunchPhase::Waiting
                && attempt.loaded.as_ref() == Some(&next)
            {
                attempt.phase = LaunchPhase::Applied;
                return true;
            }
        }
        false
    }

    fn begin_remote(
        &self,
        record: &WindowRecord,
        gateway: bool,
        retarget: bool,
        tickets: &serve::RetargetTickets,
    ) -> Option<serve::RetargetTicket> {
        let label = native_label(record);
        let ticket = retarget.then(|| tickets.begin(&label));
        // Reserve the deadline before URL resolution so completion order cannot
        // move an attempt's next eligible dispatch behind another window's.
        let remember = || {
            let mut state = self.0.lock().unwrap();
            if state.retired.is_some() {
                return;
            }
            let key = RemoteLaunchKey::from_record(record, gateway);
            let loaded = state
                .entries
                .get(&label)
                .and_then(|entry| entry.loaded.clone());
            state.entries.insert(
                label.clone(),
                RemoteLaunch {
                    loaded: if retarget { loaded } else { Some(key.clone()) },
                    key,
                    attempted_at: tokio::time::Instant::now(),
                    phase: if retarget {
                        LaunchPhase::InFlight
                    } else {
                        LaunchPhase::Applied
                    },
                },
            );
        };
        if let Some(ticket) = &ticket {
            tickets.with_current(ticket, remember);
        } else {
            remember();
        }
        ticket
    }

    fn forget(&self, label: &str) {
        self.0.lock().unwrap().entries.remove(label);
    }

    fn wait(&self, label: &str, builds: &WindowBuilds) {
        let mut state = self.0.lock().unwrap();
        let Some(attempt) = state.entries.get_mut(label) else {
            return;
        };
        attempt.phase = LaunchPhase::Waiting;
        drop(state);
        builds.retry();
    }

    fn fail(
        &self,
        label: &str,
        retarget: bool,
        tickets: &serve::RetargetTickets,
        ticket: Option<&serve::RetargetTicket>,
        builds: &WindowBuilds,
        error: String,
    ) {
        let rollback = || {
            if retarget {
                // A retarget does not own a concurrent open's marker.
                tracing::warn!(window = %label, %error, "window watcher: retargeting a window failed");
                self.wait(label, builds);
            } else {
                self.forget(label);
                builds.complete(label, Err(error));
            }
        };
        if let Some(ticket) = ticket {
            tickets.with_current(ticket, rollback);
        } else {
            rollback();
        }
    }

    fn finish_retarget(
        &self,
        label: &str,
        tickets: &serve::RetargetTickets,
        ticket: &serve::RetargetTicket,
        builds: &WindowBuilds,
        outcome: Result<serve::RetargetOutcome, String>,
    ) {
        match outcome {
            // Only a current attempt may forget its state. Native destruction
            // can already have cancelled the ticket, leaving this arm inert.
            Ok(serve::RetargetOutcome::Gone) => {
                tickets.with_current(ticket, || {
                    self.forget(label);
                    builds.retry();
                });
            }
            Ok(serve::RetargetOutcome::Navigated) => {
                tickets.with_current(ticket, || {
                    let mut state = self.0.lock().unwrap();
                    let Some(attempt) = state.entries.get_mut(label) else {
                        return;
                    };
                    attempt.loaded = Some(attempt.key.clone());
                    attempt.phase = LaunchPhase::Applied;
                    drop(state);
                    builds.retry();
                });
            }
            Ok(serve::RetargetOutcome::NotReady) => {
                tickets.with_current(ticket, || {
                    tracing::debug!(window = %label, "window watcher: target is not ready");
                    self.wait(label, builds);
                });
            }
            Ok(serve::RetargetOutcome::Superseded) => {}
            Err(e) => self.fail(label, true, tickets, Some(ticket), builds, e),
        }
    }

    /// Prepare a retarget's URL, then navigate: the navigation raises its
    /// window when the dispatch's `reason` does.
    #[allow(clippy::too_many_arguments)]
    async fn run_retarget<
        F: std::future::Future<Output = Result<serve::RetargetOutcome, String>>,
    >(
        &self,
        label: &str,
        tickets: &serve::RetargetTickets,
        ticket: &serve::RetargetTicket,
        builds: &WindowBuilds,
        reason: Retarget,
        prepare: impl std::future::Future<Output = Result<String, String>>,
        navigate: impl FnOnce(String, bool) -> F,
    ) {
        let outcome = match prepare.await {
            Ok(url) => navigate(url, reason.raises()).await,
            Err(error) => Err(error),
        };
        self.finish_retarget(label, tickets, ticket, builds, outcome);
    }

    fn retain_attempts(
        &self,
        builds: &WindowBuilds,
        desired: &HashSet<String>,
        actual: &HashSet<String>,
    ) {
        self.0
            .lock()
            .unwrap()
            .entries
            .retain(|label, _| desired.contains(label) && actual.contains(label));
        builds
            .pending
            .lock()
            .unwrap()
            .entries
            .retain(|label, _| desired.contains(label));
    }

    fn retry_deadline(&self, builds: &WindowBuilds) -> Option<tokio::time::Instant> {
        let remote = self.0.lock().unwrap().retry_deadline();
        let native = builds.pending.lock().unwrap().retry_deadline();
        remote.into_iter().chain(native).min()
    }

    fn retire(&self, builds: &WindowBuilds, stop: WatchLoopStop) {
        self.0.lock().unwrap().retire(stop);
        builds.pending.lock().unwrap().retire(stop);
    }

    /// Hand a resolved open to the native builder. A close or a retirement
    /// during the resolution removed the in-flight marker, and building then
    /// would bring back a window the user just closed.
    fn build_resolved(
        &self,
        label: &str,
        builds: &WindowBuilds,
        fail: impl FnOnce(String) + Clone + Send + 'static,
        destroy: impl FnOnce() + Send + 'static,
        build: impl FnOnce(BuildCompletion) -> Result<(), String>,
    ) {
        if !builds.contains(label) {
            self.forget(label);
            return;
        }
        let completion = builds.remote_completion(label.to_string(), fail.clone(), destroy);
        if let Err(error) = build(completion) {
            fail(error);
        }
    }
}

/// The Tauri native-window surface: opens windows via the shared SPA builder,
/// closes them by destroying the OS window, and enumerates the open native
/// windows for a library by their `{library_id}::` label prefix.
struct TauriNativeSurface {
    app: AppHandle,
    opener: WindowOpener,
    builds: WindowBuilds,
    /// Last launch-only state used for remote devserver windows. A devserver
    /// restart keeps the same `{library_id}::{window_id}` label but rotates the
    /// tenant token in the URL, so an existing webview may need an in-place
    /// rebuild even though it is already "open" to the reconciler.
    remote_launches: Arc<RemoteLaunches>,
    /// Native label -> the OS title that window is known to be carrying. The
    /// reconcile calls `refresh` for every shown window on every feed change
    /// (which includes every connect/disconnect), and reading a Tauri title
    /// means a main-thread round trip; this answers the overwhelmingly common
    /// "nothing changed" case without one. Populated only from an observed or
    /// applied title, so it cannot claim a title the window does not have.
    applied_titles: Arc<Mutex<HashMap<String, String>>>,
}

impl TauriNativeSurface {
    /// Open or retarget a remote window off the reconcile path. Resolve the raw
    /// tenant URL or gateway URL, reusing a fresh gateway session or refreshing
    /// a stale one, then install that session before building or navigating.
    ///
    /// Remember the key and dispatch time before the async work. A failed
    /// retarget keeps that deadline, and its completion wakes this watcher to
    /// arm the loop's timer. Ticket currency guards each retarget settlement.
    /// The open path checks its in-flight marker before building; closing or
    /// retiring the watcher removes that marker. A build that passed the check
    /// is already queued on the main thread: if a disconnect retires the
    /// watcher before it lands, its completion destroys the window it built.
    /// A vanished retarget never builds a window: authoritative
    /// reconciliation owns reopening, subject to the current visibility and
    /// pending-delete state.
    fn navigate_remote(&self, record: &WindowRecord, retarget: Option<Retarget>) {
        let WindowOpener::Remote { conn } = &self.opener else {
            return;
        };
        let reason = retarget;
        let retarget = reason.is_some();
        let app = self.app.clone();
        let conn = conn.clone();
        let mut record = record.clone();
        let gateway = self.opener.is_gateway();
        let builds = self.builds.clone();
        let remote_launches = Arc::clone(&self.remote_launches);
        let label = native_label(&record);
        let state = Arc::clone(self.app.state::<Arc<AppState>>().inner());
        let ticket =
            remote_launches.begin_remote(&record, gateway, retarget, &state.retarget_tickets);
        tauri::async_runtime::spawn(async move {
            let fail = {
                let remote_launches = Arc::clone(&remote_launches);
                let builds = builds.clone();
                let label = label.clone();
                let state = Arc::clone(&state);
                let ticket = ticket.clone();
                move |error: String| {
                    remote_launches.fail(
                        &label,
                        retarget,
                        &state.retarget_tickets,
                        ticket.as_ref(),
                        &builds,
                        error,
                    );
                }
            };
            if crate::native_close::eligible_terminal(&record) {
                let snapshot = match state.devserver_feed.native_terminal_snapshot(&record) {
                    Ok(snapshot) => snapshot,
                    Err(error) => return fail(error),
                };
                match crate::devserver::claim_native_terminal(
                    &conn,
                    &record,
                    &state.native_closes.identity(&label),
                )
                .await
                {
                    Ok(claim) => {
                        match state
                            .devserver_feed
                            .set_native_terminal(&snapshot, &record, claim)
                        {
                            Ok(claim) => record.native_terminal = claim,
                            Err(error) => return fail(error),
                        }
                    }
                    Err(error) => return fail(error),
                }
            }
            let navigation = prepare_remote_navigation(
                crate::devserver::window_navigation_url(&conn, &record),
                || {
                    crate::devserver::install_gateway_webview_session(
                        &app,
                        &conn,
                        retarget.then_some(label.as_str()),
                    )
                },
            );
            if let Some(reason) = reason {
                let ticket = ticket.as_ref().expect("retarget ticket");
                remote_launches
                    .run_retarget(
                        &label,
                        &state.retarget_tickets,
                        ticket,
                        &builds,
                        reason,
                        navigation,
                        |url, raise| {
                            let app = &app;
                            let record = &record;
                            async move {
                                serve::retarget_watched_remote_window(
                                    app, &url, record, ticket, raise,
                                )
                                .await
                            }
                        },
                    )
                    .await;
                return;
            }
            let url = match navigation.await {
                Ok(url) => url,
                Err(e) => return fail(e),
            };
            // The completion runs on the main thread, where the window it
            // destroys was just built.
            let destroy = {
                let app = app.clone();
                let label = label.clone();
                move || {
                    if let Some(window) = app.get_webview_window(&label) {
                        let _ = window.destroy();
                    }
                }
            };
            remote_launches.build_resolved(&label, &builds, fail, destroy, |completion| {
                serve::open_watched_remote_window(&app, &url, &conn.name, &record, completion)
            });
        });
    }

    /// Reconcile one live window's OS title to what its record now says.
    ///
    /// The library record's caption is user-editable at any time, and the title
    /// is otherwise written once at build, so this is what makes a caption edit
    /// visible in the titlebar, the OS window switcher, and the Window menu's
    /// Open section (which reads the live title). Idempotent: it compares before
    /// writing, so the common reconcile -- nothing changed -- touches nothing.
    fn sync_title(&self, record: &WindowRecord) {
        let label = native_label(record);
        let devserver_name = match &self.opener {
            WindowOpener::Remote { conn } => Some(conn.name.clone()),
            WindowOpener::Local { .. } => None,
        };
        let desired = serve::watched_window_title(record, devserver_name.as_deref());
        if self.applied_titles.lock().unwrap().get(&label) == Some(&desired) {
            return;
        }
        let kind = serve::watched_window_kind(record).unwrap_or("workspace");
        let app = self.app.clone();
        let applied_titles = Arc::clone(&self.applied_titles);
        // Tauri window mutation (and `title()`) must run on the main thread.
        let _ = self.app.clone().run_on_main_thread(move || {
            let Some(window) = app.get_webview_window(&label) else {
                return;
            };
            let state = app.state::<Arc<AppState>>();
            // Already correct -- the build path composed it. Record that so the
            // next reconcile skips this round trip.
            let visible_title = crate::privacy::window_title(&state, &label, &desired);
            if window.title().is_ok_and(|current| current == visible_title) {
                applied_titles.lock().unwrap().insert(label, desired);
                return;
            }
            if let Err(e) = window.set_title(&visible_title) {
                tracing::warn!(window = %label, error = %e, "window watcher: retitling failed");
                return;
            }
            crate::titlebar_tabs::title_changed(&window, &visible_title);
            applied_titles
                .lock()
                .unwrap()
                .insert(label.clone(), desired.clone());
            // Keep the server-visible title map in step, so `GET /api/windows`
            // reports what the title bar shows (`cs window list` prints the
            // library's records, not this map).
            if let Some(embedded) = state.embedded() {
                embedded.window_titles().set(
                    &label,
                    chan_server::WindowMeta {
                        title: desired.clone(),
                        kind: Some(kind.to_string()),
                    },
                );
            }
            // The Open Windows section renders the live title, so it is now
            // stale.
            crate::rebuild_window_menu(&app);
        });
    }
}

impl NativeSurface for TauriNativeSurface {
    fn retain_attempts(&self, desired: &HashSet<String>, actual: &HashSet<String>) {
        self.remote_launches
            .retain_attempts(&self.builds, desired, actual);
    }

    fn retry_deadline(&self) -> Option<tokio::time::Instant> {
        self.remote_launches.retry_deadline(&self.builds)
    }

    fn retire(&self, stop: WatchLoopStop) {
        self.remote_launches.retire(&self.builds, stop);
    }

    fn open_labels(&self, library_id: &str) -> HashSet<String> {
        let prefix = format!("{library_id}::");
        let labels = self
            .app
            .webview_windows()
            .into_keys()
            .filter(|label| label.starts_with(&prefix))
            .collect();
        self.builds.open_labels(&prefix, labels)
    }

    fn open(&self, record: &WindowRecord) {
        // Mark the label in-flight BEFORE dispatching the (async) build, so a
        // reconcile that runs before the build lands won't re-open it.
        let label = native_label(record);
        if !self.builds.begin(record, self.opener.is_gateway()) {
            return;
        }
        let state = self.app.state::<Arc<AppState>>();
        let identity = state.native_closes.identity(&label);
        let mut record = record.clone();
        if matches!(self.opener, WindowOpener::Local { .. })
            && crate::native_close::eligible_terminal(&record)
        {
            let claim = state
                .embedded()
                .ok_or_else(|| "local library unavailable".to_string())
                .and_then(|embedded| embedded.claim_native_terminal(&record.window_id, &identity));
            match claim {
                Ok(claim) => record.native_terminal = Some(claim),
                Err(error) => {
                    self.builds.complete(&label, Err(error));
                    return;
                }
            }
        }
        match &self.opener {
            // The local builder dispatches to the Tauri main thread
            // internally, so this returns promptly.
            WindowOpener::Local { addr } => {
                let completion = self.builds.completion(label.clone());
                if let Err(error) =
                    serve::open_watched_local_window(&self.app, *addr, &record, completion)
                {
                    self.builds.complete(&label, Err(error));
                }
            }
            // Remote builds resolve their navigation URL asynchronously
            // first (a gateway mint is an HTTP round trip); the in-flight
            // marker covers the whole gap.
            WindowOpener::Remote { .. } => self.navigate_remote(&record, None),
        }
    }

    fn refresh(&self, record: &WindowRecord, reload: bool) {
        // The caption is editable while the window is open, so every reconcile
        // reconciles the OS title too -- for local windows as well, which are
        // otherwise refreshed only for a Reload.
        self.sync_title(record);
        if record
            .native_terminal
            .as_ref()
            .is_some_and(|claim| claim.pending.is_some() && !claim.kept)
        {
            let label = native_label(record);
            let app = self.app.clone();
            let _ = self.app.run_on_main_thread(move || {
                if let Some(window) = app.get_webview_window(&label) {
                    let _ = window.eval("window.dispatchEvent(new Event('chan:terminal-exit'))");
                }
            });
        }
        if let WindowOpener::Local { addr } = &self.opener {
            refresh_local_window(&self.app, *addr, record, reload, reload_in_page_or_log);
            return;
        }
        let label = native_label(record);
        let present = self.app.get_webview_window(&label).is_some();
        if let Some(retarget) =
            self.remote_launches
                .admit(record, self.opener.is_gateway(), reload, present)
        {
            self.navigate_remote(record, Some(retarget));
        }
    }

    fn close(&self, label: &str) {
        // No longer in-flight (also covers a close before the build landed).
        self.builds.remove(label);
        self.remote_launches.forget(label);
        // A rebuilt window at this label starts from whatever the build path
        // composes, so a remembered title must not outlive the window.
        self.applied_titles.lock().unwrap().remove(label);
        // Destroying a window must run on the Tauri main thread.
        let app = self.app.clone();
        let dispatch = self.app.clone();
        let label_owned = label.to_string();
        let result = dispatch.run_on_main_thread(move || {
            if let Some(window) = app.get_webview_window(&label_owned) {
                let _ = window.destroy();
            }
        });
        if let Err(e) = result {
            tracing::warn!(window = %label, error = %e, "window watcher: closing a local window failed");
        }
    }
}

/// A local window's share of a watcher pass beyond its title: it is navigated
/// only for a Reload, to its record's URL. A local tenant is in-process and up
/// whenever the record carries its token, so the navigation is at once: no
/// probe, no gateway session, no retry. The desktop answered the Reload before
/// this pass, so the page's own fallback will not run: a Reload that cannot be
/// navigated (no target can be composed, or the navigation is refused) reloads
/// the window with `in_page` instead. Generic over the runtime so that the
/// mock runtime can drive it.
fn refresh_local_window<R: Runtime>(
    app: &AppHandle<R>,
    addr: SocketAddr,
    record: &WindowRecord,
    reload: bool,
    in_page: impl FnOnce(&WebviewWindow<R>),
) {
    if !reload {
        return;
    }
    let label = native_label(record);
    match serve::reload_watched_local_window(app, addr, record) {
        Ok(serve::RetargetOutcome::Navigated) => {}
        Ok(outcome) => tracing::debug!(
            window = %label,
            ?outcome,
            "window watcher: a local Reload navigated nothing"
        ),
        Err(error) => {
            tracing::warn!(
                window = %label,
                %error,
                "window watcher: navigating a local window for its Reload failed; reloading it in page"
            );
            if let Some(window) = app.get_webview_window(&label) {
                in_page(&window);
            }
        }
    }
}

/// The in-page reload a local window's Reload falls back to.
fn reload_in_page_or_log<R: Runtime>(window: &WebviewWindow<R>) {
    if let Err(error) = crate::reload_in_page(window) {
        tracing::warn!(
            window = %window.label(),
            %error,
            "window watcher: reloading a local window in page failed"
        );
    }
}

/// Spawn the local library's window watcher (one [`watch_loop`] for `"local"`),
/// living for the process lifetime. A no-op when the embedded server is not up.
pub(crate) fn spawn_local_window_watcher(app: AppHandle, state: Arc<AppState>) {
    let Some(embedded) = state.embedded() else {
        tracing::warn!("local window watcher not started: embedded server unavailable");
        return;
    };
    let addr = embedded.addr();
    let change = embedded.library_change_notify();
    let feed = LocalWindowFeed {
        state: Arc::clone(&state),
        change: Arc::clone(&change),
    };
    let view = Arc::new(WatcherViewState::default());
    let surface = TauriNativeSurface {
        app,
        opener: WindowOpener::Local { addr },
        builds: WindowBuilds::new(Arc::clone(&change), Arc::clone(&view)),
        remote_launches: Arc::new(RemoteLaunches::default()),
        applied_titles: Arc::new(Mutex::new(HashMap::new())),
    };
    // Share the view state so the desktop close handlers can bury/unbury
    // through the watcher, then hand the same Arc to the loop.
    state.set_local_watcher_view(Arc::clone(&view));
    // The local library lives for the whole process, so the watcher is never
    // cancelled -- `cancel` is a future that only resolves at process exit
    // (which drops the spawned task).
    tauri::async_runtime::spawn(watch_loop(
        Some(LOCAL_LIBRARY_ID),
        feed,
        surface,
        view,
        std::future::pending::<WatchLoopStop>(),
    ));
}

/// A connected devserver's window-set feed, pushed over the
/// `GET /api/library/windows/watch` WebSocket. A background task holds the
/// latest snapshot and wakes the watcher on every push; it reconnects on a
/// dropped socket (resubscribe + the idempotent reconcile self-heals).
#[derive(Clone)]
struct DevserverWindowFeed {
    snapshot: Arc<Mutex<DevserverWindowSnapshot>>,
    /// Whether a frame arrived and the feed task has not marked its round
    /// ended. Stopping inside a stream can leave this set; the watch loop
    /// consumes the same stop and reads no further snapshot. Written and read
    /// under `snapshot`'s lock so a set and its state belong to one connection.
    live: Arc<std::sync::atomic::AtomicBool>,
    change: Arc<Notify>,
}

/// One watcher's snapshot, shared with the launcher. Retired tasks retain
/// only their own Arc, so a late frame cannot repopulate a disconnected feed,
/// nor a late pong the reading of a later connection.
#[derive(Default)]
pub(crate) struct DevserverWindowSnapshot {
    pub windows: Vec<WindowRecord>,
    pub tmux_connections: Vec<chan_server::TmuxConnectionRecord>,
    /// The connection's health, read from the pongs of its feed sockets.
    pub health: ConnectionReading,
}

impl From<Vec<WindowRecord>> for DevserverWindowSnapshot {
    fn from(windows: Vec<WindowRecord>) -> Self {
        Self {
            windows,
            ..Self::default()
        }
    }
}

impl DevserverWindowFeed {
    /// Replace the window set with a decoded frame's: the connection that
    /// sent the frame is up.
    fn write_frame(
        &self,
        windows: Vec<WindowRecord>,
        tmux_connections: Vec<chan_server::TmuxConnectionRecord>,
    ) {
        let mut set = self.snapshot.lock().unwrap();
        set.windows = windows;
        set.tmux_connections = tmux_connections;
        self.live.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Tmux cards and windows belong to a live connection. Ordinary windows
    /// stay available for their existing reconnect overlays.
    fn end_round(&self) {
        let mut set = self.snapshot.lock().unwrap();
        set.windows.retain(|record| record.tmux.is_none());
        set.tmux_connections.clear();
        self.live.store(false, std::sync::atomic::Ordering::Relaxed);
        drop(set);
        self.change.notify_one();
    }
}

impl WindowFeed for DevserverWindowFeed {
    /// The window set for the watch loop: the last frame, or the HTTP list's
    /// seed before any frame. A record reads `connected` only when the frame
    /// said so and the feed task has not marked that connection's round ended.
    /// Before a first frame and between connections, every window reads as
    /// not connected and carries no holder list: the watcher cannot say who
    /// holds a socket then. The launcher reads the shared set directly.
    fn snapshot(&self) -> Vec<WindowRecord> {
        let snapshot = self.snapshot.lock().unwrap();
        let mut records = snapshot.windows.clone();
        if !self.live.load(std::sync::atomic::Ordering::Relaxed) {
            for record in &mut records {
                record.connected = false;
                record.holders = None;
            }
        }
        records
    }

    fn change_notify(&self) -> Arc<Notify> {
        self.change.clone()
    }
}

type GatewayWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The exact canonical external origin the gateway requires on every
/// cookie-authenticated upgrade. Shared with the reverse-tunnel sockets, which
/// ride the same hop.
pub(crate) fn gateway_ws_origin(conn: &DevserverConn) -> Result<&str, String> {
    conn.gateway
        .as_ref()
        .map(|gateway| gateway.proxy_origin.as_str())
        .ok_or_else(|| "not a gateway connection".to_string())
}

async fn gateway_ws_request(
    conn: &DevserverConn,
    path: &str,
) -> Result<
    (
        tokio_tungstenite::tungstenite::handshake::client::Request,
        String,
    ),
    String,
> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let url = crate::devserver::gateway_ws_url(conn, path)?;
    let mut request = url
        .into_client_request()
        .map_err(|e| format!("bad gateway watch url: {e}"))?;
    let cookie_header = crate::devserver::gateway_cookie_header(conn).await?;
    request.headers_mut().insert(
        "Cookie",
        cookie_header
            .clone()
            .parse()
            .map_err(|e| format!("bad gateway cookie header: {e}"))?,
    );
    request.headers_mut().insert(
        "Origin",
        gateway_ws_origin(conn)?
            .parse()
            .map_err(|e| format!("bad gateway origin header: {e}"))?,
    );
    Ok((request, cookie_header))
}

fn ws_auth_shaped(e: &tokio_tungstenite::tungstenite::Error) -> bool {
    matches!(
        e,
        tokio_tungstenite::tungstenite::Error::Http(resp)
            if matches!(resp.status().as_u16(), 401 | 404)
    )
}

/// Open a feed's upgrade over the dial the process's WireGuard fabric
/// decides: a CONNECT through the proxy for a host that is not loopback,
/// with the TLS and WebSocket handshakes run over the opened stream, and
/// the direct dial otherwise or when there is no fabric. Either way a
/// `wss://` feed verifies its server with chan-tls's trust decision, the one
/// the desktop's HTTP clients use.
async fn ws_connect(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Result<GatewayWs, tokio_tungstenite::tungstenite::Error> {
    let connector = crate::tls::ws_connector()
        .map_err(|e| tokio_tungstenite::tungstenite::Error::Io(std::io::Error::other(e)))?;
    let route = crate::wireguard::ws_route(request.uri());
    ws_connect_with(request, route, connector).await
}

async fn ws_connect_with(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
    route: Option<crate::wireguard::WsRoute>,
    connector: tokio_tungstenite::Connector,
) -> Result<GatewayWs, tokio_tungstenite::tungstenite::Error> {
    match route {
        None => {
            tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
                .await
                .map(|(ws, _)| ws)
        }
        Some(route) => {
            let stream = crate::wireguard::connect_through(route.proxy, &route.host, route.port)
                .await
                .map_err(tokio_tungstenite::tungstenite::Error::Io)?;
            tokio_tungstenite::client_async_tls_with_config(request, stream, None, Some(connector))
                .await
                .map(|(ws, _)| ws)
        }
    }
}

async fn connect_gateway_ws(conn: &DevserverConn, path: &str) -> Result<GatewayWs, String> {
    let (request, cookie_header) = gateway_ws_request(conn, path).await?;
    match ws_connect(request).await {
        Ok(ws) => Ok(ws),
        Err(e) if ws_auth_shaped(&e) => {
            crate::devserver::refresh_gateway_session_if_current(conn, &cookie_header).await?;
            let (request, _) = gateway_ws_request(conn, path).await?;
            ws_connect(request)
                .await
                .map_err(|e| format!("connect gateway watch after refresh: {e}"))
        }
        Err(e) => Err(format!("connect gateway watch: {e}")),
    }
}

/// The bearer upgrade request for `path` on a raw devserver: a `ws://` URL on
/// the dialed host and port plus `Authorization: Bearer <token>`. `what` names
/// the feed in the error for a URL the client rejects, so each feed's
/// reconnect log keeps its own wording. Gateway-backed devservers build theirs
/// through [`gateway_ws_request`] instead.
fn raw_ws_request(
    conn: &DevserverConn,
    path: &str,
    what: &str,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("ws://{}:{}{path}", conn.host, conn.port)
        .into_client_request()
        .map_err(|e| format!("bad {what} url: {e}"))?;
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", conn.token)
            .parse()
            .map_err(|e| format!("bad bearer header: {e}"))?,
    );
    Ok(request)
}

/// Whether the server answered a feed's upgrade request 503: it is there
/// and declines to publish.
fn ws_declined(e: &tokio_tungstenite::tungstenite::Error) -> bool {
    matches!(
        e,
        tokio_tungstenite::tungstenite::Error::Http(resp)
            if resp.status().as_u16() == 503
    )
}

/// Why a feed round ended in an error: the sentence its loop logs, and
/// whether a devserver dialed directly answered the upgrade by declining
/// it. A gateway connection's error never says so: the gateway's proxy
/// answers 503 of its own, so there the status does not say the devserver
/// answered.
#[derive(Debug)]
struct FeedError {
    declined: bool,
    message: String,
}

impl From<String> for FeedError {
    fn from(message: String) -> Self {
        Self {
            declined: false,
            message,
        }
    }
}

impl std::fmt::Display for FeedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Open `path` on a raw devserver with the bearer upgrade. `what` names the
/// feed in the URL error and `target` names it in the connect error; the two
/// reach the feed loop's reconnect log, which is why each feed keeps its own.
async fn connect_raw_ws(
    conn: &DevserverConn,
    path: &str,
    what: &str,
    target: &str,
) -> Result<GatewayWs, FeedError> {
    let request = raw_ws_request(conn, path, what)?;
    ws_connect(request).await.map_err(|e| FeedError {
        declined: ws_declined(&e),
        message: format!("connect {target}: {e}"),
    })
}

/// Keepalive cadence for a devserver feed socket: send a WS Ping after this long
/// with no inbound frame. Well under the gateway proxy's 300s bridge idle cut, so
/// the Ping/Pong both keeps the tunnel warm and probes liveness.
const FEED_PING_INTERVAL: Duration = Duration::from_secs(30);
/// Consecutive ping intervals with NO inbound frame (not even a pong) before a
/// feed socket is declared a half-open zombie and the stream errors out.
const FEED_MAX_MISSED: u32 = 2;
/// Consecutive feed rounds that never received a frame (connect kept failing, or
/// the socket died before any data) before the devserver is marked Unreachable.
/// A round that gets a frame resets the count, so a transient drop that
/// reconnects never flips it -- only a persistent outage does. A round a
/// devserver dialed directly declines (a 503 answer to the upgrade, as while
/// it starts) is not one of them: it resets the count too.
const FEED_UNREACHABLE_AFTER: u32 = 2;
/// How long a run of declined rounds with no frame keeps a devserver
/// reachable: one minute past the eight-minute budget of a start's restore,
/// the longest a devserver that is starting declines. Past it a 503 no
/// longer says the devserver itself is there and starting: a proxy in front
/// of a dead one answers the same, and so does a start that never settles.
const FEED_DECLINED_SPAN: Duration = Duration::from_secs(9 * 60);

/// Floor on the wait between proactive session re-mints, so a gateway that
/// advertises a very short cookie lifetime cannot spin the refresh loop.
const GATEWAY_SESSION_MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
/// Wait before retrying a failed proactive re-mint. The gateway may be briefly
/// unreachable, and the session is still accepted for the safety margin already
/// subtracted from `expires_at`, so a prompt retry beats waiting a full lifetime.
const GATEWAY_SESSION_RETRY_INTERVAL: Duration = Duration::from_secs(15);

/// Re-mint a gateway connection's proxy session before it expires, until
/// `cancel` fires.
///
/// The proxy's session lifetime is a hard cap rather than a sliding window, and
/// the gate is checked on every HTTP request but only at upgrade for a
/// WebSocket. A feed socket therefore stays connected straight through the
/// expiry: nothing fails, so none of the reactive re-mint paths fire, and the
/// WebView's cookies quietly stop being accepted. Every request under that
/// window's tenant prefix then answers 404 -- the SPA's own API calls and any
/// extension asset alike -- while the window still looks connected. Refreshing
/// on a timer is what carries an open window across the cap.
async fn run_gateway_session_refresh(
    conn: DevserverConn,
    mut cancel: watch::Receiver<DevserverWatcherStop>,
) {
    loop {
        if (*cancel.borrow_and_update()).is_stopped() {
            return;
        }
        // `None` is a connection that does not reach a gateway -- every plain
        // loopback devserver -- so there is nothing to keep fresh.
        let Some(delay) = crate::devserver::gateway_session_refresh_delay(&conn) else {
            return;
        };
        tokio::select! {
            _ = cancel.changed() => return,
            _ = tokio::time::sleep(delay.max(GATEWAY_SESSION_MIN_REFRESH_INTERVAL)) => {}
        }
        if (*cancel.borrow_and_update()).is_stopped() {
            return;
        }
        let observed = crate::devserver::cached_gateway_cookie_header(&conn).unwrap_or_default();
        if let Err(error) =
            crate::devserver::refresh_gateway_session_if_current(&conn, &observed).await
        {
            // Routine while a machine is asleep or the gateway is briefly down.
            tracing::debug!(%error, "proactive gateway session refresh failed");
            tokio::select! {
                _ = cancel.changed() => return,
                _ = tokio::time::sleep(GATEWAY_SESSION_RETRY_INTERVAL) => {}
            }
        }
    }
}

/// How one round of a devserver's window feed ended, as the unreachable
/// accounting reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FeedRound {
    /// A frame arrived.
    Live,
    /// No frame, and a devserver dialed directly answered the upgrade 503.
    Declined,
    /// No frame and no such answer: the connect failed, or the socket died
    /// before any data.
    Dead,
}

/// The round a feed connection made, from whether it delivered a frame and
/// the error it ended in.
fn feed_round(saw_frame: bool, error: Option<&FeedError>) -> FeedRound {
    if saw_frame {
        FeedRound::Live
    } else if error.is_some_and(|error| error.declined) {
        FeedRound::Declined
    } else {
        FeedRound::Dead
    }
}

/// The consecutive dead rounds of one devserver's window feed, and when its
/// current run of rounds with no frame first met a declined one.
#[derive(Default)]
struct FeedRounds {
    dead: u32,
    declined_since: Option<std::time::Instant>,
}

impl FeedRounds {
    /// Count `round` and apply it to the devserver's unreachable flag
    /// through `set_unreachable`, which answers whether the flag changed.
    /// Answers the event to emit when the flag really flipped. A round
    /// with a frame resets the count: the frame itself cleared the flag
    /// inside the stream. A declined round resets it too and clears the
    /// flag, as a frame does: a devserver that answers is reachable, and
    /// one that is starting declines until its window set is whole, which
    /// can outlast any number of rounds. It does so for
    /// [`FEED_DECLINED_SPAN`] from the first declined round since the last
    /// frame, read at `now`; a declined round past that span counts as a
    /// dead one. A dead round counts, and at
    /// [`FEED_UNREACHABLE_AFTER`] in a row marks a devserver whose
    /// connection record still exists (`connected`) unreachable.
    fn settle(
        &mut self,
        round: FeedRound,
        now: std::time::Instant,
        connected: bool,
        set_unreachable: impl FnOnce(bool) -> bool,
    ) -> Option<&'static str> {
        let declining = round == FeedRound::Declined
            && now.duration_since(*self.declined_since.get_or_insert(now)) < FEED_DECLINED_SPAN;
        match round {
            FeedRound::Live => {
                self.dead = 0;
                self.declined_since = None;
                None
            }
            FeedRound::Declined if declining => {
                self.dead = 0;
                set_unreachable(false).then_some(crate::DEVSERVER_CONTROL_RESTORED_EVENT)
            }
            FeedRound::Declined | FeedRound::Dead => {
                self.dead = self.dead.saturating_add(1);
                (self.dead >= FEED_UNREACHABLE_AFTER && connected && set_unreachable(true))
                    .then_some(crate::DEVSERVER_CONTROL_ATTENTION_EVENT)
            }
        }
    }
}

/// Stream a devserver's window-set feed into `snapshot` + wake `change` on every
/// push, reconnecting on a dropped socket until `cancel` fires. The server
/// pushes a full snapshot on connect, so a drop self-heals on the next reconcile.
///
/// Feeds go half-open silently after a laptop sleep (the gateway proxy tears the
/// bridge down at its idle cut while the machine is frozen, and no FIN reaches
/// us), so a bare `next()` would pend forever and the launcher would show a
/// stale-but-green devserver. `stream_window_feed` keepalive-pings and errors out
/// on a dead socket; this loop counts consecutive dead rounds and, past
/// `FEED_UNREACHABLE_AFTER`, marks the devserver `Unreachable` so the
/// launcher dot is honest. The flag clears on the next frame (recovery), or
/// on a round the devserver declines: it is there, and has no window set to
/// publish yet.
async fn run_devserver_window_feed(
    id: String,
    app: AppHandle,
    conn: DevserverConn,
    feed: DevserverWindowFeed,
    state: Arc<AppState>,
    mut cancel: watch::Receiver<DevserverWatcherStop>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    const RECONNECT_BACKOFF: Duration = Duration::from_secs(2);
    // One WARN per outage window, DEBUG in between: an offline devserver is a
    // routine long-lived state, and this loop retries every 2s for the app's
    // lifetime -- unthrottled WARNs would flood stderr while saying nothing new.
    const WARN_EVERY: Duration = Duration::from_secs(5 * 60);
    let mut last_warn: Option<std::time::Instant> = None;
    let mut rounds = FeedRounds::default();
    loop {
        // A `watch` (not a `Notify`) so the cancel PERSISTS: a disconnect that
        // flips it while we are between selects is still seen here, not missed.
        if (*cancel.borrow_and_update()).is_stopped() {
            return;
        }
        let saw_frame = AtomicBool::new(false);
        tokio::select! {
            _ = cancel.changed() => return,
            result = stream_window_feed(&id, &app, &conn, &feed, &state, &saw_frame) => {
                let round = feed_round(saw_frame.load(Ordering::Relaxed), result.as_ref().err());
                // Persistent feed failure while the connection record still
                // exists: a green machine icon would lie (the 5s workspace poll heals
                // on fresh TCP). Mark Unreachable + raise attention on the
                // real flip; entry_from_devserver renders the red icon off the
                // flag, and it clears on the next frame inside the stream, or
                // here on a round the devserver declined.
                let flipped = rounds.settle(
                    round,
                    std::time::Instant::now(),
                    state.devservers.is_connected(&id),
                    |unreachable| state.devserver_feed.set_unreachable(&id, unreachable),
                );
                if let Some(event) = flipped {
                    let _ = app.emit(event, id.clone());
                    if let Some(embedded) = state.embedded() {
                        embedded.signal_library_change();
                    }
                }
                if let Err(e) = result {
                    // WARN (rate-limited), not debug: a dead feed means no
                    // devserver window ever materializes and the launcher
                    // list goes stale -- the whole devserver surface is dark
                    // while this loops.
                    if last_warn.is_none_or(|t| t.elapsed() >= WARN_EVERY) {
                        last_warn = Some(std::time::Instant::now());
                        tracing::warn!(
                            host = %conn.host,
                            error = %e,
                            "devserver window feed disconnected; reconnecting",
                        );
                    } else {
                        tracing::debug!(
                            host = %conn.host,
                            error = %e,
                            "devserver window feed disconnected; reconnecting",
                        );
                    }
                }
            }
        }
        feed.end_round();
        if let Some(embedded) = state.embedded() {
            embedded.signal_library_change();
        }
        if (*cancel.borrow_and_update()).is_stopped() {
            return;
        }
        tokio::select! {
            _ = cancel.changed() => return,
            _ = tokio::time::sleep(RECONNECT_BACKOFF) => {}
        }
    }
}

/// Pump a devserver feed WS with a keepalive Ping + read-deadline. `on_text` runs
/// for each text frame; a clean close returns Ok; `max_missed` consecutive
/// `ping_interval` windows with NO inbound frame -- a half-open socket that a
/// laptop sleep leaves behind -- returns Err instead of a forever-pending
/// `next()`. The interval + threshold are parameters so a unit test can drive a
/// silent mock socket (short interval) without a real Tauri app/state.
async fn keepalive_pump(
    ws: &mut GatewayWs,
    ping_interval: Duration,
    max_missed: u32,
    on_text: impl FnMut(&str),
) -> Result<(), String> {
    feed_pump(ws, ping_interval, max_missed, None, on_text).await
}

/// The text frame a feed's pump times a reply with.
const FEED_PING_FRAME: &str = r#"{"type":"ping"}"#;

/// The text frame of the devserver's on its window feed that is not a window
/// set.
#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum FeedServerFrame {
    Pong,
}

/// Whether a text frame on the window feed is the devserver's pong. A pong is
/// a few bytes, so no window set is parsed for one.
fn is_feed_pong(text: &str) -> bool {
    text.len() <= 64
        && matches!(
            serde_json::from_str::<FeedServerFrame>(text),
            Ok(FeedServerFrame::Pong)
        )
}

/// What a window feed's pump measures with: the connection's reading (in its
/// snapshot), the clock it stamps each report with, the desktop's pace, and
/// what runs when the face the reading shows changes or a wait it served
/// ends.
///
/// One probe serves one feed socket. It sends one ping when the socket opens
/// and no other until a pong arrives on it, since a devserver too old to
/// answer sends its set again for each ping. After that first pong it pings
/// on the cadence of [`ProbePace::focused`] and once for each nudge.
struct FeedProbe<'a> {
    snapshot: &'a Mutex<DevserverWindowSnapshot>,
    clock: &'a dyn Clock,
    pace: watch::Receiver<ProbePace>,
    /// The pace's sender is gone: no change will come.
    pace_closed: bool,
    on_face: &'a mut (dyn FnMut() + Send),
    last_ping: tokio::time::Instant,
    focused: bool,
    nudges: u64,
    /// When the pump next reports the time, while a timed ping waits.
    tick_at: Option<tokio::time::Instant>,
}

impl<'a> FeedProbe<'a> {
    fn new(
        snapshot: &'a Mutex<DevserverWindowSnapshot>,
        clock: &'a dyn Clock,
        pace: watch::Receiver<ProbePace>,
        on_face: &'a mut (dyn FnMut() + Send),
    ) -> Self {
        Self {
            snapshot,
            clock,
            pace,
            pace_closed: false,
            on_face,
            last_ping: tokio::time::Instant::now(),
            focused: false,
            nudges: 0,
            tick_at: None,
        }
    }

    /// Report one event to the reading, stamped under its lock, and run
    /// `on_face` when the reading answers that it changed: its face, or a
    /// wait it served ending at a pong.
    fn record(
        &mut self,
        event: impl FnOnce(&mut ConnectionReading, crate::connection_health::Stamp) -> bool,
    ) {
        let (changed, waits) = {
            let mut snapshot = self.snapshot.lock().unwrap();
            let now = self.clock.now();
            let changed = event(&mut snapshot.health, now);
            (changed, snapshot.health.waits())
        };
        self.tick_at = match (waits, self.tick_at) {
            (false, _) => None,
            (true, None) => Some(tokio::time::Instant::now() + crate::connection_health::WAKE_TICK),
            (true, kept) => kept,
        };
        if changed {
            (self.on_face)();
        }
    }

    /// The socket opened: report it, and read the pace as it is now, so a
    /// nudge from before the socket asks for nothing.
    fn opened(&mut self) {
        self.record(ConnectionReading::opened);
        let pace = *self.pace.borrow_and_update();
        self.focused = pace.focused;
        self.nudges = pace.nudges;
    }

    /// Send one ping. A failed send ends nothing: measuring never retires
    /// the feed, and the read that follows sees a socket that is gone.
    async fn ping<S>(&mut self, ws: &mut S)
    where
        S: futures::Sink<
                tokio_tungstenite::tungstenite::Message,
                Error = tokio_tungstenite::tungstenite::Error,
            > + Unpin,
    {
        use futures::SinkExt;
        self.record(ConnectionReading::ping_sent);
        self.last_ping = tokio::time::Instant::now();
        if let Err(error) = ws
            .send(tokio_tungstenite::tungstenite::Message::text(
                FEED_PING_FRAME,
            ))
            .await
        {
            tracing::debug!(%error, "devserver window feed ping not sent");
        }
    }

    fn pong(&mut self) {
        self.record(ConnectionReading::pong);
    }

    fn set_arrived(&mut self) {
        self.record(ConnectionReading::set_arrived);
    }

    fn tick(&mut self) {
        self.tick_at = None;
        self.record(ConnectionReading::tick);
    }

    fn lost(&mut self) {
        self.record(ConnectionReading::lost);
    }

    /// Whether this socket has delivered a pong, so the cadence runs.
    fn answered(&self) -> bool {
        self.snapshot.lock().unwrap().health.socket_answered()
    }

    /// When the cadence's next ping is due, once this socket has answered.
    fn next_ping(&self) -> Option<tokio::time::Instant> {
        self.answered()
            .then(|| self.last_ping + crate::connection_health::cadence(self.focused))
    }

    /// Take a new pace, answering whether it asks for a ping now.
    fn paced(&mut self, pace: ProbePace) -> bool {
        self.focused = pace.focused;
        let nudged = pace.nudges != self.nudges;
        self.nudges = pace.nudges;
        nudged && self.answered()
    }
}

/// The next pace `probe` reads, or `None` once its sender is gone; pends
/// forever without a probe or a sender.
async fn pace_change(probe: Option<&mut FeedProbe<'_>>) -> Option<ProbePace> {
    match probe {
        Some(probe) if !probe.pace_closed => match probe.pace.changed().await {
            Ok(()) => Some(*probe.pace.borrow_and_update()),
            Err(_) => None,
        },
        _ => std::future::pending().await,
    }
}

/// Sleep until `at`, or forever without one.
async fn sleep_until_some(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// [`keepalive_pump`] with the pings of `probe`, when there is one. A pong is
/// handed to the probe before anything else reads the frame: it is not a set,
/// `on_text` never sees it, and it does not count as the feed's activity for
/// the keepalive, whose idle clock moves only for the devserver's other
/// frames, so its Ping still goes out after `ping_interval` with no set.
async fn feed_pump<S>(
    ws: &mut S,
    ping_interval: Duration,
    max_missed: u32,
    mut probe: Option<&mut FeedProbe<'_>>,
    mut on_text: impl FnMut(&str),
) -> Result<(), String>
where
    S: futures::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + futures::Sink<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + Unpin,
{
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    if let Some(probe) = probe.as_deref_mut() {
        probe.opened();
        probe.ping(ws).await;
    }
    let result = async {
        let mut missed = 0u32;
        let mut idle_at = tokio::time::Instant::now() + ping_interval;
        loop {
            let ping_at = probe.as_deref().and_then(FeedProbe::next_ping);
            let tick_at = probe.as_deref().and_then(|probe| probe.tick_at);
            tokio::select! {
                message = ws.next() => {
                    let Some(message) = message else { break };
                    let message = message.map_err(|e| format!("watch stream: {e}"))?;
                    if let (Message::Text(text), Some(probe)) = (&message, probe.as_deref_mut()) {
                        if is_feed_pong(text) {
                            probe.pong();
                            continue;
                        }
                        probe.set_arrived();
                    }
                    missed = 0;
                    idle_at = tokio::time::Instant::now() + ping_interval;
                    match message {
                        Message::Text(text) => on_text(&text),
                        Message::Close(_) => break,
                        // Pong (our keepalive answered), Ping (axum auto-pongs the
                        // peer's), Binary, Frame: not data, but arriving already reset
                        // `missed` -- proof the socket is alive.
                        _ => {}
                    }
                }
                () = tokio::time::sleep_until(idle_at) => {
                    // No inbound for a whole interval: send a keepalive Ping. The
                    // gateway bridge forwards Ping/Pong and axum auto-pongs, so a live
                    // feed answers within the next interval; `max_missed` intervals
                    // with nothing inbound is a half-open zombie.
                    missed += 1;
                    if missed > max_missed {
                        return Err("feed idle: no frame or pong within deadline".to_string());
                    }
                    ws.send(Message::Ping(Vec::new().into()))
                        .await
                        .map_err(|e| format!("feed keepalive ping: {e}"))?;
                    idle_at = tokio::time::Instant::now() + ping_interval;
                }
                () = sleep_until_some(ping_at) => {
                    if let Some(probe) = probe.as_deref_mut() {
                        probe.ping(ws).await;
                    }
                }
                () = sleep_until_some(tick_at) => {
                    if let Some(probe) = probe.as_deref_mut() {
                        probe.tick();
                    }
                }
                pace = pace_change(probe.as_deref_mut()) => {
                    if let Some(probe) = probe.as_deref_mut() {
                        match pace {
                            Some(pace) => {
                                if probe.paced(pace) {
                                    probe.ping(ws).await;
                                }
                            }
                            None => probe.pace_closed = true,
                        }
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    if let Some(probe) = probe {
        probe.lost();
    }
    result
}

/// A `/watch` frame as the desktop reads it: the rows stay raw JSON until
/// [`decode_window_rows`](crate::devserver::decode_window_rows) takes them one
/// at a time. Tmux records share the frame; the leaders map is not read here.
#[derive(serde::Deserialize)]
struct WindowFeedFrame {
    windows: Vec<serde_json::Value>,
    #[serde(default)]
    tmux_connections: Vec<chan_server::TmuxConnectionRecord>,
}

/// The rows one `/watch` text frame carries that this desktop can read,
/// decoded against what the frame's connection remembers (`seen`). A frame
/// that does not parse at all is logged and yields `None`: the view keeps its
/// last snapshot, and the next frame, a full snapshot, repairs it.
fn decode_window_frame(
    devserver_id: &str,
    text: &str,
    seen: &mut ConnectionRows,
) -> Option<chan_server::WindowSet> {
    match serde_json::from_str::<WindowFeedFrame>(text) {
        Ok(frame) => Some(chan_server::WindowSet {
            windows: crate::devserver::decode_window_rows(
                devserver_id,
                "watch frame",
                frame.windows,
                seen,
            ),
            leaders: Default::default(),
            tmux_connections: frame.tmux_connections,
        }),
        Err(error) => {
            tracing::warn!(
                devserver = %devserver_id,
                %error,
                "unreadable devserver window frame is skipped; the view keeps its last snapshot"
            );
            None
        }
    }
}

/// Settle DELETEs already absent from a full feed snapshot, then claim one
/// retry attempt for each remaining close intent on the first snapshot of a
/// connection round. Later frames only settle state; they cannot create an
/// unbounded retry loop on a persistent 4xx.
fn pending_delete_attempts_for_feed_snapshot(
    pending: &PendingDeleteState,
    devserver_id: &str,
    windows: &[WindowRecord],
    first_snapshot: bool,
) -> Vec<PendingDeleteAttempt> {
    pending.settle_snapshot(devserver_id, windows);
    if first_snapshot {
        pending.begin_for_devserver(devserver_id)
    } else {
        Vec::new()
    }
}

/// Settle hides, then retry each unanswered hide on a round's first frame.
fn pending_hide_posts_for_feed_snapshot(
    pending: &PendingHideState,
    devserver_id: &str,
    windows: &[WindowRecord],
    first_snapshot: bool,
) -> Vec<PendingHide> {
    pending.settle_snapshot(devserver_id, windows);
    if first_snapshot {
        pending.retry_for_devserver(devserver_id)
    } else {
        Vec::new()
    }
}

/// One connection's lifetime: open the `/watch` WS, then push the rows this
/// desktop can read from every `WindowSet` text frame into `snapshot` + wake
/// `change`. Raw tunnel devservers auth with a bearer header; gateway
/// devservers auth with the devserver-gate cookie.
///
/// The [`feed_pump`] read-deadline turns a half-open socket into an error
/// instead of a forever-pending `next()`, and its probe times the devserver's
/// pongs into the connection's reading, announcing each change of its face,
/// and each reply that ends a wait of 1 s or more, to the launcher. `saw_frame` is set on the first window set so the caller can
/// tell a healthy round from a never-connected one; the first set also clears
/// any `Unreachable` state (recovery) and announces it.
async fn stream_window_feed(
    id: &str,
    app: &AppHandle,
    conn: &DevserverConn,
    feed: &DevserverWindowFeed,
    state: &Arc<AppState>,
    saw_frame: &std::sync::atomic::AtomicBool,
) -> Result<(), FeedError> {
    use std::sync::atomic::Ordering;
    let mut ws = if conn.gateway.is_some() {
        connect_gateway_ws(conn, "/api/library/windows/watch").await?
    } else {
        connect_raw_ws(conn, "/api/library/windows/watch", "watch", "/watch").await?
    };
    let mut saw_snapshot = false;
    let mut rows = ConnectionRows::default();
    let mut announce_face = || {
        if let Some(embedded) = state.embedded() {
            embedded.signal_library_change();
        }
    };
    let mut probe = FeedProbe::new(
        &feed.snapshot,
        &SystemClock,
        state.devserver_feed.probe_pace(),
        &mut announce_face,
    );
    feed_pump(
        &mut ws,
        FEED_PING_INTERVAL,
        FEED_MAX_MISSED,
        Some(&mut probe),
        |text| {
            // Any inbound data frame means the feed is live. Mark it, and on the FIRST
            // such frame clear any Unreachable state so the launcher's red icon clears
            // the instant the feed reconnects, not at the next drop.
            if !saw_frame.swap(true, Ordering::Relaxed)
                && state.devserver_feed.set_unreachable(id, false)
            {
                let _ = app.emit(crate::DEVSERVER_CONTROL_RESTORED_EVENT, id.to_string());
                if let Some(embedded) = state.embedded() {
                    embedded.signal_library_change();
                }
            }
            if let Some(set) = decode_window_frame(id, text, &mut rows) {
                let windows = set.windows;
                // Rows keep their devserver-local tokens: `should_show` reads
                // token emptiness as the tenant on/off signal, and gateway
                // navigation credentials are minted at open/retarget time
                // (`devserver::window_navigation_url`), never stamped into
                // the feed.
                let first_snapshot = !saw_snapshot;
                saw_snapshot = true;
                let pending_attempts = pending_delete_attempts_for_feed_snapshot(
                    &state.pending_window_deletes,
                    id,
                    &windows,
                    first_snapshot,
                );
                for attempt in pending_attempts {
                    crate::spawn_pending_window_delete_attempt(
                        app.clone(),
                        Arc::clone(state),
                        conn.clone(),
                        attempt,
                    );
                }
                let pending_hides = pending_hide_posts_for_feed_snapshot(
                    &state.pending_window_hides,
                    id,
                    &windows,
                    first_snapshot,
                );
                for hide in pending_hides {
                    crate::spawn_pending_window_hide_post(Arc::clone(state), conn.clone(), hide);
                }
                // Refresh this library's active-transfer cache so the desktop
                // close guard can see a remote window's in-flight transfer (the
                // desktop sees no remote `/ws`; the feed bit is its only signal).
                // The library_id is constant per devserver; an empty snapshot
                // carries none, but then there are no windows to guard either.
                if let Some(library_id) = windows.first().map(|r| r.library_id.clone()) {
                    let active: Vec<String> = windows
                        .iter()
                        .filter(|r| r.active_transfer)
                        .map(native_label)
                        .collect();
                    state.refresh_devserver_active_transfers(&library_id, &active);
                }
                feed.write_frame(windows, set.tmux_connections);
                // Re-push the launcher feed: a devserver window change
                // shifts the merged launcher window set, so signal the embedded
                // host to re-assemble + re-push. The devserver only pushes on a
                // real change, so this is already change-gated.
                if let Some(embedded) = state.embedded() {
                    embedded.signal_library_change();
                }
                feed.change.notify_one();
            }
        },
    )
    .await
    .map_err(FeedError::from)
}

/// Subscribe to a connected devserver's pane-highlight COLOUR feed
/// (`GET /api/library/local-color/watch`): on each `{ color }` push,
/// refresh the launcher's per-devserver colour cache and -- only on a real
/// change -- re-push the library feed, so a NEW window of this devserver
/// reads the fresh `?pane=` colour at build. The workspace list is polled
/// because there is no `workspaces/watch`. Reconnects on a dropped socket
/// until `cancel` leaves `Running` or its sender drops, like the window feed.
pub(crate) fn spawn_devserver_color_watch(
    state: Arc<AppState>,
    id: String,
    conn: DevserverConn,
    mut cancel: watch::Receiver<DevserverWatcherStop>,
) {
    const RECONNECT_BACKOFF: Duration = Duration::from_secs(2);
    tauri::async_runtime::spawn(async move {
        loop {
            if (*cancel.borrow_and_update()).is_stopped() {
                return;
            }
            tokio::select! {
                _ = cancel.changed() => return,
                result = stream_color_feed(&state, &id, &conn) => {
                    if let Err(e) = result {
                        tracing::debug!(
                            devserver = %id,
                            error = %e,
                            "devserver colour feed disconnected; reconnecting",
                        );
                    }
                }
            }
            if (*cancel.borrow_and_update()).is_stopped() {
                return;
            }
            tokio::select! {
                _ = cancel.changed() => return,
                _ = tokio::time::sleep(RECONNECT_BACKOFF) => {}
            }
        }
    });
}

/// One `{ color }` frame of the devserver colour watch.
#[derive(serde::Deserialize)]
struct LocalColorFrame {
    color: Option<String>,
}

/// One connection's lifetime on the devserver colour watch: raw devservers auth
/// with bearer; gateway devservers auth with the devserver-gate cookie. Each
/// `{ color }` frame refreshes the per-devserver colour cache, re-pushing the
/// launcher feed only on a real change.
async fn stream_color_feed(
    state: &Arc<AppState>,
    id: &str,
    conn: &DevserverConn,
) -> Result<(), String> {
    let mut ws = if conn.gateway.is_some() {
        connect_gateway_ws(conn, "/api/library/local-color/watch").await?
    } else {
        connect_raw_ws(
            conn,
            "/api/library/local-color/watch",
            "colour watch",
            "colour watch",
        )
        .await
        .map_err(|error| error.message)?
    };
    // Same keepalive Ping + read-deadline as the window feed so a half-open
    // colour socket self-heals instead of pending forever. The colour feed does
    // NOT drive the Unreachable flag (the window feed owns it -- one writer).
    keepalive_pump(&mut ws, FEED_PING_INTERVAL, FEED_MAX_MISSED, |text| {
        if let Ok(frame) = serde_json::from_str::<LocalColorFrame>(text) {
            if state.devserver_feed.set_color(id.to_string(), frame.color) {
                if let Some(embedded) = state.embedded() {
                    embedded.signal_library_change();
                }
            }
        }
    })
    .await
}

/// Spawn a connected devserver's window watcher: one [`watch_loop`] driven by the
/// devserver's `/api/library/windows/watch` feed, opening windows as remote SPA
/// webviews. Returns the `cancel` (a `watch::Sender`) -- send
/// [`DevserverWatcherStop::CloseWindows`] on disconnect, or
/// [`DevserverWatcherStop::RetireKeepWindows`] from
/// `mark_devserver_control_exited` when the control process exits.
///
/// The `library_id` (`lib-<hex>`) is NOT needed up front: an EMPTY feed is valid
/// (a devserver with no windows, or one the user emptied before disconnecting),
/// so the watcher learns the id LAZILY from the first record (`watch_loop`). The
/// initial seed is best-effort -- an empty or failed fetch is fine; the `/watch`
/// WS pushes the authoritative snapshot on connect.
pub(crate) async fn spawn_devserver_window_watcher(
    id: String,
    app: AppHandle,
    conn: DevserverConn,
) -> Result<
    (
        watch::Sender<DevserverWatcherStop>,
        Arc<Mutex<DevserverWindowSnapshot>>,
        Arc<WatcherViewState>,
    ),
    String,
> {
    let seed = crate::devserver::fetch_library_windows(&id, &conn)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(
                devserver = %id,
                %error,
                "devserver window list failed; seeding no windows until the watch feed's first snapshot"
            );
            Vec::new()
        });
    let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::from(seed)));
    // A handle on the snapshot for the caller's launcher feed: the same
    // Arc the feed task mutates, so the launcher reads this devserver's live windows.
    let snapshot_handle = Arc::clone(&snapshot);
    let change = Arc::new(Notify::new());
    let (cancel_tx, cancel_rx) = watch::channel(DevserverWatcherStop::Running);
    // Shared state so the feed task can refresh the active-transfer cache the
    // close guard reads for this devserver's windows.
    let state = Arc::clone(app.state::<Arc<AppState>>().inner());
    let pending_deletes = Arc::clone(&state.pending_window_deletes);
    let pending_hides = Arc::clone(&state.pending_window_hides);
    // The WS feed task owns a `conn` clone, pushes changes into `snapshot` +
    // wakes `change`, and stops when `cancel` leaves `Running` or its sender
    // drops.
    // No frame has vouched for a socket yet: the seed is a list read once.
    let feed = DevserverWindowFeed {
        snapshot,
        live: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        change: Arc::clone(&change),
    };
    let devserver_id = id.clone();
    tauri::async_runtime::spawn(run_devserver_window_feed(
        id,
        app.clone(),
        conn.clone(),
        feed.clone(),
        state,
        cancel_rx.clone(),
    ));
    // Shares the feed's lifetime and stop signal: the feed socket survives a
    // session expiry silently, so nothing else on this connection would notice
    // the cap passing.
    tauri::async_runtime::spawn(run_gateway_session_refresh(conn.clone(), cancel_rx.clone()));
    let view = Arc::new(WatcherViewState::with_pending(
        pending_deletes,
        pending_hides,
    ));
    view.set_devserver_id(devserver_id);
    let surface = TauriNativeSurface {
        app,
        opener: WindowOpener::Remote { conn },
        builds: WindowBuilds::new(Arc::clone(&change), Arc::clone(&view)),
        remote_launches: Arc::new(RemoteLaunches::default()),
        applied_titles: Arc::new(Mutex::new(HashMap::new())),
    };
    // A handle on the view for the caller so the close handler can bury THIS
    // devserver's windows through it: a bury flips `should_show` false and
    // the reconcile CLOSES the webview (drops the `/ws`), so the launcher dot
    // reflects hidden -- unlike a bare `window.hide()`, which keeps the `/ws` live.
    let view_handle = Arc::clone(&view);
    let mut cancel_loop = cancel_rx;
    tauri::async_runtime::spawn(watch_loop(None, feed, surface, view, async move {
        loop {
            let stop = *cancel_loop.borrow_and_update();
            if let Some(stop) = stop.watch_loop_stop() {
                return stop;
            }
            if cancel_loop.changed().await.is_err() {
                return WatchLoopStop::CloseWindows;
            }
        }
    }));
    Ok((cancel_tx, snapshot_handle, view_handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec() -> WindowRecord {
        WindowRecord {
            window_id: "w-1".into(),
            library_id: "lib-test".into(),
            kind: chan_server::WindowKind::Terminal,
            title: "Terminal".into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: None,
            prefix: "/terminal".into(),
            token: "tok-1".into(),
            persisted: true,
            connected: false,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: chan_server::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        }
    }

    /// A mock app whose desktop config is the file at `config`, holding one
    /// open window of the local `record` at `loaded`, the URL its page shows
    /// once it has taken its token out of it.
    fn local_window_app(
        config: &std::path::Path,
        record: &WindowRecord,
        loaded: &tauri::Url,
    ) -> tauri::App<tauri::test::MockRuntime> {
        let app = tauri::test::mock_app();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            config.to_path_buf(),
        )));
        app.manage(Arc::new(AppState::with_store(store)));
        tauri::WebviewWindowBuilder::new(
            &app,
            native_label(record),
            tauri::WebviewUrl::External(loaded.clone()),
        )
        .build()
        .expect("a mock window");
        app
    }

    fn local_record() -> WindowRecord {
        WindowRecord {
            library_id: LOCAL_LIBRARY_ID.into(),
            token: "tok".into(),
            ..rec()
        }
    }

    const LOCAL_ADDR: &str = "127.0.0.1:1234";
    const LOADED: &str = "http://127.0.0.1:1234/terminal/index.html?w=w-1&transparent=1";

    /// A local window is navigated by a Reload and by nothing else: a pass
    /// without one leaves its page alone, a Reload navigates it once to the
    /// URL its record's token rides on, and the passes after it leave it
    /// alone again, so a feed change never navigates every local window.
    #[test]
    fn a_local_refresh_navigates_only_for_a_reload() {
        let dir = tempfile::tempdir().expect("config dir");
        let record = local_record();
        let loaded: tauri::Url = LOADED.parse().expect("the loaded URL");
        let app = local_window_app(&dir.path().join("config.json"), &record, &loaded);
        let addr: SocketAddr = LOCAL_ADDR.parse().expect("address");
        let window = app
            .get_webview_window(&native_label(&record))
            .expect("the window");
        let in_page = std::cell::Cell::new(0);
        let pass = |reload: bool| {
            refresh_local_window(app.handle(), addr, &record, reload, |_| {
                in_page.set(in_page.get() + 1)
            })
        };

        pass(false);
        assert_eq!(
            window.url().expect("url"),
            loaded,
            "a pass without a Reload navigates nothing"
        );
        pass(true);
        let navigated = window.url().expect("url");
        assert_eq!(navigated.path(), "/terminal/index.html", "{navigated}");
        assert!(
            navigated
                .query_pairs()
                .any(|(key, value)| key == "t" && value == "tok"),
            "a Reload navigates to the URL with the record's token: {navigated}"
        );
        // The page takes its token out of the URL again.
        window.navigate(loaded.clone()).expect("mock navigation");
        for _ in 0..3 {
            pass(false);
        }
        assert_eq!(
            window.url().expect("url"),
            loaded,
            "the passes after a Reload navigate nothing"
        );
        assert_eq!(
            in_page.get(),
            0,
            "a navigated Reload is not reloaded in page too"
        );
    }

    /// The desktop answered the Reload before the watcher's pass, so one the
    /// pass cannot navigate (here the desktop config cannot be read, so no
    /// target can be composed) reloads the window in page instead of leaving
    /// the user with nothing. A Reload of a window that is not open reloads
    /// nothing and builds nothing.
    #[test]
    fn a_local_reload_that_cannot_navigate_reloads_in_page() {
        let dir = tempfile::tempdir().expect("config dir");
        let config = dir.path().join("config.json");
        std::fs::write(&config, "not json").expect("a config that cannot be read");
        let record = local_record();
        let loaded: tauri::Url = LOADED.parse().expect("the loaded URL");
        let app = local_window_app(&config, &record, &loaded);
        let addr: SocketAddr = LOCAL_ADDR.parse().expect("address");
        let label = native_label(&record);
        let in_page = std::cell::RefCell::new(Vec::new());

        refresh_local_window(app.handle(), addr, &record, true, |window| {
            in_page.borrow_mut().push(window.label().to_string())
        });
        assert_eq!(
            *in_page.borrow(),
            [label.as_str()],
            "the Reload reloads that window in page"
        );
        let window = app.get_webview_window(&label).expect("the window");
        assert_eq!(window.url().expect("url"), loaded, "and navigates nothing");

        refresh_local_window(app.handle(), addr, &record, false, |window| {
            in_page.borrow_mut().push(window.label().to_string())
        });
        let closed = WindowRecord {
            window_id: "w-2".into(),
            ..record.clone()
        };
        refresh_local_window(app.handle(), addr, &closed, true, |window| {
            in_page.borrow_mut().push(window.label().to_string())
        });
        assert_eq!(
            in_page.borrow().len(),
            1,
            "a pass without a Reload, and a Reload of a window that is not open, reload nothing"
        );
        assert!(
            app.get_webview_window(&native_label(&closed)).is_none(),
            "a Reload builds no window"
        );
    }

    #[derive(Default)]
    struct CaptionSurface {
        titles: std::cell::RefCell<HashMap<String, String>>,
        calls: std::cell::RefCell<Vec<&'static str>>,
    }

    impl NativeSurface for CaptionSurface {
        fn open_labels(&self, library_id: &str) -> HashSet<String> {
            let prefix = format!("{library_id}::");
            self.titles
                .borrow()
                .keys()
                .filter(|label| label.starts_with(&prefix))
                .cloned()
                .collect()
        }

        fn open(&self, record: &WindowRecord) {
            self.calls.borrow_mut().push("open");
            self.titles.borrow_mut().insert(
                native_label(record),
                serve::watched_window_title(record, None),
            );
        }

        fn refresh(&self, record: &WindowRecord, _reload: bool) {
            self.calls.borrow_mut().push("refresh");
            self.titles.borrow_mut().insert(
                native_label(record),
                serve::watched_window_title(record, None),
            );
        }

        fn close(&self, label: &str) {
            self.calls.borrow_mut().push("close");
            self.titles.borrow_mut().remove(label);
        }
    }

    #[test]
    fn caption_only_reconcile_refreshes_open_window() {
        let surface = CaptionSurface::default();
        let record = rec();
        let label = native_label(&record);
        crate::window_watcher::reconcile(
            "lib-test",
            std::slice::from_ref(&record),
            &HashSet::new(),
            &surface,
        );
        surface.calls.borrow_mut().clear();

        let mut renamed = record;
        renamed.label = "Morning".into();
        crate::window_watcher::reconcile(
            "lib-test",
            std::slice::from_ref(&renamed),
            &HashSet::new(),
            &surface,
        );
        assert_eq!(surface.calls.borrow().as_slice(), ["refresh"]);
        let title = surface.titles.borrow().get(&label).cloned().unwrap();
        assert_eq!(title, serve::watched_window_title(&renamed, None));
        assert!(title.contains("Morning"));
    }

    #[test]
    fn caption_hidden_window_reopens_with_latest_title() {
        let surface = CaptionSurface::default();
        let record = rec();
        let label = native_label(&record);
        crate::window_watcher::reconcile(
            "lib-test",
            std::slice::from_ref(&record),
            &HashSet::new(),
            &surface,
        );
        surface.calls.borrow_mut().clear();

        let mut hidden = record;
        hidden.hidden = true;
        hidden.label = "Evening".into();
        crate::window_watcher::reconcile(
            "lib-test",
            std::slice::from_ref(&hidden),
            &HashSet::new(),
            &surface,
        );
        assert_eq!(surface.calls.borrow().as_slice(), ["close"]);
        assert!(!surface.titles.borrow().contains_key(&label));
        surface.calls.borrow_mut().clear();

        hidden.hidden = false;
        crate::window_watcher::reconcile(
            "lib-test",
            std::slice::from_ref(&hidden),
            &HashSet::new(),
            &surface,
        );
        assert_eq!(surface.calls.borrow().as_slice(), ["open"]);
        let title = surface.titles.borrow().get(&label).cloned().unwrap();
        assert_eq!(title, serve::watched_window_title(&hidden, None));
        assert!(title.contains("Evening"));
    }

    #[test]
    fn a_record_holds_this_desktops_page_by_its_holder_tag() {
        let mut record = rec();
        record.connected = true;
        assert!(
            holds_window(&record, Some("mine")),
            "an older server falls back to connected"
        );
        record.holders = Some(vec!["other".into(), "mine".into()]);
        assert!(
            holds_window(&record, Some("mine")),
            "this tag among holders keeps the page"
        );
        record.holders = Some(vec!["other".into()]);
        assert!(
            !holds_window(&record, Some("mine")),
            "another tag alone does not hold this page"
        );
        record.holders = Some(Vec::new());
        assert!(
            !holds_window(&record, Some("mine")),
            "an empty holder list does not hold this page"
        );
        record.holders = Some(vec!["other".into()]);
        assert!(
            holds_window(&record, None),
            "an untagged desktop falls back to connected"
        );
    }

    struct BuildSurface {
        builds: WindowBuilds,
        opens: std::cell::Cell<usize>,
        completion: std::cell::RefCell<Option<BuildCompletion>>,
    }

    impl NativeSurface for BuildSurface {
        fn open_labels(&self, library_id: &str) -> HashSet<String> {
            self.builds
                .open_labels(&format!("{library_id}::"), HashSet::new())
        }
        fn open(&self, record: &WindowRecord) {
            let label = native_label(record);
            if !self.builds.begin(record, false) {
                return;
            }
            self.opens.set(self.opens.get() + 1);
            *self.completion.borrow_mut() = Some(self.builds.completion(label));
        }
        fn close(&self, label: &str) {
            self.builds.remove(label);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_window_build_reopens_after_its_dispatch_deadline() {
        let surface = BuildSurface {
            builds: WindowBuilds::new(
                Arc::new(Notify::new()),
                Arc::new(WatcherViewState::default()),
            ),
            opens: std::cell::Cell::new(0),
            completion: std::cell::RefCell::new(None),
        };
        let record = rec();
        let label = native_label(&record);
        let reconcile = || {
            crate::window_watcher::reconcile(
                &record.library_id,
                std::slice::from_ref(&record),
                &HashSet::new(),
                &surface,
            )
        };
        reconcile();
        reconcile();
        assert_eq!(surface.opens.get(), 1, "a pending build is not duplicated");
        surface.completion.borrow_mut().take().unwrap()(Err("native builder failed".into()));
        assert!(
            !surface.builds.contains(&label),
            "a failed native build must release the pending label"
        );
        reconcile();
        assert_eq!(
            surface.opens.get(),
            1,
            "a failed build must keep its dispatch deadline"
        );
        tokio::time::advance(RETRY_NUDGE).await;
        reconcile();
        assert_eq!(surface.opens.get(), 2, "the desired window must be retried");
        // A successful retry leaves only the observed native window in the set.
        surface.completion.borrow_mut().take().unwrap()(Ok(()));
        assert!(!surface.builds.contains(&label));
        assert_eq!(
            surface
                .builds
                .open_labels("lib-test::", HashSet::from([label.clone()])),
            HashSet::from([label])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failed_window_build_retries_without_a_feed_change() {
        let record = retry_record("native-build-timer", 0);
        let harness = RetryHarness::start(vec![record.clone()], true, false).await;
        tokio::time::advance(RETRY_NUDGE).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            harness.times(&record),
            vec![0, 15],
            "a failed build must retry without a feed change"
        );
        harness.stop(WatchLoopStop::CloseWindows).await;
    }

    #[derive(Clone)]
    struct RetryFeed {
        records: Arc<Mutex<DevserverWindowSnapshot>>,
        nudge: Arc<Notify>,
        reads: Arc<std::sync::atomic::AtomicUsize>,
        // The production feed over `records`, so a pass reads what the
        // watcher reads from a devserver's feed, up or down.
        inner: DevserverWindowFeed,
    }

    impl WindowFeed for RetryFeed {
        fn snapshot(&self) -> Vec<WindowRecord> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.snapshot()
        }
        fn change_notify(&self) -> Arc<Notify> {
            Arc::clone(&self.nudge)
        }
    }

    struct RetrySurface {
        launches: RemoteLaunches,
        builds: WindowBuilds,
        tickets: serve::RetargetTickets,
        live: Mutex<HashSet<String>>,
        attempts: Mutex<Vec<(String, tokio::time::Instant)>>,
        held: Mutex<Vec<(String, serve::RetargetTicket)>>,
        hold: std::sync::atomic::AtomicBool,
        // Opens held by the test: first while their URL resolves, then as
        // builds queued on the main thread.
        hold_opens: bool,
        resolving: Mutex<Vec<String>>,
        queued: Mutex<Vec<(String, BuildCompletion)>>,
        // Whether each retarget dispatch raises its window, in order.
        raises: Mutex<Vec<(String, bool)>>,
        // Whether the windows are a gateway devserver's.
        gateway: bool,
    }

    impl RetrySurface {
        /// Finish every held open's URL resolution through the production
        /// marker check, queueing its build.
        fn resolve_opens(self: &Arc<Self>) {
            let labels = std::mem::take(&mut *self.resolving.lock().unwrap());
            for label in labels {
                let fail = {
                    let surface = Arc::clone(self);
                    let label = label.clone();
                    move |error: String| {
                        surface.launches.fail(
                            &label,
                            false,
                            &surface.tickets,
                            None,
                            &surface.builds,
                            error,
                        )
                    }
                };
                let destroy = {
                    let surface = Arc::clone(self);
                    let label = label.clone();
                    move || {
                        surface.live.lock().unwrap().remove(&label);
                    }
                };
                self.launches
                    .build_resolved(&label, &self.builds, fail, destroy, |completion| {
                        self.queued
                            .lock()
                            .unwrap()
                            .push((label.clone(), completion));
                        Ok(())
                    });
            }
        }

        /// Run every queued build on the main thread: the window exists
        /// before its completion runs.
        fn land_builds(&self) {
            let queued = std::mem::take(&mut *self.queued.lock().unwrap());
            for (label, completion) in queued {
                self.live.lock().unwrap().insert(label);
                completion(Ok(()));
            }
        }
    }

    impl NativeSurface for Arc<RetrySurface> {
        fn retain_attempts(&self, desired: &HashSet<String>, actual: &HashSet<String>) {
            self.launches.retain_attempts(&self.builds, desired, actual);
        }

        fn retry_deadline(&self) -> Option<tokio::time::Instant> {
            self.launches.retry_deadline(&self.builds)
        }

        fn retire(&self, stop: WatchLoopStop) {
            self.launches.retire(&self.builds, stop);
        }

        fn open_labels(&self, library_id: &str) -> HashSet<String> {
            self.builds.open_labels(
                &format!("{library_id}::"),
                self.live.lock().unwrap().clone(),
            )
        }
        fn open(&self, record: &WindowRecord) {
            let label = native_label(record);
            if !self.builds.begin(record, self.gateway) {
                return;
            }
            self.attempts
                .lock()
                .unwrap()
                .push((label.clone(), tokio::time::Instant::now()));
            if self.hold_opens {
                self.launches
                    .begin_remote(record, self.gateway, false, &self.tickets);
                self.resolving.lock().unwrap().push(label);
                return;
            }
            self.builds
                .complete(&label, Err("native build refused".into()));
        }
        fn refresh(&self, record: &WindowRecord, reload: bool) {
            let label = native_label(record);
            let present = self.live.lock().unwrap().contains(&label);
            let Some(retarget) = self.launches.admit(record, self.gateway, reload, present) else {
                return;
            };
            self.raises
                .lock()
                .unwrap()
                .push((label.clone(), retarget.raises()));
            let ticket = self
                .launches
                .begin_remote(record, self.gateway, true, &self.tickets)
                .unwrap();
            self.attempts
                .lock()
                .unwrap()
                .push((label.clone(), tokio::time::Instant::now()));
            if self.hold.load(std::sync::atomic::Ordering::SeqCst) {
                self.held.lock().unwrap().push((label, ticket));
            } else {
                self.launches.finish_retarget(
                    &label,
                    &self.tickets,
                    &ticket,
                    &self.builds,
                    Ok(serve::RetargetOutcome::NotReady),
                );
            }
        }
        fn close(&self, label: &str) {
            self.builds.remove(label);
            self.launches.forget(label);
            self.live.lock().unwrap().remove(label);
            self.tickets.cancel(label);
        }
    }

    struct RetryHarness {
        feed: RetryFeed,
        surface: Arc<RetrySurface>,
        view: Arc<WatcherViewState>,
        pending_deletes: Arc<PendingDeleteState>,
        stop: tokio::sync::oneshot::Sender<WatchLoopStop>,
        task: tokio::task::JoinHandle<()>,
        started: tokio::time::Instant,
    }

    impl RetryHarness {
        async fn start(records: Vec<WindowRecord>, build: bool, hold: bool) -> Self {
            Self::start_with(records, build, hold, false).await
        }

        async fn start_with(
            records: Vec<WindowRecord>,
            build: bool,
            hold: bool,
            hold_opens: bool,
        ) -> Self {
            Self::start_on(records, build, hold, hold_opens, false).await
        }

        /// Held retargets of live windows, a gateway devserver's when
        /// `gateway`.
        async fn start_gateway(records: Vec<WindowRecord>, gateway: bool) -> Self {
            Self::start_on(records, false, true, false, gateway).await
        }

        async fn start_on(
            records: Vec<WindowRecord>,
            build: bool,
            hold: bool,
            hold_opens: bool,
            gateway: bool,
        ) -> Self {
            let library_id = records[0].library_id.clone();
            let nudge = Arc::new(Notify::new());
            // The feed's connection is up until a test ends its round.
            let inner = DevserverWindowFeed {
                snapshot: Arc::new(Mutex::new(records.clone().into())),
                live: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                change: Arc::clone(&nudge),
            };
            let feed = RetryFeed {
                records: Arc::clone(&inner.snapshot),
                nudge: Arc::clone(&nudge),
                reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                inner,
            };
            let pending_deletes = Arc::new(PendingDeleteState::default());
            let view = Arc::new(WatcherViewState::with_pending_deletes(Arc::clone(
                &pending_deletes,
            )));
            let surface = Arc::new(RetrySurface {
                launches: RemoteLaunches::default(),
                builds: WindowBuilds::new(nudge, Arc::clone(&view)),
                tickets: serve::RetargetTickets::default(),
                live: Mutex::new(if build {
                    HashSet::new()
                } else {
                    records.iter().map(native_label).collect()
                }),
                attempts: Mutex::new(Vec::new()),
                held: Mutex::new(Vec::new()),
                hold: std::sync::atomic::AtomicBool::new(hold),
                hold_opens,
                resolving: Mutex::new(Vec::new()),
                queued: Mutex::new(Vec::new()),
                raises: Mutex::new(Vec::new()),
                gateway,
            });
            let (stop, stopped) = tokio::sync::oneshot::channel();
            let task = tokio::spawn({
                let feed = feed.clone();
                let surface = Arc::clone(&surface);
                let view = Arc::clone(&view);
                async move {
                    watch_loop(Some(&library_id), feed, surface, view, async {
                        stopped.await.unwrap()
                    })
                    .await;
                }
            });
            let harness = Self {
                feed,
                surface,
                view,
                pending_deletes,
                stop,
                task,
                started: tokio::time::Instant::now(),
            };
            harness.after_pass(0).await;
            harness
        }

        async fn after_pass(&self, previous: usize) {
            for _ in 0..100 {
                tokio::task::yield_now().await;
                if self.feed.reads.load(std::sync::atomic::Ordering::SeqCst) > previous {
                    return;
                }
            }
            panic!("the production watch loop must reconcile after its wake");
        }

        async fn feed_wake(&self) {
            let previous = self.feed.reads.load(std::sync::atomic::Ordering::SeqCst);
            self.feed.nudge.notify_one();
            self.after_pass(previous).await;
        }

        async fn view_wake(&self) {
            let previous = self.feed.reads.load(std::sync::atomic::Ordering::SeqCst);
            self.view.unbury("lib-unused::w-other");
            self.after_pass(previous).await;
        }

        fn times(&self, record: &WindowRecord) -> Vec<u64> {
            let label = native_label(record);
            self.surface
                .attempts
                .lock()
                .unwrap()
                .iter()
                .filter(|(window, _)| *window == label)
                .map(|(_, at)| at.duration_since(self.started).as_secs())
                .collect()
        }

        async fn stop(self, stop: WatchLoopStop) -> Arc<RetrySurface> {
            self.stop.send(stop).unwrap();
            self.task.await.unwrap();
            self.surface
        }
    }

    fn retry_record(library: &str, index: usize) -> WindowRecord {
        WindowRecord {
            library_id: format!("lib-{library}"),
            window_id: format!("w-{index}"),
            ..rec()
        }
    }

    impl RetryHarness {
        fn request_reload(
            &self,
            record: &WindowRecord,
            connected: bool,
            view: Option<&WatcherViewState>,
        ) -> bool {
            request_devserver_reload(&native_label(record), connected, view)
        }

        fn finish_requested(
            &self,
            record: &WindowRecord,
            ticket: &serve::RetargetTicket,
            outcome: Result<serve::RetargetOutcome, String>,
        ) {
            self.surface.launches.finish_retarget(
                &native_label(record),
                &self.surface.tickets,
                ticket,
                &self.surface.builds,
                outcome,
            );
        }

        fn waiting_since(&self, record: &WindowRecord, second: u64) {
            let state = self.surface.launches.0.lock().unwrap();
            assert_eq!(
                state.entries.len(),
                1,
                "one window keeps exactly one attempt"
            );
            let attempt = state.entries.get(&native_label(record)).unwrap();
            assert!(
                attempt.phase == LaunchPhase::Waiting,
                "the newest refusal must leave the watcher waiting"
            );
            assert_eq!(
                attempt.key,
                RemoteLaunchKey::from_record(record, self.surface.gateway),
                "the newest target keeps retry ownership"
            );
            assert_eq!(
                attempt.attempted_at.duration_since(self.started).as_secs(),
                second,
                "the newest dispatch sets the automatic retry deadline"
            );
        }

        async fn drain(&self) {
            for _ in 0..100 {
                tokio::task::yield_now().await;
            }
        }

        fn raised(&self, record: &WindowRecord) -> Vec<bool> {
            let label = native_label(record);
            self.surface
                .raises
                .lock()
                .unwrap()
                .iter()
                .filter(|(window, _)| *window == label)
                .map(|(_, raised)| *raised)
                .collect()
        }

        /// The feed pushes `record` with its window's socket `connected`.
        async fn set_connected(&self, record: &WindowRecord, connected: bool) {
            let mut pushed = record.clone();
            pushed.connected = connected;
            self.feed.records.lock().unwrap().windows = vec![pushed];
            self.feed_wake().await;
        }

        fn applied(&self, record: &WindowRecord) -> bool {
            self.surface
                .launches
                .0
                .lock()
                .unwrap()
                .entries
                .get(&native_label(record))
                .is_some_and(|attempt| attempt.phase == LaunchPhase::Applied)
        }

        /// Settle the first pass's held retarget of a live window as
        /// navigated.
        async fn navigate_first(&self, record: &WindowRecord) {
            let (_, ticket) = self.surface.held.lock().unwrap().pop().unwrap();
            self.finish_requested(record, &ticket, Ok(serve::RetargetOutcome::Navigated));
            self.drain().await;
        }

        /// A Reload at t=5 that finds its target not ready, then the feed
        /// pushing the window's socket `connected` before the timer's try
        /// comes due at t=20.
        async fn refused_reload_then_timer(&self, record: &WindowRecord, connected: bool) {
            tokio::time::advance(Duration::from_secs(5)).await;
            assert!(self.request_reload(record, true, Some(&self.view)));
            self.drain().await;
            let (_, ticket) = self.surface.held.lock().unwrap().pop().unwrap();
            self.finish_requested(record, &ticket, Ok(serve::RetargetOutcome::NotReady));
            self.drain().await;
            self.waiting_since(record, 5);
            self.set_connected(record, connected).await;
            tokio::time::advance(RETRY_NUDGE).await;
            self.drain().await;
        }
    }

    async fn reload_race(reload_first: bool, newer_finishes_first: bool) {
        let mut record = retry_record(
            if reload_first {
                "reload-then-feed"
            } else {
                "feed-then-reload"
            },
            usize::from(newer_finishes_first),
        );
        let harness = RetryHarness::start(vec![record.clone()], false, true).await;
        let (_, initial) = harness.surface.held.lock().unwrap().pop().unwrap();
        let first = if reload_first {
            harness.surface.launches.finish_retarget(
                &native_label(&record),
                &harness.surface.tickets,
                &initial,
                &harness.surface.builds,
                Ok(serve::RetargetOutcome::Navigated),
            );
            harness.drain().await;
            tokio::time::advance(Duration::from_secs(5)).await;
            assert!(harness.request_reload(&record, true, Some(&harness.view)));
            harness.drain().await;
            harness.surface.held.lock().unwrap().pop().unwrap().1
        } else {
            initial
        };
        tokio::time::advance(Duration::from_secs(if reload_first { 1 } else { 5 })).await;
        if reload_first {
            record.token = "new-feed-token".into();
            harness.feed.records.lock().unwrap().windows = vec![record.clone()];
            harness.feed_wake().await;
        } else {
            assert!(harness.request_reload(&record, true, Some(&harness.view)));
            harness.drain().await;
        }
        let (_, second) = harness.surface.held.lock().unwrap().pop().unwrap();
        for newer in [newer_finishes_first, !newer_finishes_first] {
            let ticket = if newer { &second } else { &first };
            if newer != reload_first {
                harness.finish_requested(&record, ticket, Ok(serve::RetargetOutcome::NotReady));
            } else {
                harness.surface.launches.finish_retarget(
                    &native_label(&record),
                    &harness.surface.tickets,
                    ticket,
                    &harness.surface.builds,
                    Ok(serve::RetargetOutcome::NotReady),
                );
            }
            harness.drain().await;
        }
        let last = if reload_first { 6 } else { 5 };
        harness.waiting_since(&record, last);
        let expected = if reload_first {
            vec![0, 5, 6]
        } else {
            vec![0, 5]
        };
        tokio::time::advance(Duration::from_secs(14)).await;
        harness.drain().await;
        assert_eq!(
            harness.times(&record),
            expected,
            "stale completion cannot advance the newer deadline"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        harness.drain().await;
        let mut expected = expected;
        expected.push(last + 15);
        assert_eq!(
            harness.times(&record),
            expected,
            "the newest refusal must retry automatically at its dispatch deadline"
        );
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn reload_after_watcher_old_completion_first() {
        reload_race(false, false).await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_after_watcher_new_completion_first() {
        reload_race(false, true).await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_before_feed_old_completion_first() {
        reload_race(true, false).await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_before_feed_new_completion_first() {
        reload_race(true, true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn reload_inside_interval_resets_automatic_deadline() {
        let record = retry_record("reload-interval", 0);
        let harness = RetryHarness::start(vec![record.clone()], false, false).await;
        harness
            .surface
            .hold
            .store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(harness.request_reload(&record, true, Some(&harness.view)));
        harness.drain().await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5],
            "Reload bypasses the same-target interval"
        );
        let (_, ticket) = harness.surface.held.lock().unwrap().pop().unwrap();
        harness.finish_requested(&record, &ticket, Ok(serve::RetargetOutcome::NotReady));
        harness.drain().await;
        harness.waiting_since(&record, 5);
        tokio::time::advance(Duration::from_secs(1)).await;
        harness.feed_wake().await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5],
            "an unrelated wake adds no requested attempt"
        );
        tokio::time::advance(Duration::from_secs(13)).await;
        harness.drain().await;
        assert_eq!(harness.times(&record), vec![0, 5]);
        tokio::time::advance(Duration::from_secs(1)).await;
        harness.drain().await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5, 20],
            "Reload owns the next fifteen-second interval"
        );
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn reload_requests_coalesce_until_the_next_pass() {
        let record = retry_record("reload-coalesce", 0);
        let harness = RetryHarness::start(vec![record.clone()], false, true).await;
        tokio::time::advance(Duration::from_secs(5)).await;
        for _ in 0..3 {
            assert!(harness.request_reload(&record, true, Some(&harness.view)));
        }
        assert_eq!(
            harness.times(&record),
            vec![0],
            "Reload queues without dispatching before the watcher pass"
        );
        harness.drain().await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5],
            "one pass consumes repeated Reload requests once"
        );
        harness.feed_wake().await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5],
            "a consumed request does not survive the pass"
        );
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    async fn requested_failure(failure: &str) {
        let record = retry_record(&format!("reload-{failure}"), 0);
        let harness = RetryHarness::start(vec![record.clone()], false, true).await;
        let (_, initial) = harness.surface.held.lock().unwrap().pop().unwrap();
        harness.surface.launches.finish_retarget(
            &native_label(&record),
            &harness.surface.tickets,
            &initial,
            &harness.surface.builds,
            Ok(serve::RetargetOutcome::Navigated),
        );
        harness.drain().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(harness.request_reload(&record, true, Some(&harness.view)));
        harness.drain().await;
        let (_, ticket) = harness.surface.held.lock().unwrap().pop().unwrap();
        let installs = std::cell::Cell::new(0);
        let navigations = std::cell::Cell::new(0);
        let prepared = prepare_remote_navigation(
            std::future::ready(if failure == "resolve" {
                Err("resolve".into())
            } else {
                Ok("https://test.invalid/".into())
            }),
            || {
                installs.set(installs.get() + 1);
                if failure == "session" {
                    Err("session".into())
                } else {
                    Ok(())
                }
            },
        );
        harness
            .surface
            .launches
            .run_retarget(
                &native_label(&record),
                &harness.surface.tickets,
                &ticket,
                &harness.surface.builds,
                Retarget::Requested,
                prepared,
                |_, _| {
                    navigations.set(navigations.get() + 1);
                    std::future::ready(Err("navigation".into()))
                },
            )
            .await;
        assert_eq!(
            installs.get(),
            u32::from(failure != "resolve"),
            "resolution failure must skip session installation"
        );
        assert_eq!(
            navigations.get(),
            u32::from(failure == "navigation"),
            "preparation failure must skip native navigation"
        );
        harness.drain().await;
        harness.waiting_since(&record, 5);
        // The window's record reads not connected, so the timer tries again.
        tokio::time::advance(Duration::from_secs(15)).await;
        harness.drain().await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5, 20],
            "{failure}: a requested failure keeps an automatic retry"
        );
        harness.stop(WatchLoopStop::KeepWindows).await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_resolve_failure_keeps_retry_on_a_disconnected_record() {
        requested_failure("resolve").await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_session_failure_keeps_retry_on_a_disconnected_record() {
        requested_failure("session").await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_navigation_failure_keeps_retry_on_a_disconnected_record() {
        requested_failure("navigation").await;
    }

    async fn rejected_reload(action: &str) {
        let record = retry_record(&format!("reload-{action}"), 0);
        let harness = RetryHarness::start(vec![record.clone()], false, false).await;
        harness.drain().await;
        let label = native_label(&record);
        match action {
            "gone" => {
                harness.surface.live.lock().unwrap().remove(&label);
            }
            "removed" => harness.feed.records.lock().unwrap().windows.clear(),
            "closed" => {
                harness.pending_deletes.queue("test-connection", &record);
                harness.view.bury(&label);
                harness.surface.close(&label);
            }
            "buried" => harness.view.bury(&label),
            "hidden" => harness.feed.records.lock().unwrap().windows[0].hidden = true,
            "delete" => harness.pending_deletes.queue("test-connection", &record),
            _ => unreachable!(),
        }
        assert!(harness.request_reload(&record, true, Some(&harness.view)));
        harness.drain().await;
        assert_eq!(
            harness.times(&record),
            vec![0],
            "{action}: a Reload must neither dispatch nor build an ineligible window"
        );
        // A bare native disappearance leaves a desired feed record. Only a
        // later authoritative feed wake may rebuild it.
        if action != "gone" {
            tokio::time::advance(Duration::from_secs(60)).await;
            harness.feed_wake().await;
            assert_eq!(harness.times(&record), vec![0]);
        }
        harness.stop(WatchLoopStop::CloseWindows).await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_does_not_build_a_gone_window() {
        rejected_reload("gone").await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_does_not_dispatch_a_removed_record() {
        rejected_reload("removed").await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_does_not_dispatch_a_closed_window() {
        rejected_reload("closed").await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_does_not_dispatch_a_buried_window() {
        rejected_reload("buried").await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_does_not_dispatch_a_hidden_window() {
        rejected_reload("hidden").await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_does_not_dispatch_a_pending_delete() {
        rejected_reload("delete").await;
    }

    #[tokio::test(start_paused = true)]
    async fn reload_without_a_connection_is_not_handled() {
        let record = retry_record("reload-disconnected", 0);
        let harness = RetryHarness::start(vec![record.clone()], false, true).await;
        assert!(
            !harness.request_reload(&record, false, Some(&harness.view)),
            "a gone connection leaves Reload to the page"
        );
        harness.drain().await;
        assert_eq!(harness.times(&record), vec![0]);
        harness.stop(WatchLoopStop::CloseWindows).await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_without_a_view_is_not_handled() {
        let record = retry_record("reload-no-view", 0);
        let harness = RetryHarness::start(vec![record.clone()], false, true).await;
        assert!(
            !harness.request_reload(&record, true, None),
            "an absent watcher view leaves Reload to the page"
        );
        harness.drain().await;
        assert_eq!(harness.times(&record), vec![0]);
        harness.stop(WatchLoopStop::CloseWindows).await;
    }
    #[tokio::test(start_paused = true)]
    async fn reload_after_stop_is_not_handled() {
        for stop in [WatchLoopStop::KeepWindows, WatchLoopStop::CloseWindows] {
            let record = retry_record("reload-stopped", 0);
            let harness = RetryHarness::start(vec![record.clone()], false, true).await;
            let view = Arc::clone(&harness.view);
            harness.drain().await;
            assert!(harness.request_reload(&record, true, Some(&view)));
            let surface = harness.stop(stop).await;
            assert!(
                view.take_reload_requests().is_empty(),
                "stopping drops queued Reload requests"
            );
            let handled = request_devserver_reload(&native_label(&record), true, Some(&view));
            assert!(!handled, "a stopped watcher leaves Reload to the page");
            let (label, ticket) = surface.held.lock().unwrap().pop().unwrap();
            surface.launches.finish_retarget(
                &label,
                &surface.tickets,
                &ticket,
                &surface.builds,
                Ok(serve::RetargetOutcome::NotReady),
            );
            tokio::time::advance(Duration::from_secs(60)).await;
            assert!(surface.launches.0.lock().unwrap().entries.is_empty());
            assert!(surface.retry_deadline().is_none());
            assert_eq!(surface.attempts.lock().unwrap().len(), 1);
        }
    }

    async fn cadence_with_other_wakes(library: &str, offsets: &[u64]) {
        let records: Vec<_> = (0..offsets.len())
            .map(|i| retry_record(library, i))
            .collect();
        let harness = RetryHarness::start(vec![records[0].clone()], false, false).await;
        for second in 1..120 {
            tokio::time::advance(Duration::from_secs(1)).await;
            for (record, offset) in records.iter().zip(offsets) {
                if *offset == second {
                    harness
                        .surface
                        .live
                        .lock()
                        .unwrap()
                        .insert(native_label(record));
                    harness
                        .feed
                        .records
                        .lock()
                        .unwrap()
                        .windows
                        .push(record.clone());
                }
            }
            harness.feed_wake().await;
            harness.view_wake().await;
            let previous = harness.feed.reads.load(std::sync::atomic::Ordering::SeqCst);
            harness
                .surface
                .builds
                .complete("lib-unused::w-other", Ok(()));
            harness.after_pass(previous).await;
            for (record, offset) in records
                .iter()
                .zip(offsets)
                .filter(|(_, offset)| **offset <= second)
            {
                let expected: Vec<_> = (*offset..=second).step_by(15).collect();
                assert_eq!(
                    harness.times(record),
                    expected,
                    "{library}: other wakes must not advance a waiting window's retry"
                );
            }
        }
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn two_waiting_windows_keep_their_dispatch_intervals() {
        cadence_with_other_wakes("two-waiters", &[0, 5]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn ten_waiting_windows_keep_their_dispatch_intervals() {
        cadence_with_other_wakes("ten-waiters", &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn failed_native_build_waits_through_other_wakes() {
        let record = retry_record("build-waiter", 0);
        let harness = RetryHarness::start(vec![record.clone()], true, false).await;
        for second in 1..=30 {
            tokio::time::advance(Duration::from_secs(1)).await;
            harness.feed_wake().await;
            harness.view_wake().await;
            assert_eq!(
                harness.times(&record),
                (0..=second).step_by(15).collect::<Vec<_>>(),
                "a failed native build must wait fifteen seconds from dispatch"
            );
        }
        harness.stop(WatchLoopStop::CloseWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn one_retry_timer_drives_staggered_waiters_without_feed_changes() {
        let a = retry_record("timer-waiters", 0);
        let b = retry_record("timer-waiters", 1);
        let harness = RetryHarness::start(vec![a.clone()], false, false).await;
        tokio::time::advance(Duration::from_secs(5)).await;
        harness
            .surface
            .live
            .lock()
            .unwrap()
            .insert(native_label(&b));
        harness.feed.records.lock().unwrap().windows.push(b.clone());
        harness.feed_wake().await;
        assert_eq!(
            harness.times(&a),
            vec![0],
            "adding a waiter cannot retry the first window early"
        );
        for second in [15, 20, 30, 35, 45, 50] {
            let elapsed = tokio::time::Instant::now()
                .duration_since(harness.started)
                .as_secs();
            let previous = harness.feed.reads.load(std::sync::atomic::Ordering::SeqCst);
            tokio::time::advance(Duration::from_secs(second - elapsed)).await;
            harness.after_pass(previous).await;
            assert_eq!(
                harness.times(&a),
                (0..=second).step_by(15).collect::<Vec<_>>(),
                "the timer must service the first window's deadline"
            );
            assert_eq!(
                harness.times(&b),
                (5..=second).step_by(15).collect::<Vec<_>>(),
                "the timer must retain the staggered deadline"
            );
        }
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_changed_target_bypasses_the_waiting_interval() {
        let mut record = retry_record("changed-target", 0);
        let harness = RetryHarness::start(vec![record.clone()], false, false).await;
        tokio::time::advance(Duration::from_secs(5)).await;
        record.token = "replacement-token".into();
        harness.feed.records.lock().unwrap().windows = vec![record.clone()];
        harness.feed_wake().await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5],
            "a changed target must be tried immediately"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        harness.feed_wake().await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5],
            "the replacement target owns a fresh dispatch interval"
        );
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_refusal_wakes_an_overdue_waiter_without_spinning() {
        let record = retry_record("late-refusal", 0);
        let harness = RetryHarness::start(vec![record.clone()], false, true).await;
        tokio::time::advance(Duration::from_secs(20)).await;
        harness.feed_wake().await;
        assert_eq!(
            harness.times(&record),
            vec![0],
            "an in-flight probe is not duplicated at its deadline"
        );
        let reads = harness.feed.reads.load(std::sync::atomic::Ordering::SeqCst);
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            harness.feed.reads.load(std::sync::atomic::Ordering::SeqCst),
            reads,
            "an overdue in-flight attempt must not spin the loop"
        );
        let (label, ticket) = harness.surface.held.lock().unwrap().pop().unwrap();
        harness
            .surface
            .hold
            .store(false, std::sync::atomic::Ordering::SeqCst);
        harness.surface.launches.finish_retarget(
            &label,
            &harness.surface.tickets,
            &ticket,
            &harness.surface.builds,
            Ok(serve::RetargetOutcome::NotReady),
        );
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            harness.times(&record),
            vec![0, 20],
            "settling an overdue refusal must wake the next try immediately"
        );
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    /// Stop the watcher while its first pass's open is in flight, then let
    /// the open finish. `queued` says whether its build had passed the
    /// marker check before the stop. Answers whether the window is open.
    async fn a_build_in_flight_at_the_stop(stop: WatchLoopStop, queued: bool) -> bool {
        let record = retry_record(if queued { "queued" } else { "resolving" }, 0);
        let harness = RetryHarness::start_with(vec![record.clone()], true, false, true).await;
        assert_eq!(harness.times(&record), vec![0], "the first pass opens");
        if queued {
            harness.surface.resolve_opens();
        }
        let surface = harness.stop(stop).await;
        surface.resolve_opens();
        surface.land_builds();
        let open = surface
            .live
            .lock()
            .unwrap()
            .contains(&native_label(&record));
        open
    }

    #[tokio::test(start_paused = true)]
    async fn a_disconnect_closes_a_build_that_lands_after_it() {
        for queued in [true, false] {
            assert!(
                !a_build_in_flight_at_the_stop(WatchLoopStop::CloseWindows, queued).await,
                "queued={queued}: no window of a devserver is left open after a disconnect"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_keep_windows_stop_keeps_a_build_that_lands_after_it() {
        assert!(
            a_build_in_flight_at_the_stop(WatchLoopStop::KeepWindows, true).await,
            "a stop that keeps the windows keeps the one that lands"
        );
        assert!(
            !a_build_in_flight_at_the_stop(WatchLoopStop::KeepWindows, false).await,
            "an open still resolving at the stop is never built"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_key_that_changes_during_a_build_waits_for_the_window() {
        let mut record = retry_record("key-during-build", 0);
        let harness = RetryHarness::start_with(vec![record.clone()], true, true, true).await;
        harness.surface.resolve_opens();
        tokio::time::advance(Duration::from_secs(5)).await;
        record.token = "restarted-token".into();
        harness.feed.records.lock().unwrap().windows = vec![record.clone()];
        harness.feed_wake().await;
        assert_eq!(
            harness.times(&record),
            vec![0],
            "no retarget is dispatched for a window whose webview is not there"
        );
        let reads = harness.feed.reads.load(std::sync::atomic::Ordering::SeqCst);
        harness.surface.land_builds();
        harness.after_pass(reads).await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5],
            "the pass after the build lands retargets the moved key"
        );
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_timer_try_leaves_a_page_that_recovered_alone() {
        let record = retry_record("recovered", 0);
        let harness = RetryHarness::start(vec![record.clone()], false, true).await;
        harness.navigate_first(&record).await;
        // The page comes back by itself after the refused Reload: its socket
        // reconnects before the timer's try.
        harness.refused_reload_then_timer(&record, true).await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5],
            "the timer's try navigates nothing on a page that recovered"
        );
        assert!(
            harness.applied(&record),
            "the try marks the attempt applied"
        );
        assert_eq!(
            harness.raised(&record),
            vec![true, true],
            "a Reload's own dispatch raises as the user asked"
        );
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_timer_try_leaves_a_connecting_page_that_navigated_alone() {
        let record = retry_record("connected-itself", 0);
        let harness = RetryHarness::start_with(vec![record.clone()], true, true, true).await;
        harness.surface.resolve_opens();
        let reads = harness.feed.reads.load(std::sync::atomic::Ordering::SeqCst);
        harness.surface.land_builds();
        harness.after_pass(reads).await;
        // The Reload is pressed on the connecting page, which then reaches
        // its target by itself and dials its socket before the timer's try.
        harness.refused_reload_then_timer(&record, true).await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5],
            "the timer's try navigates nothing once the connecting page reached its target"
        );
        assert!(
            harness.applied(&record),
            "the try marks the attempt applied"
        );
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_timer_try_on_a_changed_token_navigates_without_raising() {
        let mut record = retry_record("changed-token-try", 0);
        let harness = RetryHarness::start(vec![record.clone()], false, true).await;
        harness.navigate_first(&record).await;
        tokio::time::advance(Duration::from_secs(5)).await;
        record.token = "restarted-token".into();
        harness.feed.records.lock().unwrap().windows = vec![record.clone()];
        harness.feed_wake().await;
        let (_, ticket) = harness.surface.held.lock().unwrap().pop().unwrap();
        harness.finish_requested(&record, &ticket, Ok(serve::RetargetOutcome::NotReady));
        harness.drain().await;
        tokio::time::advance(RETRY_NUDGE).await;
        harness.drain().await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5, 20],
            "the timer's try navigates a page loaded with another token"
        );
        assert_eq!(
            harness.raised(&record),
            vec![true, true, false],
            "a timer's try raises nothing"
        );
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_timer_try_on_a_changed_key_navigates_a_connected_record() {
        let mut record = retry_record("changed-key-connected", 0);
        let harness = RetryHarness::start(vec![record.clone()], false, true).await;
        harness.navigate_first(&record).await;
        tokio::time::advance(Duration::from_secs(5)).await;
        record.token = "restarted-token".into();
        harness.feed.records.lock().unwrap().windows = vec![record.clone()];
        harness.feed_wake().await;
        let (_, ticket) = harness.surface.held.lock().unwrap().pop().unwrap();
        harness.finish_requested(&record, &ticket, Ok(serve::RetargetOutcome::NotReady));
        // Another client reaches the new target before this window's try.
        harness.set_connected(&record, true).await;
        tokio::time::advance(RETRY_NUDGE).await;
        harness.drain().await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5, 20],
            "a connected record cannot end a try for a key this webview never loaded"
        );
        assert_eq!(harness.raised(&record), vec![true, true, false]);
        let (_, ticket) = harness.surface.held.lock().unwrap().pop().unwrap();
        harness.finish_requested(&record, &ticket, Ok(serve::RetargetOutcome::Navigated));
        assert!(harness.applied(&record));
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_timer_try_navigates_a_connected_window_kept_by_a_new_watcher() {
        let mut record = retry_record("kept-connected", 0);
        record.connected = true;
        // The native window exists, but this watcher has no attempt for it.
        let harness = RetryHarness::start(vec![record.clone()], false, true).await;
        let (_, ticket) = harness.surface.held.lock().unwrap().pop().unwrap();
        harness.finish_requested(&record, &ticket, Ok(serve::RetargetOutcome::NotReady));
        harness.drain().await;
        tokio::time::advance(RETRY_NUDGE).await;
        harness.drain().await;
        assert_eq!(
            harness.times(&record),
            vec![0, 15],
            "a kept window's unknown loaded key cannot end its connected retry"
        );
        assert_eq!(harness.raised(&record), vec![true, false]);
        let (_, ticket) = harness.surface.held.lock().unwrap().pop().unwrap();
        harness.finish_requested(&record, &ticket, Ok(serve::RetargetOutcome::Navigated));
        assert!(harness.applied(&record));
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_timer_admission_applies_the_connected_attempt() {
        let mut record = retry_record("applied-connected", 0);
        record.connected = true;
        let label = native_label(&record);
        let launches = RemoteLaunches::default();
        let tickets = serve::RetargetTickets::default();
        let builds = WindowBuilds::new(Arc::default(), Arc::default());
        launches.begin_remote(&record, false, false, &tickets);
        let ticket = launches
            .begin_remote(&record, false, true, &tickets)
            .unwrap();
        launches.finish_retarget(
            &label,
            &tickets,
            &ticket,
            &builds,
            Ok(serve::RetargetOutcome::NotReady),
        );
        tokio::time::advance(RETRY_NUDGE).await;
        // One admission exposes a waiting deadline without spinning a watch
        // loop if the admission forgets to mark the attempt applied.
        let admitted = launches.admit(&record, false, false, true);
        assert!(
            launches.0.lock().unwrap().entries[&label].phase == LaunchPhase::Applied,
            "a connected try must mark its waiting attempt applied"
        );
        assert_eq!(admitted, None);
        assert_eq!(launches.retry_deadline(&builds), None);
    }

    #[test]
    fn a_superseded_navigation_keeps_the_last_loaded_key() {
        let mut record = retry_record("superseded-loaded", 0);
        record.connected = true;
        let label = native_label(&record);
        let loaded = RemoteLaunchKey::from_record(&record, false);
        let launches = RemoteLaunches::default();
        let tickets = serve::RetargetTickets::default();
        let builds = WindowBuilds::new(Arc::default(), Arc::default());
        launches.begin_remote(&record, false, false, &tickets);
        record.token = "intermediate-token".into();
        let older = launches
            .begin_remote(&record, false, true, &tickets)
            .unwrap();
        record.token = "newest-token".into();
        let _current = launches
            .begin_remote(&record, false, true, &tickets)
            .unwrap();
        // A native navigation can finish before its settlement loses currency.
        launches.finish_retarget(
            &label,
            &tickets,
            &older,
            &builds,
            Ok(serve::RetargetOutcome::Navigated),
        );
        assert_eq!(
            launches.0.lock().unwrap().entries[&label].loaded,
            Some(loaded),
            "a superseded settlement cannot claim this webview loaded the current key"
        );
    }

    // A Reload that found its target not ready keeps a later try when the
    // window's record reads not connected. That try navigates when ready.
    #[tokio::test(start_paused = true)]
    async fn a_timer_try_carries_out_a_refused_reload_on_a_disconnected_page() {
        for gateway in [false, true] {
            let record = retry_record(&format!("disconnected-{gateway}"), 0);
            let harness = RetryHarness::start_gateway(vec![record.clone()], gateway).await;
            harness.navigate_first(&record).await;
            harness.refused_reload_then_timer(&record, false).await;
            assert_eq!(
                harness.times(&record),
                vec![0, 5, 20],
                "gateway={gateway}: the timer's try carries out the Reload on a page whose socket is gone"
            );
            assert_eq!(
                harness.raised(&record),
                vec![true, true, false],
                "gateway={gateway}: a timer's try raises nothing"
            );
            harness.stop(WatchLoopStop::KeepWindows).await;
        }
    }

    // A connected record ends a timer's try when this webview was loaded
    // with the attempted key. The Reload's own dispatch still navigates,
    // as the user asked.
    #[tokio::test(start_paused = true)]
    async fn a_timer_try_leaves_a_connected_window_alone() {
        for gateway in [false, true] {
            let record = retry_record(&format!("connected-{gateway}"), 0);
            let harness = RetryHarness::start_gateway(vec![record.clone()], gateway).await;
            harness.navigate_first(&record).await;
            harness.set_connected(&record, true).await;
            tokio::time::advance(Duration::from_secs(5)).await;
            assert!(harness.request_reload(&record, true, Some(&harness.view)));
            harness.drain().await;
            let (_, ticket) = harness
                .surface
                .held
                .lock()
                .unwrap()
                .pop()
                .expect("a Reload of a connected window is dispatched");
            harness.finish_requested(&record, &ticket, Ok(serve::RetargetOutcome::NotReady));
            harness.drain().await;
            tokio::time::advance(RETRY_NUDGE).await;
            harness.drain().await;
            assert_eq!(
                harness.times(&record),
                vec![0, 5],
                "gateway={gateway}: the timer's try dispatches nothing to a connected window"
            );
            assert!(
                harness.applied(&record),
                "gateway={gateway}: the try marks the attempt applied"
            );
            harness.stop(WatchLoopStop::KeepWindows).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_timer_try_navigates_a_window_another_desktop_holds() {
        for gateway in [false, true] {
            let mut record = retry_record(&format!("other-holder-{gateway}"), 0);
            record.holders = Some(vec!["another-desktop".into()]);
            let harness = RetryHarness::start_gateway(vec![record.clone()], gateway).await;
            harness.navigate_first(&record).await;
            harness.refused_reload_then_timer(&record, true).await;
            assert_eq!(
                harness.times(&record),
                vec![0, 5, 20],
                "gateway={gateway}: another desktop's socket cannot end this retry"
            );
            assert_eq!(
                harness.raised(&record),
                vec![true, true, false],
                "gateway={gateway}: the timer raises nothing"
            );
            harness.stop(WatchLoopStop::KeepWindows).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_timer_try_leaves_a_window_this_desktop_holds_alone() {
        let tag = serve::desktop_holder_tag().expect("desktop entropy");
        for gateway in [false, true] {
            let mut record = retry_record(&format!("own-holder-{gateway}"), 0);
            record.holders = Some(vec!["another-desktop".into(), tag.into()]);
            let harness = RetryHarness::start_gateway(vec![record.clone()], gateway).await;
            harness.navigate_first(&record).await;
            harness.refused_reload_then_timer(&record, true).await;
            assert_eq!(
                harness.times(&record),
                vec![0, 5],
                "gateway={gateway}: this desktop's page ends the retry"
            );
            assert!(
                harness.applied(&record),
                "gateway={gateway}: the retry is applied"
            );
            harness.stop(WatchLoopStop::KeepWindows).await;
        }
    }

    // While its feed is down the watcher vouches for no socket: a try reads
    // the window as not connected, whatever the last frame said, and carries
    // out the Reload when the target answers ready.
    #[tokio::test(start_paused = true)]
    async fn a_timer_try_inside_a_feed_outage_reads_no_socket() {
        let mut record = retry_record("outage", 0);
        record.holders = Some(vec![serve::desktop_holder_tag()
            .expect("desktop entropy")
            .into()]);
        let harness = RetryHarness::start(vec![record.clone()], false, true).await;
        harness.navigate_first(&record).await;
        // The last frame before the outage says the page is connected.
        harness.set_connected(&record, true).await;
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(harness.request_reload(&record, true, Some(&harness.view)));
        harness.drain().await;
        let (_, ticket) = harness
            .surface
            .held
            .lock()
            .unwrap()
            .pop()
            .expect("a Reload of a connected window is dispatched");
        harness.finish_requested(&record, &ticket, Ok(serve::RetargetOutcome::NotReady));
        harness.drain().await;
        harness.feed.inner.end_round();
        tokio::time::advance(RETRY_NUDGE).await;
        harness.drain().await;
        assert_eq!(
            harness.times(&record),
            vec![0, 5, 20],
            "a try inside a feed outage carries out the Reload"
        );
        assert_eq!(
            harness.raised(&record),
            vec![true, true, false],
            "a timer's try raises nothing"
        );
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[test]
    fn the_watcher_reads_a_socket_only_from_a_feed_that_is_up() {
        let mut record = rec();
        record.connected = true;
        record.holders = Some(vec!["desktop-a".into()]);
        let feed = DevserverWindowFeed {
            snapshot: Arc::new(Mutex::new(vec![record.clone()].into())),
            live: Arc::default(),
            change: Arc::default(),
        };
        assert!(
            !feed.snapshot()[0].connected,
            "the seed, read before any frame, vouches for no socket"
        );
        assert_eq!(
            feed.snapshot()[0].holders,
            None,
            "a seed before any live frame cannot say whose socket is live"
        );
        feed.write_frame(vec![record.clone()], Vec::new());
        assert!(
            feed.snapshot()[0].connected,
            "a frame written reads as the frame says"
        );
        assert_eq!(
            feed.snapshot()[0].holders,
            record.holders,
            "a live frame carries its holders"
        );
        feed.end_round();
        let down = feed.snapshot();
        assert_eq!(down.len(), 1, "a round that ended keeps the set");
        assert!(
            !down[0].connected,
            "a round that ended reads every window as not connected"
        );
        assert_eq!(
            down[0].holders, None,
            "a down round cannot say whose socket is live"
        );
        assert!(
            feed.snapshot.lock().unwrap().windows[0].connected,
            "the launcher's set keeps what the last frame said"
        );
        assert_eq!(
            feed.snapshot.lock().unwrap().windows[0].holders,
            record.holders,
            "the shared set keeps the frame's holders"
        );
        feed.write_frame(vec![record], Vec::new());
        assert!(
            feed.snapshot()[0].connected,
            "the next frame reads as it says"
        );
    }

    fn tmux_record() -> WindowRecord {
        let mut record = retry_record("tmux-loss", 1);
        record.tmux = Some(
            serde_json::from_value(serde_json::json!({
                "connection": "term-fed", "control": false
            }))
            .unwrap(),
        );
        record
    }

    #[tokio::test(start_paused = true)]
    async fn a_feed_loss_closes_tmux_windows_and_preserves_ordinary_windows() {
        let tmux = tmux_record();
        let ordinary = WindowRecord {
            window_id: "ordinary".into(),
            tmux: None,
            ..tmux.clone()
        };
        let harness = RetryHarness::start(vec![tmux.clone(), ordinary.clone()], false, false).await;
        harness.feed.inner.end_round();
        harness.feed_wake().await;
        assert!(!harness
            .surface
            .live
            .lock()
            .unwrap()
            .contains(&native_label(&tmux)));
        assert!(harness
            .surface
            .live
            .lock()
            .unwrap()
            .contains(&native_label(&ordinary)));
        harness.stop(WatchLoopStop::CloseWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_control_script_exit_closes_tmux_windows_even_when_keeping_ordinary_windows() {
        let tmux = tmux_record();
        let ordinary = WindowRecord {
            window_id: "ordinary".into(),
            tmux: None,
            ..tmux.clone()
        };
        let harness = RetryHarness::start(vec![tmux.clone(), ordinary.clone()], false, false).await;
        let surface = harness.stop(WatchLoopStop::KeepWindows).await;
        assert!(!surface.live.lock().unwrap().contains(&native_label(&tmux)));
        assert!(surface
            .live
            .lock()
            .unwrap()
            .contains(&native_label(&ordinary)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_tmux_build_landing_after_feed_loss_or_script_exit_stays_closed() {
        for script_exit in [false, true] {
            let tmux = tmux_record();
            let harness = RetryHarness::start_with(vec![tmux.clone()], true, false, true).await;
            harness.surface.resolve_opens();
            let surface = if script_exit {
                harness.stop(WatchLoopStop::KeepWindows).await
            } else {
                harness.feed.inner.end_round();
                harness.feed_wake().await;
                let surface = Arc::clone(&harness.surface);
                surface.land_builds();
                assert!(!surface.live.lock().unwrap().contains(&native_label(&tmux)));
                harness.stop(WatchLoopStop::CloseWindows).await
            };
            surface.land_builds();
            assert!(!surface.live.lock().unwrap().contains(&native_label(&tmux)));
        }
    }

    // The raise a navigation receives is the one its dispatch's reason
    // computes: a try of the timer never raises its window.
    #[tokio::test]
    async fn a_retarget_hands_its_reasons_raise_to_the_navigation() {
        for (reason, raises) in [
            (Retarget::Requested, true),
            (Retarget::Changed, true),
            (Retarget::Retry, false),
        ] {
            let launches = RemoteLaunches::default();
            let tickets = serve::RetargetTickets::default();
            let builds = WindowBuilds::new(
                Arc::new(Notify::new()),
                Arc::new(WatcherViewState::default()),
            );
            let record = rec();
            let ticket = launches
                .begin_remote(&record, false, true, &tickets)
                .unwrap();
            let raised = std::cell::Cell::new(None);
            launches
                .run_retarget(
                    &native_label(&record),
                    &tickets,
                    &ticket,
                    &builds,
                    reason,
                    std::future::ready(Ok("https://test.invalid/".into())),
                    |_, raise| {
                        raised.set(Some(raise));
                        std::future::ready(Ok(serve::RetargetOutcome::Navigated))
                    },
                )
                .await;
            assert_eq!(
                raised.get(),
                Some(raises),
                "{reason:?}: the navigation's raise comes from its reason"
            );
        }
    }

    // A window still being built has no webview: its build owns it, so a
    // Reload of it dispatches nothing.
    #[tokio::test(start_paused = true)]
    async fn a_reload_of_a_window_still_being_built_dispatches_nothing() {
        let record = retry_record("reload-during-build", 0);
        let harness = RetryHarness::start_with(vec![record.clone()], true, true, true).await;
        harness.surface.resolve_opens();
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(harness.request_reload(&record, true, Some(&harness.view)));
        harness.drain().await;
        assert_eq!(
            harness.times(&record),
            vec![0],
            "a Reload dispatches nothing at a window whose webview is not there"
        );
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[tokio::test(start_paused = true)]
    async fn stopped_watchers_reject_late_settlement_and_admission() {
        for stop in [WatchLoopStop::KeepWindows, WatchLoopStop::CloseWindows] {
            let record = retry_record("stopped-waiter", 0);
            let harness = RetryHarness::start(vec![record.clone()], false, true).await;
            let surface = harness.stop(stop).await;
            let (label, ticket) = surface.held.lock().unwrap().pop().unwrap();
            surface.launches.finish_retarget(
                &label,
                &surface.tickets,
                &ticket,
                &surface.builds,
                Ok(serve::RetargetOutcome::NotReady),
            );
            tokio::time::advance(Duration::from_secs(60)).await;
            assert!(
                surface.launches.retarget(&record, false, false).is_none(),
                "a stopped watcher must reject a late completion's next attempt"
            );
            assert_eq!(surface.attempts.lock().unwrap().len(), 1);
            assert_eq!(
                surface
                    .live
                    .lock()
                    .unwrap()
                    .contains(&native_label(&record)),
                stop == WatchLoopStop::KeepWindows
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hidden_closed_and_removed_waiters_receive_no_more_attempts() {
        for action in ["bury", "server-hidden", "close", "removed"] {
            let record = retry_record(action, 0);
            let harness = RetryHarness::start(vec![record.clone()], false, false).await;
            match action {
                "bury" => harness.view.bury(&native_label(&record)),
                "server-hidden" => harness.feed.records.lock().unwrap().windows[0].hidden = true,
                "close" => {
                    harness.pending_deletes.queue("test-connection", &record);
                    harness.view.bury(&native_label(&record));
                    harness.surface.close(&native_label(&record));
                }
                "removed" => harness.feed.records.lock().unwrap().windows.clear(),
                _ => unreachable!(),
            }
            harness.feed_wake().await;
            for _ in 0..4 {
                tokio::time::advance(Duration::from_secs(15)).await;
                harness.feed_wake().await;
                assert_eq!(
                    harness.times(&record),
                    vec![0],
                    "{action}: an unwanted waiting window must receive no further attempt"
                );
            }
            harness.stop(WatchLoopStop::CloseWindows).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_retargets_keep_the_dispatch_deadline() {
        for failure in ["mint", "session", "navigation"] {
            let record = retry_record("failed-retarget", 0);
            let harness = RetryHarness::start(vec![record.clone()], false, true).await;
            tokio::time::advance(Duration::from_secs(5)).await;
            let (label, ticket) = harness.surface.held.lock().unwrap().pop().unwrap();
            if failure == "navigation" {
                harness.surface.launches.finish_retarget(
                    &label,
                    &harness.surface.tickets,
                    &ticket,
                    &harness.surface.builds,
                    Err("navigation failed".into()),
                );
            } else {
                harness.surface.launches.fail(
                    &label,
                    true,
                    &harness.surface.tickets,
                    Some(&ticket),
                    &harness.surface.builds,
                    failure.into(),
                );
            }
            harness.feed_wake().await;
            assert_eq!(
                harness.times(&record),
                vec![0],
                "{failure}: a failed retarget must retain its dispatch deadline"
            );
            tokio::time::advance(Duration::from_secs(10)).await;
            harness.feed_wake().await;
            assert_eq!(
                harness.times(&record),
                vec![0, 15],
                "{failure}: failure must leave an eligible retry"
            );
            harness.stop(WatchLoopStop::KeepWindows).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retry_deadlines_do_not_wake_shared_feed_subscribers() {
        use futures::FutureExt;
        let record = retry_record("private-retry", 0);
        let harness = RetryHarness::start(vec![record.clone()], false, false).await;
        let nudge = Arc::clone(&harness.feed.nudge);
        let subscriber = nudge.notified();
        tokio::pin!(subscriber);
        subscriber.as_mut().enable();
        tokio::time::advance(Duration::from_secs(15)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            harness.times(&record),
            vec![0, 15],
            "the owned deadline must retry without a feed push"
        );
        assert!(
            subscriber.as_mut().now_or_never().is_none(),
            "retry scheduling must not wake shared feed subscribers"
        );
        harness.stop(WatchLoopStop::KeepWindows).await;
    }

    #[test]
    fn native_gateway_websocket_uses_the_exact_proxy_origin() {
        let conn = DevserverConn {
            host: "alice--0123456789ab.p1.proxy.chan.app".into(),
            port: 443,
            token: String::new(),
            name: "alice".into(),
            gateway: Some(Box::new(crate::devserver::GatewayConn::new(
                "https://gw.chan.app".into(),
                "https://gw.chan.app/desktop/v1/devserver/entry".into(),
                "https://alice--0123456789ab.p1.proxy.chan.app".into(),
                "pat".into(),
            ))),
        };
        assert_eq!(
            gateway_ws_origin(&conn).unwrap(),
            "https://alice--0123456789ab.p1.proxy.chan.app"
        );
    }

    #[tokio::test]
    async fn raw_devserver_feed_requests_carry_the_bearer_and_feed_wording() {
        let conn = DevserverConn {
            host: "127.0.0.1".into(),
            port: 4321,
            token: "tok-raw".into(),
            name: "box".into(),
            gateway: None,
        };
        for path in [
            "/api/library/windows/watch",
            "/api/library/local-color/watch",
        ] {
            let request = raw_ws_request(&conn, path, "watch").expect("a raw feed request builds");
            let uri = request.uri();
            assert_eq!(uri.scheme_str(), Some("ws"));
            assert_eq!(uri.host(), Some("127.0.0.1"));
            assert_eq!(uri.port_u16(), Some(4321));
            assert_eq!(uri.path(), path);
            assert_eq!(uri.to_string(), format!("ws://127.0.0.1:4321{path}"));
            assert_eq!(
                request
                    .headers()
                    .get("Authorization")
                    .and_then(|value| value.to_str().ok()),
                Some("Bearer tok-raw")
            );
        }

        // Each feed's own wording survives the shared builder: the URL error
        // carries `what` and the connect error carries `target`.
        let mut unparsable = conn.clone();
        unparsable.host = "not a host".into();
        let err = raw_ws_request(
            &unparsable,
            "/api/library/local-color/watch",
            "colour watch",
        )
        .expect_err("a host with spaces is not a URL");
        assert!(err.starts_with("bad colour watch url: "), "{err}");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut dropped = conn.clone();
        dropped.port = listener.local_addr().unwrap().port();
        // Hold the port until the dial connects, then drop the accepted stream
        // to fail the WebSocket handshake without a port-reuse race.
        let dial = tokio::time::timeout(Duration::from_secs(10), async {
            let (dial, ()) = tokio::join!(
                connect_raw_ws(&dropped, "/api/library/windows/watch", "watch", "/watch"),
                async {
                    let (stream, _) = listener.accept().await.unwrap();
                    drop(stream);
                },
            );
            dial
        })
        .await
        .expect("the dropped connection fails the handshake within the bound");
        let err = match dial {
            Ok(_) => panic!("a dropped connection cannot complete the WebSocket handshake"),
            Err(err) => err,
        };
        assert!(err.message.starts_with("connect /watch: "), "{err}");
        assert!(
            !err.declined,
            "a dropped connection read as a declined upgrade"
        );
    }

    /// A mock feed endpoint that takes `answers.len()` connections in turn:
    /// `Some(status)` answers the request with that status line and no body,
    /// `None` drops the connection unanswered. Answers its port.
    async fn mock_feed(answers: Vec<Option<&'static str>>) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for answer in answers {
                let (mut stream, _) = listener.accept().await.unwrap();
                let Some(status) = answer else {
                    continue;
                };
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                while !request.windows(4).any(|tail| tail == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                let answer =
                    format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        port
    }

    /// One round of the window feed of a devserver dialed directly at
    /// `port`, as the feed's loop reads it. The mock upgrades nothing, so no
    /// frame arrives.
    async fn frameless_round(port: u16) -> FeedRound {
        let conn = DevserverConn {
            host: "127.0.0.1".into(),
            port,
            token: "tok".into(),
            name: "box".into(),
            gateway: None,
        };
        let dial = tokio::time::timeout(
            Duration::from_secs(10),
            connect_raw_ws(&conn, "/api/library/windows/watch", "watch", "/watch"),
        )
        .await
        .expect("the mock feed answers within the bound");
        match dial {
            Ok(_) => panic!("the mock feed upgraded"),
            Err(error) => feed_round(false, Some(&error)),
        }
    }

    const DECLINES: Option<&str> = Some("503 Service Unavailable");

    /// A 503 answer to the upgrade of a direct connection is a declined
    /// round; another status, a dropped connection and an error that
    /// carries no such answer (every gateway connection's) are dead ones.
    #[tokio::test]
    async fn only_a_503_upgrade_answer_on_a_direct_connection_is_a_declined_round() {
        let port = mock_feed(vec![DECLINES, Some("404 Not Found"), None]).await;
        assert_eq!(frameless_round(port).await, FeedRound::Declined);
        assert_eq!(frameless_round(port).await, FeedRound::Dead);
        assert_eq!(frameless_round(port).await, FeedRound::Dead);
        let through_a_gateway = FeedError::from(
            "connect gateway watch: HTTP error: 503 Service Unavailable".to_string(),
        );
        assert_eq!(feed_round(false, Some(&through_a_gateway)), FeedRound::Dead);
        assert_eq!(feed_round(true, Some(&through_a_gateway)), FeedRound::Live);
    }

    /// Rounds a devserver declines never mark it unreachable: it answers,
    /// so it is there, and it publishes no window set while it starts.
    #[tokio::test]
    async fn rounds_a_devserver_declines_never_mark_it_unreachable() {
        let port = mock_feed(vec![DECLINES; 3]).await;
        let flag = crate::DevserverFeed::default();
        let mut rounds = FeedRounds::default();
        for round in 1..=3 {
            let ended = frameless_round(port).await;
            assert_eq!(
                ended,
                FeedRound::Declined,
                "fixture: round {round} was not read as declined"
            );
            let flipped = rounds.settle(ended, std::time::Instant::now(), true, |unreachable| {
                flag.set_unreachable("dev-1", unreachable)
            });
            assert_eq!(flipped, None, "declined round {round} announced a flip");
            assert!(
                !flag.is_unreachable("dev-1"),
                "declined round {round} marked the devserver unreachable"
            );
        }
    }

    /// A devserver two dead rounds marked unreachable is reachable again at
    /// the first round it declines: the flag clears with the restored event
    /// the first frame's clear emits on a real flip, that frame then finds
    /// nothing to clear, and two more dead rounds are needed to mark the
    /// devserver again.
    #[tokio::test]
    async fn a_declined_round_clears_the_flag_two_dead_rounds_set() {
        let port = mock_feed(vec![None, None, DECLINES, None, None]).await;
        let flag = crate::DevserverFeed::default();
        let mut rounds = FeedRounds::default();
        let mut settle = |ended: FeedRound| {
            rounds.settle(ended, std::time::Instant::now(), true, |unreachable| {
                flag.set_unreachable("dev-1", unreachable)
            })
        };

        let first = frameless_round(port).await;
        assert_eq!(
            first,
            FeedRound::Dead,
            "fixture: a dropped dial was not a dead round"
        );
        assert_eq!(settle(first), None, "one dead round announced a flip");
        let second = frameless_round(port).await;
        assert_eq!(
            settle(second),
            Some(crate::DEVSERVER_CONTROL_ATTENTION_EVENT),
            "fixture: two dead rounds did not announce the devserver unreachable"
        );
        assert!(
            flag.is_unreachable("dev-1"),
            "fixture: two dead rounds did not mark the devserver unreachable"
        );

        let declined = frameless_round(port).await;
        assert_eq!(
            declined,
            FeedRound::Declined,
            "fixture: the 503 answer was not read as declined"
        );
        assert_eq!(
            settle(declined),
            Some(crate::DEVSERVER_CONTROL_RESTORED_EVENT),
            "a declined round did not announce the devserver restored"
        );
        assert!(
            !flag.is_unreachable("dev-1"),
            "a declined round left the devserver unreachable"
        );
        // The first frame's own clear, as `stream_window_feed` makes it.
        assert!(
            !flag.set_unreachable("dev-1", false),
            "the first frame after a declined round found a flag to clear, and would announce \
             the devserver restored a second time"
        );

        let third = frameless_round(port).await;
        assert_eq!(
            settle(third),
            None,
            "one dead round after a declined one marked the devserver unreachable"
        );
        let fourth = frameless_round(port).await;
        assert_eq!(
            settle(fourth),
            Some(crate::DEVSERVER_CONTROL_ATTENTION_EVENT),
            "two dead rounds after a declined one did not mark the devserver unreachable"
        );
    }

    /// Declined rounds keep a devserver reachable only for the span a start
    /// can take: nine minutes of them with no frame, past the eight-minute
    /// budget of a start's restore. From then on a declined round counts as
    /// a dead one, so a proxy that answers 503 in front of a dead devserver,
    /// or a start that never settles, is marked unreachable after two of
    /// them and announced once. A frame ends the run.
    #[tokio::test]
    async fn declined_rounds_past_the_span_count_as_dead_rounds() {
        let port = mock_feed(vec![DECLINES; 5]).await;
        let flag = crate::DevserverFeed::default();
        let mut rounds = FeedRounds::default();
        let start = std::time::Instant::now();
        let mut settle_at = |seconds: u64, ended: FeedRound| {
            rounds.settle(
                ended,
                start + Duration::from_secs(seconds),
                true,
                |unreachable| flag.set_unreachable("dev-1", unreachable),
            )
        };

        for seconds in [0, 2, 9 * 60 - 1] {
            let ended = frameless_round(port).await;
            assert_eq!(
                ended,
                FeedRound::Declined,
                "fixture: the round at {seconds} s was not read as declined"
            );
            assert_eq!(
                settle_at(seconds, ended),
                None,
                "a declined round {seconds} s into the span announced a flip"
            );
            assert!(
                !flag.is_unreachable("dev-1"),
                "a declined round {seconds} s into the span marked the devserver unreachable"
            );
        }

        let first_past = frameless_round(port).await;
        assert_eq!(
            settle_at(9 * 60, first_past),
            None,
            "one declined round past the span marked the devserver unreachable at once"
        );
        let second_past = frameless_round(port).await;
        assert_eq!(
            settle_at(9 * 60 + 2, second_past),
            Some(crate::DEVSERVER_CONTROL_ATTENTION_EVENT),
            "two declined rounds past the span did not mark the devserver unreachable"
        );
        assert!(
            flag.is_unreachable("dev-1"),
            "two declined rounds past the span left the devserver reachable"
        );
        assert_eq!(
            settle_at(9 * 60 + 4, FeedRound::Declined),
            None,
            "a third declined round past the span announced the devserver unreachable again"
        );

        // A frame ends the run: its own clear is the stream's, and the next
        // declined round starts a span of its own.
        assert_eq!(settle_at(9 * 60 + 6, FeedRound::Live), None);
        assert!(
            flag.set_unreachable("dev-1", false),
            "fixture: the frame's clear found no mark"
        );
        assert_eq!(
            settle_at(9 * 60 + 8, FeedRound::Declined),
            None,
            "a declined round after a frame announced a flip"
        );
        assert_eq!(
            settle_at(9 * 60 + 10, FeedRound::Declined),
            None,
            "a second declined round after a frame was counted on the run the frame ended"
        );
        assert!(
            !flag.is_unreachable("dev-1"),
            "a declined round after a frame did not start a span of its own"
        );
    }

    /// A dead round does not end a run of declined rounds: only a frame
    /// does. A devserver that crashes while it starts answers 503, drops
    /// the connection, and answers 503 again; the span is counted from the
    /// first of those answers, not from the one after the crash. So a start
    /// that keeps crashing is marked unreachable once that span is past,
    /// and announced once.
    #[tokio::test]
    async fn a_dead_round_does_not_end_a_run_of_declined_rounds() {
        let port = mock_feed(vec![DECLINES, None, DECLINES, DECLINES, DECLINES, DECLINES]).await;
        let flag = crate::DevserverFeed::default();
        let mut rounds = FeedRounds::default();
        let start = std::time::Instant::now();
        let mut settle_at = |seconds: u64, ended: FeedRound| {
            rounds.settle(
                ended,
                start + Duration::from_secs(seconds),
                true,
                |unreachable| flag.set_unreachable("dev-1", unreachable),
            )
        };

        // The run's first declined round, a dead round a minute in, and
        // declined rounds up to the last second of the span.
        for (seconds, expected) in [
            (0, FeedRound::Declined),
            (60, FeedRound::Dead),
            (62, FeedRound::Declined),
            (9 * 60 - 1, FeedRound::Declined),
        ] {
            let ended = frameless_round(port).await;
            assert_eq!(ended, expected, "fixture: the round at {seconds} s");
            assert_eq!(
                settle_at(seconds, ended),
                None,
                "the round at {seconds} s announced a flip"
            );
            assert!(
                !flag.is_unreachable("dev-1"),
                "the round at {seconds} s marked the devserver unreachable"
            );
        }

        // Past the span of the run's first declined round. A span counted
        // from the declined round after the dead one would still hold here.
        let first_past = frameless_round(port).await;
        assert_eq!(
            first_past,
            FeedRound::Declined,
            "fixture: the round at the span's end"
        );
        assert_eq!(
            settle_at(9 * 60, first_past),
            None,
            "one declined round past the span marked the devserver unreachable at once"
        );
        let second_past = frameless_round(port).await;
        assert_eq!(
            settle_at(9 * 60 + 2, second_past),
            Some(crate::DEVSERVER_CONTROL_ATTENTION_EVENT),
            "two declined rounds past the span of the run's first declined round did not mark \
             the devserver unreachable"
        );
        assert!(
            flag.is_unreachable("dev-1"),
            "two declined rounds past the span left the devserver reachable"
        );
        assert_eq!(
            settle_at(9 * 60 + 4, FeedRound::Declined),
            None,
            "a third declined round past the span announced the devserver unreachable again"
        );
    }

    #[test]
    fn remote_launch_key_ignores_feed_status_fields() {
        let a = rec();
        let mut b = a.clone();
        b.connected = true;
        b.holders = Some(vec!["desktop-a".into()]);
        b.active_transfer = true;
        b.control = true;
        b.hidden = true;

        for gateway in [false, true] {
            assert_eq!(
                RemoteLaunchKey::from_record(&a, gateway),
                RemoteLaunchKey::from_record(&b, gateway),
                "gateway={gateway}: feed status must not change the launch key"
            );
        }
    }

    #[test]
    fn remote_launch_key_tracks_url_and_window_shape_fields() {
        let base = rec();

        let mut token = base.clone();
        token.token = "tok-2".into();
        // A raw devserver's token is the stable tenant bearer: rotation means
        // the loaded page's auth died, so it must retarget.
        assert_ne!(
            RemoteLaunchKey::from_record(&base, false),
            RemoteLaunchKey::from_record(&token, false)
        );

        let mut prefix = base.clone();
        prefix.prefix = "/other".into();
        assert_ne!(
            RemoteLaunchKey::from_record(&base, false),
            RemoteLaunchKey::from_record(&prefix, false)
        );

        let mut workspace = base.clone();
        workspace.kind = chan_server::WindowKind::Workspace;
        workspace.workspace_path = Some("/repo".into());
        assert_ne!(
            RemoteLaunchKey::from_record(&base, false),
            RemoteLaunchKey::from_record(&workspace, false)
        );
    }

    #[test]
    fn remote_launch_key_ignores_token_churn_for_gateway_windows() {
        // A gateway window's entry credential is single-use and minted fresh
        // per navigation; the page's standing auth is the opaque
        // devserver-gate cookie. A re-mint therefore must NOT change the
        // launch key -- keying on it made every feed push retarget every
        // open window into a reload loop.
        let base = rec();
        let mut token = base.clone();
        token.token = "tok-2".into();
        assert_eq!(
            RemoteLaunchKey::from_record(&base, true),
            RemoteLaunchKey::from_record(&token, true)
        );
        // Real shape changes still retarget.
        let mut prefix = base.clone();
        prefix.prefix = "/other".into();
        assert_ne!(
            RemoteLaunchKey::from_record(&base, true),
            RemoteLaunchKey::from_record(&prefix, true)
        );
    }

    #[test]
    fn pending_delete_retries_on_first_feed_snapshot_and_settles_when_absent() {
        let record = rec();
        let pending = PendingDeleteState::default();
        pending.queue("devserver-1", &record);
        let initial = pending.begin("lib-test::w-1").unwrap();
        let _ = pending.finish(&initial.label, false);

        assert!(pending_delete_attempts_for_feed_snapshot(
            &pending,
            "devserver-1",
            std::slice::from_ref(&record),
            false,
        )
        .is_empty());

        let retries = pending_delete_attempts_for_feed_snapshot(
            &pending,
            "devserver-1",
            std::slice::from_ref(&record),
            true,
        );
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0].attempt, 2);
        let _ = pending.finish(&retries[0].label, true);

        assert!(pending.contains("lib-test::w-1"));
        assert!(
            pending_delete_attempts_for_feed_snapshot(&pending, "devserver-1", &[], false,)
                .is_empty()
        );
        assert!(!pending.contains("lib-test::w-1"));
    }

    #[test]
    fn pending_hides_are_sent_again_on_a_rounds_first_frame_only() {
        let mut record = rec();
        let pending = PendingHideState::default();
        let label = "lib-test::w-1";
        pending.queue("devserver-1", label, "w-1");
        let first = pending_hide_posts_for_feed_snapshot(
            &pending,
            "devserver-1",
            std::slice::from_ref(&record),
            true,
        );
        assert_eq!(
            first,
            vec![PendingHide {
                label: label.to_string(),
                window_id: "w-1".into(),
            }],
            "the first frame did not retry the hide"
        );
        assert!(
            pending_hide_posts_for_feed_snapshot(
                &pending,
                "devserver-1",
                std::slice::from_ref(&record),
                false,
            )
            .is_empty(),
            "a later frame retried the hide"
        );
        record.hidden = true;
        assert!(
            pending_hide_posts_for_feed_snapshot(
                &pending,
                "devserver-1",
                std::slice::from_ref(&record),
                true,
            )
            .is_empty(),
            "a hidden frame retried the hide"
        );
        assert!(
            !pending.contains(label),
            "a hidden frame did not settle the hide"
        );
        pending.queue("devserver-1", label, "w-1");
        record.hidden = false;
        assert!(
            pending_hide_posts_for_feed_snapshot(
                &pending,
                "devserver-2",
                std::slice::from_ref(&record),
                true,
            )
            .is_empty(),
            "another devserver retried the hide"
        );
        assert!(
            pending.contains(label),
            "another devserver settled the hide"
        );
    }

    #[test]
    fn an_answered_hide_is_not_retried_after_another_client_shows_it() {
        let record = rec();
        let pending = PendingHideState::default();
        let label = "lib-test::w-1";
        pending.queue("devserver-1", label, "w-1");
        pending.mark_answered(label);
        assert!(
            pending_hide_posts_for_feed_snapshot(
                &pending,
                "devserver-1",
                std::slice::from_ref(&record),
                true,
            )
            .is_empty(),
            "an answered hide was posted again after another client showed it"
        );
        assert!(
            pending.contains(label),
            "the visible frame settled the hide"
        );

        let unanswered = PendingHideState::default();
        unanswered.queue("devserver-1", label, "w-1");
        assert_eq!(
            pending_hide_posts_for_feed_snapshot(
                &unanswered,
                "devserver-1",
                std::slice::from_ref(&record),
                true,
            )
            .len(),
            1,
            "an unanswered hide did not retry"
        );
    }

    #[tokio::test]
    async fn keepalive_pump_errs_on_a_silent_socket() {
        // A mock feed WS that completes the handshake then stays silent: it never
        // sends a frame and never polls, so it does not even auto-pong. The pump
        // must give up after `max_missed` idle intervals rather than pend forever
        // on `next()` -- the half-open zombie a laptop sleep leaves behind. Short
        // injected interval so the deadline fires in ~120ms of real time.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let _ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await; // hold it open, silent
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
            .await
            .expect("connect to the mock feed");
        let mut frames = 0u32;
        let result = keepalive_pump(&mut ws, Duration::from_millis(40), 2, |_| frames += 1).await;
        assert!(
            result.is_err(),
            "a silent socket must error out, got {result:?}"
        );
        assert_eq!(frames, 0, "no frames should have arrived");
    }

    #[test]
    fn a_watch_frame_preserves_tmux_records_for_the_launcher() {
        use chan_server::DevserverFeedSource;
        let record: chan_server::TmuxConnectionRecord = serde_json::from_value(serde_json::json!({
            "connection": "term-fed", "library_id": "lib-fed",
            "origin": {"program": "tmux", "command": "tmux -CC", "local": true},
            "version": "3.5a", "session": {"id": "$0", "name": "work"},
            "windows": [], "window_cap": 8, "errors": ["fixture error"],
            "control_window": "w-control"
        }))
        .unwrap();
        let frame = serde_json::json!({"windows": [rec()], "tmux_connections": [record]});
        let set = decode_window_frame("dev-1", &frame.to_string(), &mut ConnectionRows::default())
            .unwrap();
        assert_eq!(set.windows, vec![rec()]);
        assert_eq!(set.tmux_connections, vec![record.clone()]);
        let launcher = crate::DevserverFeed::default();
        let feed = DevserverWindowFeed {
            snapshot: Arc::default(),
            live: Arc::default(),
            change: Arc::default(),
        };
        // A first frame can arrive before the watcher is registered.
        feed.write_frame(set.windows, set.tmux_connections);
        launcher.register_windows("dev-1".into(), Arc::clone(&feed.snapshot));
        assert_eq!(launcher.tmux_connections(), vec![record.clone()]);
        launcher.set_down("dev-1", true);
        assert!(launcher.tmux_connections().is_empty());
        launcher.set_down("dev-1", false);
        assert_eq!(launcher.tmux_connections(), vec![record.clone()]);
        feed.end_round();
        assert!(
            launcher.tmux_connections().is_empty(),
            "feed loss removes cards"
        );
        launcher.set_down("dev-1", true);
        launcher.set_down("dev-1", false);
        assert!(
            launcher.tmux_connections().is_empty(),
            "an HTTP recovery is not a fresh feed"
        );
        feed.write_frame(vec![rec()], vec![record.clone()]);
        assert_eq!(launcher.tmux_connections(), vec![record.clone()]);
        let empty = decode_window_frame(
            "dev-1",
            r#"{"windows": []}"#,
            &mut ConnectionRows::default(),
        )
        .unwrap();
        feed.write_frame(empty.windows, empty.tmux_connections);
        assert!(
            launcher.tmux_connections().is_empty(),
            "a fresh empty frame removes cards"
        );
        launcher.forget("dev-1");
        feed.write_frame(vec![rec()], vec![record.clone()]);
        assert!(
            launcher.tmux_connections().is_empty(),
            "late frames cannot undo disconnect"
        );
        assert!(launcher.windows().is_empty());
        let replacement = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
        launcher.register_windows("dev-1".into(), replacement);
        feed.write_frame(vec![rec()], vec![record]);
        assert!(
            launcher.tmux_connections().is_empty(),
            "retired tasks cannot overwrite a new connection"
        );
    }

    /// One `/watch` frame from a devserver on a later release can hold a row
    /// this desktop cannot read. The frame still delivers every row the
    /// desktop can read, so its view of that devserver keeps moving, and the
    /// other row is named in a warning.
    #[test]
    fn a_watch_frame_keeps_the_rows_it_can_read() {
        let mut unknown_kind = serde_json::to_value(WindowRecord {
            window_id: "w-2".into(),
            ..rec()
        })
        .unwrap();
        unknown_kind["kind"] = "panel".into();
        let frame = serde_json::json!({
            "windows": [serde_json::to_value(rec()).unwrap(), unknown_kind],
            "leaders": { "/terminal": "w-1" },
        })
        .to_string();
        let logs = crate::devserver::log_capture::Lines::default();
        let _logs = logs.install();

        let windows = decode_window_frame("dev-1", &frame, &mut ConnectionRows::default())
            .expect("one unreadable row must not drop the frame")
            .windows;

        let ids: Vec<&str> = windows.iter().map(|row| row.window_id.as_str()).collect();
        assert_eq!(ids, ["w-1"], "the readable row survives its neighbour");
        let warnings = logs.warnings();
        assert_eq!(
            warnings.len(),
            1,
            "one line per unreadable row: {warnings:?}"
        );
        assert!(
            warnings[0].contains("row=window_id w-2") && warnings[0].contains("panel"),
            "the line names the row and why it was unreadable: {}",
            warnings[0]
        );
        assert!(
            warnings[0].contains("devserver=dev-1") && warnings[0].contains("source=watch frame"),
            "the line names the devserver and the feed: {}",
            warnings[0]
        );
    }

    /// A frame that does not parse at all carries no row to keep, so the
    /// view stays at the last snapshot, and the skip is logged rather than
    /// silent.
    #[test]
    fn a_watch_frame_that_does_not_parse_is_logged() {
        let logs = crate::devserver::log_capture::Lines::default();
        let _logs = logs.install();

        assert!(
            decode_window_frame("dev-1", "{\"windows\":", &mut ConnectionRows::default()).is_none()
        );

        let warnings = logs.warnings();
        assert_eq!(
            warnings.len(),
            1,
            "the skipped frame is logged: {warnings:?}"
        );
        assert!(
            warnings[0].contains("unreadable devserver window frame")
                && warnings[0].contains("devserver=dev-1"),
            "the line says what was skipped and from which devserver: {}",
            warnings[0]
        );
    }

    /// A frame beside one readable row and one row of a kind this desktop
    /// does not know.
    fn frame_with_an_unknown_kind_row() -> String {
        let mut unknown_kind = serde_json::to_value(WindowRecord {
            window_id: "w-2".into(),
            ..rec()
        })
        .unwrap();
        unknown_kind["kind"] = "panel".into();
        serde_json::json!({ "windows": [serde_json::to_value(rec()).unwrap(), unknown_kind] })
            .to_string()
    }

    /// A devserver keeps serving an unreadable row in every frame, and a frame
    /// goes out on every window change. The row is logged the first time a
    /// connection sees it, not once per frame.
    #[test]
    fn an_unreadable_row_is_logged_once_per_connection() {
        let frame = frame_with_an_unknown_kind_row();
        let logs = crate::devserver::log_capture::Lines::default();
        let _logs = logs.install();

        let mut connection = ConnectionRows::default();
        decode_window_frame("dev-1", &frame, &mut connection).expect("the first frame parses");
        decode_window_frame("dev-1", &frame, &mut connection).expect("the second frame parses");

        let warnings = logs.warnings();
        assert_eq!(
            warnings.len(),
            1,
            "a second frame on the same connection logs the row again: {warnings:?}"
        );

        let mut reconnect = ConnectionRows::default();
        decode_window_frame("dev-1", &frame, &mut reconnect).expect("a reconnect's frame parses");
        let warnings = logs.warnings();
        assert_eq!(
            warnings.len(),
            2,
            "a reconnect logs the row again: {warnings:?}"
        );
        assert!(warnings[1].contains("row=window_id w-2"), "{}", warnings[1]);

        // A row with no readable id cannot be tracked, so it logs every time.
        let idless = serde_json::json!({ "windows": [7] }).to_string();
        decode_window_frame("dev-1", &idless, &mut reconnect).expect("the frame parses");
        decode_window_frame("dev-1", &idless, &mut reconnect).expect("the frame parses");
        let warnings = logs.warnings();
        assert_eq!(
            warnings.len(),
            4,
            "an id-less row logs per frame: {warnings:?}"
        );
        assert!(
            warnings[2..]
                .iter()
                .all(|line| line.contains("row=index 0")),
            "{warnings:?}"
        );
    }

    /// A row the desktop has shown can come back unreadable in a later frame.
    /// Its absence from the snapshot would close the native window and settle
    /// a pending close intent, so the row keeps the record last read for it.
    #[test]
    fn a_row_that_turns_unreadable_keeps_its_last_readable_record() {
        let shown = rec();
        let mut turned = serde_json::to_value(rec()).unwrap();
        turned["kind"] = "panel".into();
        let first = serde_json::json!({ "windows": [serde_json::to_value(&shown).unwrap()] });
        let second = serde_json::json!({ "windows": [turned] });
        let logs = crate::devserver::log_capture::Lines::default();
        let _logs = logs.install();

        let mut connection = ConnectionRows::default();
        decode_window_frame("dev-1", &first.to_string(), &mut connection)
            .expect("the first frame parses");
        let windows = decode_window_frame("dev-1", &second.to_string(), &mut connection)
            .expect("the second frame parses")
            .windows;

        assert_eq!(
            windows,
            vec![shown],
            "the row keeps the record the desktop last read for it"
        );
        let warnings = logs.warnings();
        assert_eq!(
            warnings.len(),
            1,
            "the stale row is logged once: {warnings:?}"
        );
        assert!(
            warnings[0].contains("turned unreadable")
                && warnings[0].contains("stale")
                && warnings[0].contains("row=window_id w-1")
                && warnings[0].contains("devserver=dev-1"),
            "the line says the row is stale and names it: {}",
            warnings[0]
        );

        // Later frames keep standing in for the row, without another line.
        let windows = decode_window_frame("dev-1", &second.to_string(), &mut connection)
            .expect("the third frame parses")
            .windows;
        assert_eq!(windows.len(), 1, "the stale record still stands in");
        assert_eq!(
            logs.warnings().len(),
            1,
            "the stale row logs once per connection"
        );

        // A reconnect has read nothing, so the row is hidden there.
        let windows =
            decode_window_frame("dev-1", &second.to_string(), &mut ConnectionRows::default())
                .expect("a reconnect's frame parses")
                .windows;
        assert!(
            windows.is_empty(),
            "a row never read on a connection is hidden"
        );
    }

    /// A row a frame no longer carries is forgotten: a discarded window closes
    /// as the feed says, and its record never stands in for a later
    /// unreadable row under the same id.
    #[test]
    fn a_discarded_row_is_not_kept_for_a_later_unreadable_one() {
        let mut turned = serde_json::to_value(rec()).unwrap();
        turned["kind"] = "panel".into();
        let shown = serde_json::json!({ "windows": [serde_json::to_value(rec()).unwrap()] });
        let discarded = serde_json::json!({ "windows": [] });
        let returned = serde_json::json!({ "windows": [turned] });
        let mut connection = ConnectionRows::default();

        decode_window_frame("dev-1", &shown.to_string(), &mut connection).expect("shown");
        let windows = decode_window_frame("dev-1", &discarded.to_string(), &mut connection)
            .expect("discarded")
            .windows;
        assert!(windows.is_empty(), "a discarded row leaves the snapshot");
        let windows = decode_window_frame("dev-1", &returned.to_string(), &mut connection)
            .expect("returned")
            .windows;
        assert!(
            windows.is_empty(),
            "a discarded window's record stood in for a later row: {windows:?}"
        );
    }

    #[tokio::test]
    async fn keepalive_pump_forwards_frames_then_ok_on_clean_close() {
        use futures::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        // A mock feed that pushes two frames then closes cleanly: every frame
        // reaches `on_text` and the clean close returns Ok (no false deadline).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            ws.send(Message::text("{\"windows\":[]}")).await.unwrap();
            ws.send(Message::text("{\"windows\":[]}")).await.unwrap();
            ws.send(Message::Close(None)).await.unwrap();
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
            .await
            .expect("connect to the mock feed");
        let mut frames = 0u32;
        let result = keepalive_pump(&mut ws, Duration::from_secs(5), 2, |_| frames += 1).await;
        assert!(result.is_ok(), "a clean close returns Ok, got {result:?}");
        assert_eq!(frames, 2, "both text frames forwarded to on_text");
    }

    fn recorded_connector() -> (tokio_tungstenite::Connector, chan_tls::testing::Handshakes) {
        let (config, handshakes) = chan_tls::testing::recording(chan_tls::client_config().unwrap());
        (
            tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(config)),
            handshakes,
        )
    }

    fn feed_request(url: &str) -> tokio_tungstenite::tungstenite::handshake::client::Request {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        url.into_client_request().unwrap()
    }

    #[tokio::test]
    async fn a_direct_feed_verifies_with_the_connector_it_is_given() {
        let (connector, handshakes) = recorded_connector();
        let sink = chan_tls::testing::Sink::start();
        let request = feed_request(&format!("wss://{}/api/library/windows/watch", sink.addr));
        let refused = ws_connect_with(request, None, connector).await;
        assert!(refused.is_err(), "the sink never answers");
        assert_eq!(handshakes.server_names(), ["127.0.0.1"]);
        assert_eq!(
            sink.alpn_offers(),
            [Vec::<String>::new()],
            "a feed offers no ALPN"
        );
    }

    #[tokio::test]
    async fn a_proxied_feed_verifies_with_the_connector_it_is_given() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (connector, handshakes) = recorded_connector();
        let sink = chan_tls::testing::Sink::start();
        // A CONNECT proxy that answers 200 and carries the stream to the sink,
        // whatever the authority, as the WireGuard proxy carries it to the
        // gateway.
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let sink_addr = sink.addr;
        tokio::spawn(async move {
            let (mut client, _) = proxy.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(client.read_u8().await.unwrap());
            }
            assert!(head.starts_with(b"CONNECT gw.example.test:443 "));
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let mut upstream = tokio::net::TcpStream::connect(sink_addr).await.unwrap();
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        });
        let route = crate::wireguard::WsRoute {
            proxy: proxy_addr,
            host: "gw.example.test".into(),
            port: 443,
        };
        let request = feed_request("wss://gw.example.test/api/library/windows/watch");
        let refused = ws_connect_with(request, Some(route), connector).await;
        assert!(refused.is_err(), "the sink never answers");
        assert_eq!(handshakes.server_names(), ["gw.example.test"]);
        assert_eq!(sink.alpn_offers(), [Vec::<String>::new()]);
    }

    /// The window feed's probe over a socket in memory, on a paused clock, so
    /// each cadence is read to the millisecond.
    mod probe {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use futures::{SinkExt, StreamExt};
        use tokio::time::Instant;
        use tokio_tungstenite::tungstenite::protocol::Role;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::WebSocketStream;

        use super::super::*;
        use crate::connection_health::{ProbePacer, Stamp};

        type MemWs = WebSocketStream<tokio::io::DuplexStream>;

        const SET: &str = r#"{"windows":[]}"#;
        const PONG: &str = r#"{"type":"pong"}"#;

        /// The paused runtime's clock, with a wall clock that follows it from
        /// the test's start. One serves a test's pumps and reads alike, and
        /// counts its reads: the pump reads it once for each report.
        struct PausedClock {
            mono0: std::time::Instant,
            reads: AtomicUsize,
        }

        impl PausedClock {
            fn new() -> Arc<Self> {
                Arc::new(Self {
                    mono0: Instant::now().into_std(),
                    reads: AtomicUsize::new(0),
                })
            }

            fn reads(&self) -> usize {
                self.reads.load(Ordering::SeqCst)
            }
        }

        impl Clock for PausedClock {
            fn now(&self) -> Stamp {
                self.reads.fetch_add(1, Ordering::SeqCst);
                let mono = Instant::now().into_std();
                Stamp {
                    mono,
                    wall_ms: 1_700_000_000_000 + (mono - self.mono0).as_millis() as u64,
                }
            }
        }

        async fn ws_pair() -> (MemWs, MemWs) {
            let (client, server) = tokio::io::duplex(1 << 16);
            tokio::join!(
                WebSocketStream::from_raw_socket(client, Role::Client, None),
                WebSocketStream::from_raw_socket(server, Role::Server, None),
            )
        }

        /// How a mock devserver answers its feed client's frames. Each sends
        /// its window set when the socket opens and again for any client
        /// frame but a ping, a WebSocket Ping included, as the devserver does.
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Devserver {
            /// Sends its set again for a ping too, and never pongs: a release
            /// from before the feed answered pings.
            Older,
            /// Answers each ping with a pong.
            Current,
            /// As `Current`, with a change's set ahead of its first pong.
            ChangeBeforePong,
            /// Answers its first ping at once and each later one
            /// [`LATE_PONG`] late.
            DelaysLaterPongs,
        }

        const LATE_PONG: Duration = Duration::from_secs(7);

        /// When the mock devserver read each ping and each WebSocket Ping,
        /// as offsets from the test's start.
        #[derive(Default)]
        struct Heard {
            pings: Vec<Duration>,
            ws_pings: Vec<Duration>,
        }

        async fn serve_feed(
            mut ws: MemWs,
            devserver: Devserver,
            start: Instant,
            heard: Arc<Mutex<Heard>>,
        ) {
            if ws.send(Message::text(SET)).await.is_err() {
                return;
            }
            let mut first_ping = true;
            while let Some(Ok(message)) = ws.next().await {
                let at = start.elapsed();
                let mut late = false;
                let replies: &[&str] = match &message {
                    Message::Text(text) if text.as_str() == FEED_PING_FRAME => {
                        heard.lock().unwrap().pings.push(at);
                        let before = std::mem::replace(&mut first_ping, false);
                        late = devserver == Devserver::DelaysLaterPongs && !before;
                        match devserver {
                            Devserver::Older => &[SET],
                            Devserver::ChangeBeforePong if before => &[SET, PONG],
                            Devserver::Current
                            | Devserver::ChangeBeforePong
                            | Devserver::DelaysLaterPongs => &[PONG],
                        }
                    }
                    Message::Ping(_) => {
                        heard.lock().unwrap().ws_pings.push(at);
                        &[SET]
                    }
                    Message::Close(_) => break,
                    _ => &[SET],
                };
                if late {
                    tokio::time::sleep(LATE_PONG).await;
                }
                for reply in replies {
                    if ws.send(Message::text(*reply)).await.is_err() {
                        return;
                    }
                }
            }
        }

        /// A probed pump on one socket of a connection whose reading rides
        /// `snapshot`: the texts its `on_text` read, each through the window
        /// frame decoder as the feed reads them, and how many times the face
        /// changed.
        struct Pumped {
            texts: Arc<Mutex<Vec<String>>>,
            faces: Arc<AtomicUsize>,
            task: tokio::task::JoinHandle<Result<(), String>>,
        }

        fn pump_probed(
            mut ws: MemWs,
            snapshot: &Arc<Mutex<DevserverWindowSnapshot>>,
            clock: &Arc<PausedClock>,
            pace: watch::Receiver<ProbePace>,
        ) -> Pumped {
            let texts = Arc::new(Mutex::new(Vec::new()));
            let faces = Arc::new(AtomicUsize::new(0));
            let task = tokio::spawn({
                let snapshot = Arc::clone(snapshot);
                let clock = Arc::clone(clock);
                let texts = Arc::clone(&texts);
                let faces = Arc::clone(&faces);
                async move {
                    let mut on_face = || {
                        faces.fetch_add(1, Ordering::SeqCst);
                    };
                    let mut probe = FeedProbe::new(&snapshot, &*clock, pace, &mut on_face);
                    let mut rows = ConnectionRows::default();
                    feed_pump(
                        &mut ws,
                        FEED_PING_INTERVAL,
                        FEED_MAX_MISSED,
                        Some(&mut probe),
                        |text| {
                            decode_window_frame("dev-1", text, &mut rows);
                            texts.lock().unwrap().push(text.to_string());
                        },
                    )
                    .await
                }
            });
            Pumped { texts, faces, task }
        }

        fn health(
            snapshot: &Mutex<DevserverWindowSnapshot>,
            clock: &PausedClock,
        ) -> Option<chan_server::ConnectionHealth> {
            let mut snapshot = snapshot.lock().unwrap();
            let now = clock.now();
            snapshot.health.health(now)
        }

        fn face(
            snapshot: &Mutex<DevserverWindowSnapshot>,
            clock: &PausedClock,
        ) -> Option<chan_server::ConnectionFace> {
            health(snapshot, clock).map(|health| health.face)
        }

        async fn sleep_until(start: Instant, secs: f64) {
            tokio::time::sleep_until(start + Duration::from_secs_f64(secs)).await;
        }

        fn secs(heard: &[Duration]) -> Vec<f64> {
            heard.iter().map(Duration::as_secs_f64).collect()
        }

        /// A devserver that never answers the feed's ping gets one per feed
        /// socket: none on the cadence, none for a nudge, however long the
        /// socket stays up. Its set for that ping shows no face, and on a
        /// later socket that set ends the reconnecting the loss of the first
        /// one began.
        #[tokio::test(start_paused = true)]
        async fn a_devserver_that_does_not_answer_gets_one_ping_per_socket() {
            let start = Instant::now();
            let pacer = ProbePacer::default();
            pacer.window_focus("w", true);
            let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
            let clock = PausedClock::new();
            for socket in 1..=2 {
                let (client, server) = ws_pair().await;
                let heard = Arc::new(Mutex::new(Heard::default()));
                let devserver = tokio::spawn(serve_feed(
                    server,
                    Devserver::Older,
                    start,
                    Arc::clone(&heard),
                ));
                let pumped = pump_probed(client, &snapshot, &clock, pacer.subscribe());
                tokio::time::sleep(Duration::from_secs(5)).await;
                let reads = clock.reads();
                let ws_pings = heard.lock().unwrap().ws_pings.len();
                tokio::time::sleep(Duration::from_secs(45)).await;
                assert_eq!(
                    clock.reads() - reads,
                    heard.lock().unwrap().ws_pings.len() - ws_pings,
                    "socket {socket} reported more than the sets the keepalive drew: \
                     the time, for a ping its devserver never answers"
                );
                pacer.ping_now();
                tokio::time::sleep(Duration::from_secs(50)).await;
                assert_eq!(
                    heard.lock().unwrap().pings.len(),
                    1,
                    "socket {socket} pinged a devserver that never answered more than once"
                );
                assert!(
                    heard.lock().unwrap().ws_pings.len() >= 3,
                    "fixture: the keepalive did not run on socket {socket}"
                );
                assert_eq!(
                    face(&snapshot, &clock),
                    None,
                    "socket {socket} showed a face for a devserver that never answered"
                );
                devserver.abort();
                assert!(
                    pumped.task.await.unwrap().is_err(),
                    "fixture: the socket ended"
                );
                assert_eq!(
                    face(&snapshot, &clock),
                    Some(chan_server::ConnectionFace::Reconnecting),
                    "the loss of socket {socket}"
                );
            }
        }

        /// A later socket of a connection whose devserver has answered waits
        /// for a pong of its own before its cadence runs: a devserver that
        /// comes back as a release that does not answer gets one ping on it.
        #[tokio::test(start_paused = true)]
        async fn a_later_socket_waits_for_its_own_pong_before_its_cadence() {
            let start = Instant::now();
            let pacer = ProbePacer::default();
            pacer.window_focus("w", true);
            let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
            let clock = PausedClock::new();
            for (devserver, pings) in [(Devserver::Current, 4), (Devserver::Older, 1)] {
                let (client, server) = ws_pair().await;
                let heard = Arc::new(Mutex::new(Heard::default()));
                let served = tokio::spawn(serve_feed(server, devserver, start, Arc::clone(&heard)));
                let pumped = pump_probed(client, &snapshot, &clock, pacer.subscribe());
                tokio::time::sleep(Duration::from_secs(10)).await;
                assert_eq!(
                    heard.lock().unwrap().pings.len(),
                    pings,
                    "pings in 10 s on the focused cadence"
                );
                served.abort();
                assert!(
                    pumped.task.await.unwrap().is_err(),
                    "fixture: the socket ended"
                );
            }
        }

        /// Unfocused, the feed pings every 20 s. While a later ping waits 7 s
        /// for its pong, the pump reports the time every 2 s: with nothing
        /// reading the face, it moves to slow and to stalled, each change
        /// announced, and the reply is timed whole rather than taken for a
        /// sleep.
        #[tokio::test(start_paused = true)]
        async fn the_pump_reports_a_long_wait_every_two_seconds() {
            let start = Instant::now();
            let pacer = ProbePacer::default();
            let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
            let clock = PausedClock::new();
            let (client, server) = ws_pair().await;
            let heard = Arc::new(Mutex::new(Heard::default()));
            let devserver = tokio::spawn(serve_feed(
                server,
                Devserver::DelaysLaterPongs,
                start,
                Arc::clone(&heard),
            ));
            let pumped = pump_probed(client, &snapshot, &clock, pacer.subscribe());
            sleep_until(start, 26.5).await;
            assert_eq!(
                secs(&heard.lock().unwrap().pings),
                [0.0, 20.0],
                "the unfocused cadence"
            );
            assert_eq!(
                pumped.faces.load(Ordering::SeqCst),
                4,
                "unknown, healthy, slow and stalled, with nothing reading the face"
            );
            assert_eq!(
                face(&snapshot, &clock),
                Some(chan_server::ConnectionFace::Stalled)
            );
            sleep_until(start, 28.0).await;
            let health = health(&snapshot, &clock).expect("a reading");
            assert_eq!(
                health.rtt_ms,
                Some(7_000),
                "the 7 s reply was not timed whole"
            );
            assert_eq!(health.samples.last(), Some(&Some(7_000)));
            assert_eq!(health.face, chan_server::ConnectionFace::Slow);
            assert_eq!(
                pumped.faces.load(Ordering::SeqCst),
                5,
                "the reply's slow face was not announced"
            );
            devserver.abort();
            let _ = pumped.task.await;
        }

        /// A change's set that reaches the desktop ahead of the first pong
        /// shows no face for a moment and decides nothing: the pong after it
        /// turns the reading on, and the cadence starts.
        #[tokio::test(start_paused = true)]
        async fn a_changes_set_before_the_pong_still_turns_the_reading_on() {
            let start = Instant::now();
            let pacer = ProbePacer::default();
            let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
            let clock = PausedClock::new();
            let (client, server) = ws_pair().await;
            let heard = Arc::new(Mutex::new(Heard::default()));
            tokio::spawn(serve_feed(
                server,
                Devserver::ChangeBeforePong,
                start,
                Arc::clone(&heard),
            ));
            let pumped = pump_probed(client, &snapshot, &clock, pacer.subscribe());
            sleep_until(start, 1.0).await;
            assert_eq!(
                pumped.texts.lock().unwrap().len(),
                2,
                "fixture: the opening set and the change's set"
            );
            assert_eq!(
                face(&snapshot, &clock),
                Some(chan_server::ConnectionFace::Healthy),
                "a change's set before the pong kept the reading off"
            );
            sleep_until(start, 21.0).await;
            assert_eq!(
                secs(&heard.lock().unwrap().pings),
                [0.0, 20.0],
                "the cadence did not start at the pong"
            );
            pumped.task.abort();
        }

        /// After the first pong the feed pings every 20 s while no window of
        /// the desktop has the focus, at once when the desktop gains it,
        /// every 3 s while it has it, and on the 20 s cadence again from the
        /// last ping once it loses it. The focus comes 1 s after a ping, so
        /// the 3 s cadence alone would ping 2 s later.
        #[tokio::test(start_paused = true)]
        async fn the_feed_pings_on_the_focus_cadence_and_once_at_a_focus() {
            let start = Instant::now();
            let pacer = ProbePacer::default();
            let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
            let clock = PausedClock::new();
            let (client, server) = ws_pair().await;
            let heard = Arc::new(Mutex::new(Heard::default()));
            tokio::spawn(serve_feed(
                server,
                Devserver::Current,
                start,
                Arc::clone(&heard),
            ));
            let pumped = pump_probed(client, &snapshot, &clock, pacer.subscribe());
            sleep_until(start, 41.0).await;
            pacer.window_focus("w", true);
            sleep_until(start, 51.5).await;
            pacer.window_focus("w", false);
            sleep_until(start, 75.0).await;
            assert_eq!(
                secs(&heard.lock().unwrap().pings),
                [0.0, 20.0, 40.0, 41.0, 44.0, 47.0, 50.0, 70.0]
            );
            assert_eq!(
                face(&snapshot, &clock),
                Some(chan_server::ConnectionFace::Healthy)
            );
            pumped.task.abort();
        }

        /// A pong goes to the reading alone: the frame decoder never reads
        /// it, so nothing logs it as an unreadable window frame, and it is
        /// not counted as a set, which would show no face.
        #[tokio::test(start_paused = true)]
        async fn a_pong_reaches_the_reading_and_not_the_frame_decoder() {
            let logs = crate::devserver::log_capture::Lines::default();
            let _logs = logs.install();
            let start = Instant::now();
            let pacer = ProbePacer::default();
            pacer.window_focus("w", true);
            let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
            let clock = PausedClock::new();
            let (client, server) = ws_pair().await;
            let heard = Arc::new(Mutex::new(Heard::default()));
            tokio::spawn(serve_feed(
                server,
                Devserver::Current,
                start,
                Arc::clone(&heard),
            ));
            let pumped = pump_probed(client, &snapshot, &clock, pacer.subscribe());
            sleep_until(start, 10.0).await;
            assert_eq!(
                heard.lock().unwrap().pings.len(),
                4,
                "fixture: four pings answered"
            );
            assert_eq!(
                *pumped.texts.lock().unwrap(),
                [SET],
                "a pong reached the frame decoder"
            );
            assert_eq!(logs.warnings(), Vec::<String>::new());
            let health = health(&snapshot, &clock).expect("a pong was taken for a set");
            assert_eq!(health.face, chan_server::ConnectionFace::Healthy);
            assert_eq!(health.samples.len(), 4, "{:?}", health.samples);
            assert_eq!(
                pumped.faces.load(Ordering::SeqCst),
                2,
                "the face changes are unknown, then healthy"
            );
            pumped.task.abort();
        }

        /// Pongs every 3 s are not the feed's activity: with no set for
        /// 30 s, the keepalive still sends its WebSocket Ping, and the set
        /// that Ping draws moves its idle clock.
        #[tokio::test(start_paused = true)]
        async fn a_pong_does_not_reset_the_keepalive() {
            let start = Instant::now();
            let pacer = ProbePacer::default();
            pacer.window_focus("w", true);
            let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
            let clock = PausedClock::new();
            let (client, server) = ws_pair().await;
            let heard = Arc::new(Mutex::new(Heard::default()));
            tokio::spawn(serve_feed(
                server,
                Devserver::Current,
                start,
                Arc::clone(&heard),
            ));
            let pumped = pump_probed(client, &snapshot, &clock, pacer.subscribe());
            sleep_until(start, 65.0).await;
            let heard = heard.lock().unwrap();
            assert!(
                heard.pings.len() >= 20,
                "fixture: the cadence ran, {:?}",
                secs(&heard.pings)
            );
            assert_eq!(
                secs(&heard.ws_pings),
                [30.0, 60.0],
                "the pongs held the keepalive's Ping off"
            );
            pumped.task.abort();
        }
    }
}
