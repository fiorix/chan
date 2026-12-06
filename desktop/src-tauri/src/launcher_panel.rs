//! The launcher panel: the Computers launcher shown inside a chan window.
//!
//! Every window that hosts the SPA (a watcher-opened `local::*` or `lib-*`
//! window, a `control-terminal-*` window) can toggle the launcher over its
//! whole content area, keeping its own title bar. The launcher is a second
//! webview inside the same native window, which chan-desktop builds with wry
//! directly rather than through Tauri: on macOS it is a subview of the
//! window's content view laid over the window's own webview, on Windows a
//! child of the window over it, and on Linux a GTK overlay keeps both views
//! in the window's content area, on X11 and Wayland alike. It is
//! built on the first toggle, kept hidden on toggle-off so the next show is
//! instant, and dropped with its host, which removes its native view.
//!
//! Built outside Tauri because Tauri's own multi-webview windows need its
//! `unstable` feature, which changes the webview kind of every window and
//! stops a window holding two webviews from resolving as a `WebviewWindow`.
//! Outside Tauri the launcher webview has no Tauri IPC, so launcher_ipc.js
//! gives the page the calls its desktop module makes, and this module
//! answers exactly the commands in `LauncherCommand`, forwards exactly the
//! events in `FORWARDED_EVENTS` and sends one host's launcher alone the card
//! event, `SHOW_CARD_EVENT`.
//!
//! Off macOS a window wears the launcher menubar while its launcher shows,
//! except on Windows a window whose title bar holds its page's tab bar
//! (`titlebar_tabs.rs`), which has no room for one. There the page's bar
//! draws the menubar's menus, and the launcher's key bridge carries the
//! chords the menubar's accelerators would (`MENU_CHORD_ITEMS`): the desktop
//! tells the bridge so (`sync_menu_chords`) and runs each chord's item as a
//! click on it does.
//!
//! The toggle animates each page in its own webview (launcher_transition.js)
//! with a shared start time: the host slides right as the launcher enters
//! from the left; hiding reverses both cards. While a launcher shows, its
//! host page carries `data-launcher-shown` on its root (`hostCovered`), so
//! the page's terminal leaves the keyboard with the launcher when the window
//! comes back from another application; `hostUncovered` clears it before
//! the hide refocuses the host's own webview, when a host hidden in place
//! drops its launcher, and after a show that gave the launcher no keyboard.
//!
//! A shown launcher owns the window's keyboard, and a focus change in the
//! host page takes it: a host that reloaded boots without the mark and
//! focuses its terminal, and a tab opened from `cs` focuses a fresh element.
//! The desktop therefore hands the keyboard back to a shown launcher when
//! its window regains focus and when its host page finishes a load, which
//! also re-marks the host (`reclaim_keyboard`, `host_page_loaded`).
//!
//! A wry webview is not `Send`, so every launcher lives in a main-thread map
//! and every touch of one runs on the main thread.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use tauri::{AppHandle, Listener, Manager, WebviewWindow, WindowEvent};

use crate::{serve, window_ops, AppState, ZoomAction};

/// The toggle's transition stages, evaluated into the host and the launcher.
pub(crate) const TRANSITION_JS: &str = include_str!("launcher_transition.js");

/// The launcher page's stand-in for Tauri's global API, over wry's message
/// channel.
pub(crate) const LAUNCHER_IPC_JS: &str = include_str!("launcher_ipc.js");

/// The launcher's key bridge: zoom, reload, and the Ctrl+Shift+P toggle. On macOS
/// the menubar's Cmd+P accelerator pre-empts the page, so the bridge claims
/// only the Ctrl+Shift form. Where its window wears no menubar it also claims
/// the chords of [`MENU_CHORD_ITEMS`].
pub(crate) const LAUNCHER_BRIDGE_JS: &str = include_str!("launcher_bridge.js");

/// The launcher menubar items whose chords the key bridge carries where the
/// window wears no menubar, by menu item id: New Standalone Terminal
/// (Ctrl+Shift+T), Close Window (Ctrl+Alt+W) and Quit (Ctrl+Q), the chords
/// only the menubar serves on the Computers screen. The bridge invokes the id
/// and the desktop runs the item (`crate::run_menu_item`).
pub(crate) const MENU_CHORD_ITEMS: [&str; 3] =
    ["app-new-terminal", "app-close-window", "chan-quit"];

/// The global the key bridge reads to claim [`MENU_CHORD_ITEMS`]' chords.
#[cfg(any(windows, test))]
const MENU_CHORDS_GLOBAL: &str = "window.__chanLauncherMenuChords";

/// The events the launcher subscribes to (web-launcher App.svelte), forwarded
/// from the app's event bus into every launcher.
pub(crate) const FORWARDED_EVENTS: [&str; 7] = [
    "devserver-control-attention",
    "devserver-control-restored",
    crate::DESKTOP_UPDATE_READY_EVENT,
    crate::privacy::EVENT,
    "auth-error",
    "auth-changed",
    crate::gateway::LAUNCHER_NOTICE,
];

/// The event that brings one card of the Computers screen to the front
/// (web-launcher App.svelte). Unlike [`FORWARDED_EVENTS`] it goes to one
/// host's launcher alone ([`show_card`]), since each launcher keeps its own
/// deck position and another window's must not move.
pub(crate) const SHOW_CARD_EVENT: &str = "launcher-show-devserver-card";

/// How long [`show_card`] waits for a toggle already running on its host: a
/// hang guard, not a measure. A toggle's waits on its pages are bounded, a
/// first show's page load by `FIRST_LOAD_TIMEOUT`, each stage by
/// `PRIME_TIMEOUT` and the slide by `START_DELAY_MS + SLIDE_MS`, which ends
/// even a first show within about 6 s. Its hops to the main thread (building,
/// showing and hiding the launcher, setting its focus colour) have no bound
/// of their own and wait on nothing, so a toggle still running past this has
/// hung.
const CARD_SHOW_WAIT: Duration = Duration::from_secs(10);

/// Both cards slide together for this long in launcher_transition.js.
pub(crate) const SLIDE_MS: u64 = 320;
/// Give both webview script queues time to receive the shared start time.
const START_DELAY_MS: u64 = 40;
/// How long the first show waits for the launcher page to finish loading, so
/// it never shows an unpainted webview; it shows anyway after this.
const FIRST_LOAD_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a show waits for the launcher's start frame to be applied.
const PRIME_TIMEOUT: Duration = Duration::from_millis(250);

thread_local! {
    /// Each host's launcher webview, by host label. Main thread only.
    static LAUNCHERS: RefCell<HashMap<String, wry::WebView>> = RefCell::new(HashMap::new());
    /// The panel's zoom is independent of the host pane and lives with its view.
    static ZOOM_LEVELS: RefCell<HashMap<String, f64>> = RefCell::new(HashMap::new());
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    static GTK_LAYERS: RefCell<HashMap<String, GtkLayers>> = RefCell::new(HashMap::new());
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
struct GtkLayers {
    overlay: gtk::Overlay,
    panel: gtk::Box,
    host: gtk::Widget,
    parent: gtk::Box,
    position: i32,
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
impl Drop for GtkLayers {
    fn drop(&mut self) {
        use gtk::prelude::*;
        self.overlay.remove(&self.host);
        self.parent.remove(&self.overlay);
        self.parent.pack_start(&self.host, true, true, 0);
        self.parent.reorder_child(&self.host, self.position);
        self.host.show();
    }
}

/// The hosts whose launcher is showing; readable from any thread.
static VISIBLE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
/// The hosts whose resize events already re-fit their launcher. A host hidden
/// in place keeps its window, and with it the hook, across a launcher rebuild;
/// only the host's destruction drops the entry.
static SYNC_HOOKED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
/// One transition per host at a time: a second toggle while one runs is
/// dropped, so the stages can never interleave on a page.
static IN_FLIGHT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn set(cell: &'static OnceLock<Mutex<HashSet<String>>>) -> &'static Mutex<HashSet<String>> {
    cell.get_or_init(Default::default)
}

/// The windows that host a launcher: every window that shows the SPA, which
/// is the watcher-opened local and devserver windows and the control
/// terminals.
pub(crate) fn can_host_panel(label: &str) -> bool {
    serve::is_workspace_webview_label(label) || label.starts_with("control-terminal-")
}

pub(crate) fn panel_is_visible(host: &str) -> bool {
    set(&VISIBLE).lock().unwrap().contains(host)
}

/// What the toggle does for the focused window.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ToggleTarget {
    /// The focused window hosts a launcher: show or hide it.
    TogglePanelOf(String),
    /// Nothing that can host a launcher is focused: open a standalone terminal.
    OpenTerminal,
}

pub(crate) fn toggle_target(focused: Option<&str>) -> ToggleTarget {
    match focused {
        Some(label) if can_host_panel(label) => ToggleTarget::TogglePanelOf(label.to_string()),
        _ => ToggleTarget::OpenTerminal,
    }
}

/// Wire the app's event bus to the launchers: each forwarded event reaches
/// every launcher as it would a Tauri listener. Called once at setup.
pub(crate) fn install(app: &AppHandle) {
    for event in FORWARDED_EVENTS {
        let app_for_event = app.clone();
        app.listen_any(event, move |emitted| {
            let payload = match emitted.payload().trim() {
                "" => "null".to_string(),
                payload => payload.to_string(),
            };
            let js = format!(
                "window.__chanLauncherHost&&window.__chanLauncherHost.emit({},{payload});",
                serde_json::json!(event)
            );
            let _ = app_for_event.run_on_main_thread(move || {
                LAUNCHERS.with(|launchers| {
                    if let Ok(launchers) = launchers.try_borrow() {
                        for webview in launchers.values() {
                            let _ = webview.evaluate_script(&js);
                        }
                    }
                });
            });
        });
    }
}

/// Route the menu's Computers item: for the window a title bar menu was
/// popped up for (`invoked_for`), where the launcher holds the keyboard and no
/// window reports the focus, else for the focused window, as from a menubar.
pub(crate) fn toggle_for_menu(app: &AppHandle, invoked_for: Option<&str>) {
    let focused = app
        .webview_windows()
        .into_iter()
        .find(|(_, w)| w.is_focused().unwrap_or(false))
        .map(|(label, _)| label);
    match toggle_target(crate::menu_window(invoked_for, focused.as_deref())) {
        ToggleTarget::TogglePanelOf(host) => toggle(app, &host),
        ToggleTarget::OpenTerminal => crate::spawn_terminal_window(app),
    }
}

/// The toggle chord from a host window's key bridge (Ctrl+Shift+P).
#[tauri::command]
pub(crate) async fn toggle_launcher_panel(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    match toggle_target(Some(window.label())) {
        ToggleTarget::TogglePanelOf(host) => {
            toggle(&app, &host);
            Ok(())
        }
        ToggleTarget::OpenTerminal => Err(format!("{} cannot host the launcher", window.label())),
    }
}

/// Show the launcher where the user is looking, on the focused host, else on
/// the first visible one, and return once it is shown, so an event sent next
/// reaches a page that has loaded and subscribed. `false` when no window can
/// host it. A toggle already running on that host is left to finish. Only the
/// update-ready notice calls it, so it is absent where no updater runs.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) async fn show_for_attention(app: &AppHandle) -> bool {
    let hosts: Vec<WebviewWindow> = app
        .webview_windows()
        .into_values()
        .filter(|w| can_host_panel(w.label()) && w.is_visible().unwrap_or(false))
        .collect();
    let Some(host) = hosts
        .iter()
        .find(|w| w.is_focused().unwrap_or(false))
        .or_else(|| hosts.first())
        .map(|w| w.label().to_string())
    else {
        return false;
    };
    if panel_is_visible(&host) {
        return true;
    }
    let Some(_guard) = TransitionGuard::take(&host) else {
        return true;
    };
    if let Err(e) = show_async(app, &host).await {
        tracing::warn!(host = %host, error = %e, "showing the launcher for attention failed");
    }
    true
}

/// Show `host`'s launcher, or keep it shown, and bring the card of the
/// devserver `devserver_id` to the front of its Computers screen with the
/// keyboard on it; `None` brings the screen's first card. The card goes once
/// the show has returned, as `show_for_attention`'s event does, so a
/// launcher the show had to build has loaded and subscribed, and it goes to
/// this host's launcher alone. A toggle already running on the host is waited
/// for, so the screen ends shown whichever way that toggle was going.
pub(crate) async fn show_card(
    app: &AppHandle,
    host: &str,
    devserver_id: Option<&str>,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + CARD_SHOW_WAIT;
    let _guard = loop {
        if let Some(guard) = TransitionGuard::take(host) {
            break guard;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("the Computers screen is still moving over this window".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    if !panel_is_visible(host) {
        show_async(app, host).await?;
        if !panel_is_visible(host) {
            return Err("the Computers screen did not show over this window".into());
        }
    }
    let script = show_card_js(devserver_id);
    let host = host.to_string();
    // A screen that was already shown may have lost the keyboard to its
    // host page; the card's focus is only the launcher page's own.
    window_ops::on_main(app, move || {
        reclaim_keyboard(&host);
        evaluate_in_launcher(&host, &script);
    })
    .await
}

/// The script that hands a launcher page [`SHOW_CARD_EVENT`], naming the
/// devserver whose card goes in front, or `null` for the screen's first card.
fn show_card_js(devserver_id: Option<&str>) -> String {
    format!(
        "window.__chanLauncherHost&&window.__chanLauncherHost.emit({},{});",
        serde_json::json!(SHOW_CARD_EVENT),
        serde_json::json!({ "devserverId": devserver_id }),
    )
}

pub(crate) fn toggle(app: &AppHandle, host: &str) {
    spawn_transition(app, host, !panel_is_visible(host));
}

pub(crate) fn hide(app: &AppHandle, host: &str) {
    spawn_transition(app, host, false);
}

/// Drop a host's launcher, giving the host its own webview back first. Runs
/// where the host is hidden in place, so a host shown again shows itself.
pub(crate) fn close_for_host<R: tauri::Runtime>(app: &AppHandle<R>, host: &str) {
    let was_visible = set(&VISIBLE).lock().unwrap().remove(host);
    let host = host.to_string();
    let app_for_main = app.clone();
    let _ = app.run_on_main_thread(move || {
        if was_visible {
            if let Some(window) = app_for_main.get_webview_window(&host) {
                // The page stays alive while its window is hidden in place;
                // left marked, its terminal would skip every resume refocus
                // after the window is shown again.
                let _ = window.eval(stage_js("hostUncovered", 0));
                restore_host(&window);
                crate::titlebar_tabs::launcher_visibility_changed(&window);
            }
        }
        LAUNCHERS.with(|launchers| {
            if let Ok(mut launchers) = launchers.try_borrow_mut() {
                launchers.remove(&host);
                ZOOM_LEVELS.with(|levels| levels.borrow_mut().remove(&host));
            }
        });
        // A launcher dropped with the keyboard reports no loss of it.
        app_for_main
            .state::<Arc<AppState>>()
            .devserver_feed
            .screen_focus(&host, false);
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        GTK_LAYERS.with(|layers| {
            layers.borrow_mut().remove(&host);
        });
    });
}

/// Forget a destroyed host: its launcher goes with it, and a later window that
/// reuses the label hooks its own events afresh.
pub(crate) fn forget_host<R: tauri::Runtime>(app: &AppHandle<R>, host: &str) {
    close_for_host(app, host);
    set(&SYNC_HOOKED).lock().unwrap().remove(host);
}

struct TransitionGuard(String);

impl TransitionGuard {
    fn take(host: &str) -> Option<Self> {
        set(&IN_FLIGHT)
            .lock()
            .unwrap()
            .insert(host.to_string())
            .then(|| Self(host.to_string()))
    }
}

impl Drop for TransitionGuard {
    fn drop(&mut self) {
        set(&IN_FLIGHT).lock().unwrap().remove(&self.0);
    }
}

fn spawn_transition(app: &AppHandle, host: &str, show: bool) {
    let Some(guard) = TransitionGuard::take(host) else {
        tracing::debug!(host, "launcher toggle dropped: a transition is running");
        return;
    };
    let app = app.clone();
    let host = host.to_string();
    tauri::async_runtime::spawn(async move {
        let _guard = guard;
        let result = if show {
            show_async(&app, &host).await
        } else {
            hide_async(&app, &host).await
        };
        if let Err(e) = result {
            tracing::warn!(host = %host, show, error = %e, "launcher toggle failed");
        }
    });
}

fn stage_js(stage: &str, start_at: u64) -> String {
    format!("{TRANSITION_JS}\nwindow.__chanLauncherTransition.{stage}({start_at});")
}

async fn eval_host(window: &WebviewWindow, stage: &str, start_at: u64) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Mutex::new(Some(tx));
    if let Err(e) = window.eval_with_callback(stage_js(stage, start_at), move |value| {
        if let Some(tx) = tx.lock().unwrap().take() {
            let _ = tx.send(value);
        }
    }) {
        tracing::debug!(label = window.label(), stage, error = %e, "transition stage eval failed");
        return None;
    }
    tokio::time::timeout(PRIME_TIMEOUT, rx).await.ok()?.ok()
}

fn valid_focus_color(color: &str) -> bool {
    color.len() == 7
        && color.starts_with('#')
        && color.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
}

/// The caller may recolour only the panel belonging to its own host window.
#[tauri::command]
pub(crate) async fn set_launcher_focus_color(
    app: AppHandle,
    window: WebviewWindow,
    color: String,
) -> Result<(), String> {
    if !can_host_panel(window.label()) || !valid_focus_color(&color) {
        return Err("invalid launcher focus colour".into());
    }
    apply_focus_color(&app, window.label(), &color).await
}

/// Whether `host` has its launcher built. Main thread. Compiled everywhere so
/// every platform's build checks it; only the macOS wake repaint calls it.
#[cfg_attr(
    not(target_os = "macos"),
    expect(dead_code, reason = "only the macOS wake repaint reads it")
)]
pub(crate) fn has_launcher(host: &str) -> bool {
    LAUNCHERS.with(|launchers| {
        launchers
            .try_borrow()
            .is_ok_and(|launchers| launchers.contains_key(host))
    })
}

/// Evaluate `script` in `host`'s launcher, when it has one. Main thread.
pub(crate) fn evaluate_in_launcher(host: &str, script: &str) {
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host) {
                if let Err(e) = webview.evaluate_script(script) {
                    tracing::warn!(host, error = %e, "evaluating a script in the launcher failed");
                }
            }
        }
    });
}

async fn apply_focus_color(app: &AppHandle, host: &str, color: &str) -> Result<(), String> {
    let host = host.to_string();
    let js = format!(
        "document.documentElement.style.setProperty('--launcher-focus-color', {});",
        serde_json::json!(color)
    );
    window_ops::on_main(app, move || {
        LAUNCHERS.with(|launchers| {
            if let Some(webview) = launchers.borrow().get(&host) {
                let _ = webview.evaluate_script(&js);
            }
        });
    })
    .await
}

async fn sync_focus_color(app: &AppHandle, host: &WebviewWindow) {
    if let Some(value) = eval_host(host, "hostFocusColor", 0).await {
        if let Ok(color) = serde_json::from_str::<String>(&value) {
            if valid_focus_color(&color) {
                let _ = apply_focus_color(app, host.label(), &color).await;
            }
        }
    }
}

/// Evaluate a stage in a host's launcher and wait for the page to have run it,
/// bounded by `PRIME_TIMEOUT`.
async fn eval_launcher(app: &AppHandle, host: &str, stage: &str, start_at: u64) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx = Mutex::new(Some(tx));
    let js = stage_js(stage, start_at);
    let host = host.to_string();
    let scheduled = app.run_on_main_thread(move || {
        LAUNCHERS.with(|launchers| {
            let Ok(launchers) = launchers.try_borrow() else {
                return;
            };
            if let Some(webview) = launchers.get(&host) {
                let _ = webview.evaluate_script_with_callback(&js, move |value| {
                    if let Some(tx) = tx.lock().unwrap().take() {
                        let _ = tx.send(value);
                    }
                });
            }
        });
    });
    if scheduled.is_ok() {
        return tokio::time::timeout(PRIME_TIMEOUT, rx).await.ok()?.ok();
    }
    None
}

async fn slide_together(app: &AppHandle, host: &WebviewWindow, show: bool) {
    let start_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
        + START_DELAY_MS;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(START_DELAY_MS + SLIDE_MS);
    tokio::join!(
        eval_host(host, if show { "hostOut" } else { "hostIn" }, start_at),
        eval_launcher(
            app,
            host.label(),
            if show { "launcherIn" } else { "launcherOut" },
            start_at
        ),
    );
    tokio::time::sleep_until(deadline).await;
}

async fn show_async(app: &AppHandle, host: &str) -> Result<(), String> {
    let host_window = app
        .get_webview_window(host)
        .ok_or_else(|| format!("{host} isn't open"))?;
    ensure_panel(app, &host_window).await?;
    sync_focus_color(app, &host_window).await;
    eval_launcher(app, host, "launcherSuspended", 0).await;
    let motion = eval_launcher(app, host, "motionEnabled", 0)
        .await
        .as_deref()
        == Some("true");
    if motion {
        tokio::join!(
            eval_host(&host_window, "hostPrimeOut", 0),
            eval_launcher(app, host, "launcherPrimeIn", 0),
        );
    }
    // Marked before the launcher takes the keyboard, so a host resume between
    // the two cannot hand it back.
    eval_host(&host_window, "hostCovered", 0).await;
    let app_for_main = app.clone();
    let host_for_main = host_window.clone();
    let shown = window_ops::on_main(app, move || show_now(&app_for_main, &host_for_main)).await;
    if !matches!(shown, Ok(true)) {
        // No launcher took the keyboard, so nothing covers the host.
        eval_host(&host_window, "hostUncovered", 0).await;
    }
    shown?;
    if motion {
        slide_together(app, &host_window, true).await;
        // Make the launcher opaque before restoring the covered host.
        eval_launcher(app, host, "launcherReset", 0).await;
        eval_host(&host_window, "hostReset", 0).await;
    }
    eval_launcher(app, host, "launcherShown", 0).await;
    Ok(())
}

async fn hide_async(app: &AppHandle, host: &str) -> Result<(), String> {
    if !panel_is_visible(host) {
        return Ok(());
    }
    eval_launcher(app, host, "launcherSuspended", 0).await;
    let host_window = app.get_webview_window(host);
    let motion = eval_launcher(app, host, "motionEnabled", 0)
        .await
        .as_deref()
        == Some("true");
    if motion {
        if let Some(host_window) = &host_window {
            // The host must be offscreen before Computers becomes transparent.
            eval_host(host_window, "hostPrimeIn", 0).await;
            eval_launcher(app, host, "launcherPrimeOut", 0).await;
            slide_together(app, host_window, false).await;
        }
    }
    // Unmarked before the hide gives the host's webview the keyboard, so the
    // host's own focus event refocuses its terminal as on any resume.
    if let Some(host_window) = &host_window {
        eval_host(host_window, "hostUncovered", 0).await;
    }
    let app_for_main = app.clone();
    let host_label = host.to_string();
    let host_for_main = host_window.clone();
    window_ops::on_main(app, move || {
        hide_now(&app_for_main, &host_label, host_for_main.as_ref())
    })
    .await?;
    if let Some(host_window) = &host_window {
        eval_host(host_window, "hostReset", 0).await;
    }
    eval_launcher(app, host, "launcherReset", 0).await;
    Ok(())
}

/// Show a host's launcher over its content and give it the keyboard; `false`
/// when the host has no launcher to show. Main thread.
fn show_now(app: &AppHandle, host: &WebviewWindow) -> bool {
    let label = host.label().to_string();
    let shown = LAUNCHERS.with(|launchers| {
        let Ok(launchers) = launchers.try_borrow() else {
            return false;
        };
        let Some(webview) = launchers.get(&label) else {
            return false;
        };
        #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
        fit(host, webview);
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        swap_gtk(host, webview, true);
        let _ = webview.set_visible(true);
        let _ = webview.focus();
        true
    });
    if !shown {
        return false;
    }
    set(&VISIBLE).lock().unwrap().insert(label);
    crate::titlebar_tabs::launcher_visibility_changed(host);
    #[cfg(not(target_os = "macos"))]
    sync_launcher_menu(app, host);
    app.state::<Arc<AppState>>().devserver_feed.ping_now();
    true
}

/// Off macOS the launcher carries the only menubar, so the host wears it
/// while its launcher shows, unless the host's title bar holds its page's tab
/// bar (`titlebar_tabs.rs`). That window is frameless: tao answers its
/// `WM_NCCALCSIZE` itself with a client area over the whole frame, never
/// leaving the menubar the room `DefWindowProc` would, so an attached bar
/// would not show. The launcher keeps its own key bridge for the toggle,
/// reload and zoom and there takes the menubar's chords too
/// (`sync_menu_chords`), and the page's bar stays in view above it with the
/// window controls and the menubar's menus. Main thread.
#[cfg(not(target_os = "macos"))]
fn sync_launcher_menu(app: &AppHandle, host: &WebviewWindow) {
    #[cfg(windows)]
    sync_menu_chords(host);
    let wears = panel_is_visible(host.label()) && !crate::titlebar_tabs::in_mode(host);
    if wears == host.menu().is_some() {
        return;
    }
    if wears {
        match crate::build_launcher_menu(app) {
            Ok(menu) => {
                if let Err(e) = host.set_menu(menu) {
                    tracing::warn!(error = %e, "attaching the launcher menu failed");
                }
            }
            Err(e) => tracing::warn!(error = %e, "building the launcher menu failed"),
        }
    } else {
        let _ = host.remove_menu();
    }
    crate::rebuild_window_menu(app);
}

/// Whether the launcher's key bridge carries the menubar's chords
/// ([`MENU_CHORD_ITEMS`]) for its host: only on Windows, for a host whose
/// title bar holds its page's tab bar, which wears no menubar while its
/// launcher shows. Everywhere else the menubar's own accelerators serve them,
/// so the bridge leaves them alone and the desktop refuses them.
fn bridge_serves_menu_chords(windows: bool, in_mode: bool) -> bool {
    windows && in_mode
}

/// [`bridge_serves_menu_chords`] for `host`, read when called.
fn serves_menu_chords(host: &WebviewWindow) -> bool {
    bridge_serves_menu_chords(cfg!(windows), crate::titlebar_tabs::in_mode(host))
}

/// The script that tells a launcher page whether its key bridge claims the
/// menubar's chords.
#[cfg(any(windows, test))]
fn menu_chords_js(serves: bool) -> String {
    format!("{MENU_CHORDS_GLOBAL} = {serves};")
}

/// Tell `host`'s launcher whether its key bridge claims the menubar's chords,
/// on every menubar decision and on every launcher page load, since a reload
/// clears the page's globals. Main thread.
#[cfg(windows)]
fn sync_menu_chords(host: &WebviewWindow) {
    let js = menu_chords_js(serves_menu_chords(host));
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host.label()) {
                let _ = webview.evaluate_script(&js);
            }
        }
    });
}

/// Hide a host's launcher and hand the keyboard back to the host's own
/// webview. Main thread.
fn hide_now(app: &AppHandle, host: &str, host_window: Option<&WebviewWindow>) {
    set(&VISIBLE).lock().unwrap().remove(host);
    if let Some(host_window) = host_window {
        crate::titlebar_tabs::launcher_visibility_changed(host_window);
    }
    // hide_async uncovered the host before this; a host page load that
    // finished in between re-marked it (host_page_loaded), so uncover again
    // now that the launcher no longer reads as shown.
    if let Some(host_window) = host_window {
        let _ = host_window.eval(stage_js("hostUncovered", 0));
    }
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host) {
                let _ = webview.set_visible(false);
                #[cfg(target_os = "macos")]
                if let Some(host_window) = host_window {
                    park(host_window, webview);
                }
            }
        }
    });
    // A hidden launcher holds no keyboard, whatever its webview reports.
    app.state::<Arc<AppState>>()
        .devserver_feed
        .screen_focus(host, false);
    let Some(host_window) = host_window else {
        return;
    };
    restore_host(host_window);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = host_window.remove_menu();
        crate::rebuild_window_menu(app);
    }
}

/// Hide the launcher overlay and return keyboard focus to the host.
fn restore_host<R: tauri::Runtime>(host: &WebviewWindow<R>) {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host.label()) {
                swap_gtk(host, webview, false);
            }
        }
    });
    let webview: &tauri::Webview<R> = host.as_ref();
    let _ = webview.set_focus();
}

/// The host's content area as a wry rect, in logical points: from the content
/// area's origin, or from below the band of a window whose title bar hosts
/// its page's tab bar (`titlebar_tabs.rs`). There the content runs under the
/// title bar, and the launcher keeps the bar and the window controls in view
/// as it keeps a normal title bar.
#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn content_bounds(host: &WebviewWindow) -> Option<wry::Rect> {
    let size = host.inner_size().ok()?;
    let scale = host.scale_factor().ok()?;
    #[cfg(any(target_os = "macos", windows))]
    let top = crate::titlebar_tabs::launcher_top_inset(host);
    #[cfg(not(any(target_os = "macos", windows)))]
    let top = 0.0;
    Some(content_rect(size, scale, top))
}

/// The content area below `top` points.
#[cfg(any(not(any(target_os = "linux", target_os = "freebsd")), test))]
fn content_rect(size: tauri::PhysicalSize<u32>, scale: f64, top: f64) -> wry::Rect {
    let logical = size.to_logical::<f64>(scale);
    let top = top.clamp(0.0, logical.height);
    wry::Rect {
        position: wry::dpi::LogicalPosition::new(0.0, top).into(),
        size: wry::dpi::LogicalSize::new(logical.width, logical.height - top).into(),
    }
}

/// The content area below `top` points, placed wholly left of it: the frame a
/// hidden launcher keeps, so no point of the content area is over it whatever
/// size the window takes later, and the launcher page keeps its layout size.
#[cfg(any(target_os = "macos", test))]
fn parked_rect(size: tauri::PhysicalSize<u32>, scale: f64, top: f64) -> wry::Rect {
    let shown = content_rect(size, scale, top);
    let logical = size.to_logical::<f64>(scale);
    wry::Rect {
        position: wry::dpi::LogicalPosition::new(-logical.width, top.clamp(0.0, logical.height))
            .into(),
        size: shown.size,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn fit(host: &WebviewWindow, webview: &wry::WebView) {
    if let Some(bounds) = content_bounds(host) {
        if let Err(e) = webview.set_bounds(bounds) {
            tracing::warn!(host = host.label(), error = %e, "sizing the launcher failed");
        }
    }
}

/// Move a hidden launcher off the host's content area. On macOS a hidden
/// launcher left over the host's webview takes every drag in the window, so
/// the host's page sees no dragenter or dragover and shows no drop target
/// until the window is rebuilt. `fit` brings it back on show.
#[cfg(target_os = "macos")]
fn park(host: &WebviewWindow, webview: &wry::WebView) {
    let top = crate::titlebar_tabs::launcher_top_inset(host);
    let Some(bounds) = host
        .inner_size()
        .ok()
        .zip(host.scale_factor().ok())
        .map(|(size, scale)| parked_rect(size, scale, top))
    else {
        return;
    };
    if let Err(e) = webview.set_bounds(bounds) {
        tracing::warn!(host = host.label(), error = %e, "parking the launcher failed");
    }
}

/// GTK desktops (Linux and FreeBSD) keep the host beneath the transparent
/// launcher in a GTK overlay.
/// Hide the overlay's box too, so it cannot intercept input while inactive.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn swap_gtk<R: tauri::Runtime>(
    host: &WebviewWindow<R>,
    launcher: &wry::WebView,
    show_launcher: bool,
) {
    use gtk::prelude::*;
    let _ = launcher;
    GTK_LAYERS.with(|layers| {
        if let Some(layer) = layers.borrow().get(host.label()) {
            layer.panel.set_visible(show_launcher);
            if !show_launcher {
                layer.host.grab_focus();
            }
        }
    });
}

/// Re-fit a host's launcher to the host's content area; on macOS a hidden
/// one stays parked off it. Main thread. Besides the host's resize events,
/// the title bar switch (`title_bar_switched`) and a page zoom change call
/// it for a window whose launcher sits below its page's band.
pub(crate) fn sync_for_host(host: &WebviewWindow) {
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host.label()) {
                #[cfg(target_os = "macos")]
                if !panel_is_visible(host.label()) {
                    park(host, webview);
                    return;
                }
                fit(host, webview);
            }
        }
    });
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let _ = host;
}

/// The host's title bar switched to or from hosting its page's tab bar
/// (`titlebar_tabs.rs`): the launcher re-fits, since the content area changes
/// size inside a window frame that does not, and on Windows a shown
/// launcher's menubar goes or comes back with the frame. Main thread.
#[cfg(any(target_os = "macos", windows))]
pub(crate) fn title_bar_switched(host: &WebviewWindow) {
    sync_for_host(host);
    #[cfg(windows)]
    sync_launcher_menu(host.app_handle(), host);
}

/// Give a host's shown launcher the keyboard again. A focus change in the
/// host page makes the host's own webview the window's first responder and
/// leaves the launcher deaf until the next toggle; the window regaining
/// focus and a host page load are the moments to take it back, and so is a
/// title bar menu about to open over it (`titlebar_tabs.rs`). Main thread.
pub(crate) fn reclaim_keyboard(host: &str) {
    if !panel_is_visible(host) {
        return;
    }
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host) {
                let _ = webview.focus();
            }
        }
    });
}

/// A host page finished loading under a shown launcher: a reload, or the
/// connecting page reaching its live page. The new document carries no mark
/// and its terminal focuses itself on load, so re-mark it and take the
/// keyboard back. Any thread.
pub(crate) fn host_page_loaded(webview: &tauri::Webview) {
    let host = webview.label().to_string();
    if !can_host_panel(&host) || !panel_is_visible(&host) {
        return;
    }
    let _ = webview.eval(stage_js("hostCovered", 0));
    let app = webview.app_handle().clone();
    let _ = app.run_on_main_thread(move || reclaim_keyboard(&host));
}

/// The loopback launcher URL and the origin its pages may come from.
fn launcher_target(app: &AppHandle) -> Result<(String, String), String> {
    let state = app.state::<Arc<AppState>>();
    let embedded = state
        .embedded()
        .ok_or_else(|| "embedded local server is unavailable".to_string())?;
    let origin = format!("http://{}", embedded.addr());
    let url = format!("{origin}/?t={}", embedded.launcher_token());
    Ok((url, origin))
}

/// Build the host's launcher if it has none, waiting on the first build for
/// the page to finish loading (bounded by `FIRST_LOAD_TIMEOUT`) so the show
/// never paints an empty webview.
async fn ensure_panel(app: &AppHandle, host: &WebviewWindow) -> Result<(), String> {
    let (url, origin) = launcher_target(app)?;
    let (loaded_tx, loaded_rx) = tokio::sync::oneshot::channel::<()>();
    let loaded_tx = Arc::new(Mutex::new(Some(loaded_tx)));
    let app_for_build = app.clone();
    let host_for_build = host.clone();
    let built = window_ops::on_main(app, move || {
        build_panel(&app_for_build, &host_for_build, url, origin, loaded_tx)
    })
    .await??;
    if built
        && tokio::time::timeout(FIRST_LOAD_TIMEOUT, loaded_rx)
            .await
            .is_err()
    {
        tracing::warn!(
            host = host.label(),
            "launcher page load timed out; showing it anyway"
        );
    }
    Ok(())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LauncherHost<'a> {
    window_id: &'a str,
    library_id: Option<&'a str>,
}

fn launcher_host(label: &str) -> LauncherHost<'_> {
    match label.split_once("::") {
        Some((library, window)) => LauncherHost {
            window_id: window,
            library_id: Some(library),
        },
        // Control terminals use their native label as their registry id. Their
        // library changes from the pending devserver id when connection succeeds.
        None => LauncherHost {
            window_id: label,
            library_id: None,
        },
    }
}

/// Build a host's launcher hidden, on the main thread. `false` when the host
/// already has one.
fn build_panel(
    app: &AppHandle,
    host: &WebviewWindow,
    url: String,
    origin: String,
    loaded_tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
) -> Result<bool, String> {
    let label = host.label().to_string();
    let exists = LAUNCHERS.with(|launchers| {
        launchers
            .try_borrow()
            .map(|launchers| launchers.contains_key(&label))
            .unwrap_or(true)
    });
    if exists {
        return Ok(false);
    }
    let page_origin = format!("{origin}/");
    let app_for_ipc = app.clone();
    let host_for_ipc = label.clone();
    let origin_for_ipc = page_origin.clone();
    let app_for_nav = app.clone();
    let origin_for_nav = page_origin.clone();
    let app_for_new = app.clone();
    let app_for_load = app.clone();
    let host_for_load = label.clone();
    // The launcher takes the WireGuard proxy every window takes: on Windows
    // the first webview's proxy is the process's, so every webview must
    // agree, and on Linux the proxy carries the loopback launcher page too.
    let builder = crate::wireguard::with_launcher_proxy(wry::WebViewBuilder::new())
        .with_url(url)
        .with_visible(false)
        .with_transparent(true)
        .with_focused(false)
        .with_devtools(true)
        .with_initialization_script(LAUNCHER_IPC_JS)
        .with_initialization_script(crate::privacy::BRIDGE)
        .with_initialization_script(LAUNCHER_BRIDGE_JS)
        .with_initialization_script(format!(
            "window.__chanLauncherSettled = false; window.__chanLauncherGpuAvailable = {}; window.__CHAN_LAUNCHER_WINDOW__ = {};",
            crate::linux_gui_stack::gpu_available(),
            serde_json::to_string(&launcher_host(&label)).map_err(|e| e.to_string())?
        ))
        .with_ipc_handler(move |request: wry::http::Request<String>| {
            // Only the launcher page itself may speak for the launcher.
            if !request.uri().to_string().starts_with(&origin_for_ipc) {
                tracing::warn!(uri = %request.uri(), "launcher IPC from a foreign page refused");
                return;
            }
            handle_ipc(&app_for_ipc, &host_for_ipc, request.body());
        })
        .with_navigation_handler(move |target: String| {
            if target.starts_with(&origin_for_nav) {
                return true;
            }
            open_externally(&app_for_nav, &target);
            false
        })
        .with_new_window_req_handler(move |target: String, _features| {
            open_externally(&app_for_new, &target);
            wry::NewWindowResponse::Deny
        })
        .with_on_page_load_handler(move |event, _url| {
            if matches!(event, wry::PageLoadEvent::Finished) {
                if let Some(tx) = loaded_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                // A reload of an already settled panel must resume its wave.
                // During a toggle, show_async owns that handoff instead.
                if panel_is_visible(&host_for_load)
                    && !set(&IN_FLIGHT).lock().unwrap().contains(&host_for_load)
                {
                    let app = app_for_load.clone();
                    let host = host_for_load.clone();
                    tauri::async_runtime::spawn(async move {
                        if let Some(window) = app.get_webview_window(&host) {
                            sync_focus_color(&app, &window).await;
                        }
                        eval_launcher(&app, &host, "launcherShown", 0).await;
                    });
                }
                // A load clears the page's globals, the chord flag with them.
                #[cfg(windows)]
                {
                    let app = app_for_load.clone();
                    let host = host_for_load.clone();
                    let _ = app_for_load.run_on_main_thread(move || {
                        if let Some(window) = app.get_webview_window(&host) {
                            sync_menu_chords(&window);
                        }
                    });
                }
                // The migration summary waits for the first launcher page:
                // its notice has no replay. It is one-shot by construction.
                let state = Arc::clone(&app_for_load.state::<Arc<AppState>>());
                crate::narrate_parked_migration(&app_for_load, &state);
            }
        });
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    let webview = {
        let bounds =
            content_bounds(host).ok_or_else(|| format!("reading {label}'s content size failed"))?;
        let webview = builder
            .with_bounds(bounds)
            .build_as_child(host)
            .map_err(|e| format!("building the launcher for {label}: {e}"))?;
        // Built hidden, so parked until its first show fits it.
        #[cfg(target_os = "macos")]
        park(host, &webview);
        #[cfg(windows)]
        report_focus(app, &label, &webview);
        webview
    };
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let webview = {
        use gtk::prelude::*;
        use wry::WebViewBuilderExtUnix;
        let vbox = host
            .default_vbox()
            .map_err(|e| format!("reading {label}'s GTK box: {e}"))?;
        let (position, host_widget) = vbox
            .children()
            .into_iter()
            .enumerate()
            .find(|(_, child)| child.type_().name() == "WebKitWebView")
            .ok_or_else(|| format!("finding {label}'s GTK webview failed"))?;
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
        panel.set_hexpand(true);
        panel.set_vexpand(true);
        let webview = builder
            .build_gtk(&panel)
            .map_err(|e| format!("building the launcher for {label}: {e}"))?;
        let overlay = gtk::Overlay::new();
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        vbox.remove(&host_widget);
        overlay.add(&host_widget);
        overlay.add_overlay(&panel);
        vbox.pack_start(&overlay, true, true, 0);
        vbox.reorder_child(&overlay, position as i32);
        overlay.show();
        // Keep tao's window.show() (gtk_widget_show_all) from re-showing a
        // hidden launcher panel over the host page and its dialogs.
        panel.set_no_show_all(true);
        panel.hide();
        GTK_LAYERS.with(|layers| {
            layers.borrow_mut().insert(
                label.clone(),
                GtkLayers {
                    overlay,
                    panel,
                    host: host_widget,
                    parent: vbox,
                    position: position as i32,
                },
            );
        });
        webview
    };
    LAUNCHERS.with(|launchers| {
        launchers.borrow_mut().insert(label.clone(), webview);
    });
    if set(&SYNC_HOOKED).lock().unwrap().insert(label) {
        let host_for_events = host.clone();
        host.on_window_event(move |event| match event {
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                sync_for_host(&host_for_events)
            }
            // The window came back from another application or desktop:
            // whatever its page did meanwhile, a shown launcher keeps the
            // keyboard.
            WindowEvent::Focused(true) => reclaim_keyboard(host_for_events.label()),
            _ => {}
        });
    }
    Ok(true)
}

/// Report the focus of `host`'s launcher to the devserver feeds' pacer, which
/// paces them faster while a window of the desktop has the focus. On Windows
/// tauri-runtime-wry reads a window's focus from its own webview's WebView2
/// controller alone, so the launcher taking the keyboard reads as the window
/// losing the focus, and no gain follows while the launcher holds it: the
/// launcher's controller reports for itself. A hidden or dropped launcher
/// holds no focus (`hide_now`, `close_for_host`). Main thread.
#[cfg(windows)]
fn report_focus(app: &AppHandle, host: &str, webview: &wry::WebView) {
    use webview2_com::FocusChangedEventHandler;
    use wry::WebViewExtWindows;

    let controller = webview.controller();
    for gained in [true, false] {
        let app = app.clone();
        let host_for_event = host.to_string();
        let handler = FocusChangedEventHandler::create(Box::new(move |_, _| {
            app.state::<Arc<AppState>>()
                .devserver_feed
                .screen_focus(&host_for_event, gained);
            Ok(())
        }));
        // The controller holds the handler until it closes with the
        // launcher, so the token that would remove it early is not kept.
        let mut token: i64 = 0;
        // SAFETY: a COM call on the launcher's live controller, on the main
        // thread that created it, with a handler it keeps a reference to.
        let attached = unsafe {
            if gained {
                controller.add_GotFocus(&handler, &mut token)
            } else {
                controller.add_LostFocus(&handler, &mut token)
            }
        };
        if let Err(e) = attached {
            tracing::warn!(host, gained, error = %e, "watching the launcher's focus failed");
        }
    }
}

fn open_externally(app: &AppHandle, target: &str) {
    if target.starts_with("https://") || target.starts_with("http://") {
        if let Err(e) = crate::external_open::open(app, target) {
            tracing::warn!(url = %target, error = %e, "opening a launcher link failed");
        }
    }
}

/// A command the launcher page's desktop module or key bridge may invoke.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LauncherCommand {
    PrivacySettings,
    RequestAppQuit,
    RestartAfterUpdate,
    TogglePanel,
    Reload,
    Zoom(ZoomAction),
    /// A launcher menubar item, by id, from its chord in the key bridge.
    MenuItem(&'static str),
}

impl LauncherCommand {
    pub(crate) fn parse(cmd: &str) -> Option<Self> {
        match cmd {
            "privacy_settings" => Some(Self::PrivacySettings),
            "request_app_quit" => Some(Self::RequestAppQuit),
            "restart_desktop_after_update" => Some(Self::RestartAfterUpdate),
            "toggle_launcher_panel" => Some(Self::TogglePanel),
            "reload_window" => Some(Self::Reload),
            "zoom_in" => Some(Self::Zoom(ZoomAction::In)),
            "zoom_out" => Some(Self::Zoom(ZoomAction::Out)),
            "zoom_reset" => Some(Self::Zoom(ZoomAction::Reset)),
            _ => MENU_CHORD_ITEMS
                .into_iter()
                .find(|item| *item == cmd)
                .map(Self::MenuItem),
        }
    }
}

#[derive(Deserialize)]
struct IpcMessage {
    id: u64,
    cmd: String,
}

fn zoom_panel(host: &str, action: ZoomAction) -> Result<(), String> {
    LAUNCHERS.with(|launchers| {
        let launchers = launchers
            .try_borrow()
            .map_err(|e| format!("accessing launcher for zoom: {e}"))?;
        let webview = launchers.get(host).ok_or("launcher is not open")?;
        ZOOM_LEVELS.with(|levels| {
            let mut levels = levels.borrow_mut();
            let next = action.next(levels.get(host).copied().unwrap_or(1.0));
            webview
                .zoom(next)
                .map_err(|e| format!("setting launcher zoom: {e}"))?;
            levels.insert(host.to_string(), next);
            Ok(())
        })
    })
}

/// Answer one launcher invoke. Main thread (wry calls the IPC handler there).
fn handle_ipc(app: &AppHandle, host: &str, body: &str) {
    let Ok(message) = serde_json::from_str::<IpcMessage>(body) else {
        tracing::warn!(host, "unreadable launcher IPC message");
        return;
    };
    let result = match LauncherCommand::parse(&message.cmd) {
        Some(LauncherCommand::PrivacySettings) => {
            let state = app.state::<std::sync::Arc<crate::AppState>>();
            let result = crate::privacy::read(&state.store);
            let (ok, value) = match result {
                Ok(settings) => (true, serde_json::json!(settings)),
                Err(error) => (false, serde_json::json!(error)),
            };
            let js = format!(
                "window.__chanLauncherHost&&window.__chanLauncherHost.settle({},{ok},{value});",
                message.id
            );
            LAUNCHERS.with(|launchers| {
                if let Ok(launchers) = launchers.try_borrow() {
                    if let Some(webview) = launchers.get(host) {
                        let _ = webview.evaluate_script(&js);
                    }
                }
            });
            return;
        }
        Some(LauncherCommand::RequestAppQuit) => {
            crate::request_quit(app);
            Ok(())
        }
        Some(LauncherCommand::RestartAfterUpdate) => {
            crate::restart_desktop_after_update(app.clone())
        }
        Some(LauncherCommand::TogglePanel) => {
            hide(app, host);
            Ok(())
        }
        Some(LauncherCommand::Reload) => LAUNCHERS.with(|launchers| {
            launchers
                .try_borrow()
                .ok()
                .and_then(|launchers| launchers.get(host).map(|webview| webview.reload()))
                .unwrap_or(Ok(()))
                .map_err(|e| e.to_string())
        }),
        Some(LauncherCommand::Zoom(action)) => zoom_panel(host, action),
        // A chord the menubar's accelerator serves wherever the window wears
        // one; only a window without runs the item for the bridge, so a chord
        // never runs twice.
        Some(LauncherCommand::MenuItem(id)) => {
            if app
                .get_webview_window(host)
                .is_some_and(|window| serves_menu_chords(&window))
            {
                crate::run_menu_item(app, id, Some(host));
                Ok(())
            } else {
                Err(format!("the menubar carries {id} for {host}"))
            }
        }
        None => Err(format!("{} is not available in the launcher", message.cmd)),
    };
    let (ok, value) = match result {
        Ok(()) => (true, serde_json::Value::Null),
        Err(e) => (false, serde_json::Value::String(e)),
    };
    let js = format!(
        "window.__chanLauncherHost&&window.__chanLauncherHost.settle({},{ok},{value});",
        message.id
    );
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host) {
                let _ = webview.evaluate_script(&js);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn launcher_focus_color_accepts_only_canonical_hex() {
        for color in ["#388bfd", "#22C55E", "#ff5fb7"] {
            assert!(super::valid_focus_color(color));
        }
        for color in ["", "red", "#abc", "#1234567", "#12zz56", "';alert(1)"] {
            assert!(!super::valid_focus_color(color));
        }
    }

    use super::*;

    #[test]
    fn launcher_host_identifies_registry_windows_across_libraries() {
        for (label, library, window) in [
            ("local::w-1", Some("local"), "w-1"),
            ("lib-ab12::w-1", Some("lib-ab12"), "w-1"),
            ("control-terminal-ds-1", None, "control-terminal-ds-1"),
        ] {
            assert_eq!(
                serde_json::to_value(launcher_host(label)).unwrap(),
                serde_json::json!({ "windowId": window, "libraryId": library })
            );
        }
    }

    #[test]
    fn every_spa_window_hosts_a_launcher() {
        for host in ["local::w-1", "lib-ab12::w-7", "control-terminal-ds-1"] {
            assert!(can_host_panel(host));
            assert_eq!(
                toggle_target(Some(host)),
                ToggleTarget::TogglePanelOf(host.into())
            );
        }
        assert!(!can_host_panel("about"));
        assert_eq!(toggle_target(Some("about")), ToggleTarget::OpenTerminal);
        assert_eq!(toggle_target(None), ToggleTarget::OpenTerminal);
    }

    #[test]
    fn content_rect_is_in_points_on_every_scale() {
        let rect = content_rect(tauri::PhysicalSize::new(2400, 1600), 2.0, 0.0);
        assert_eq!(rect.size, wry::dpi::LogicalSize::new(1200.0, 800.0).into());
        assert_eq!(
            rect.position,
            wry::dpi::LogicalPosition::new(0.0, 0.0).into()
        );
        let rect = content_rect(tauri::PhysicalSize::new(1280, 720), 1.0, 0.0);
        assert_eq!(rect.size, wry::dpi::LogicalSize::new(1280.0, 720.0).into());
    }

    /// A window whose title bar hosts its page's tab bar keeps that band in
    /// view: the launcher starts below it and fills the rest.
    #[test]
    fn the_launcher_sits_below_a_title_bar_band() {
        let rect = content_rect(tauri::PhysicalSize::new(2400, 1600), 2.0, 38.0);
        assert_eq!(
            rect.position,
            wry::dpi::LogicalPosition::new(0.0, 38.0).into()
        );
        assert_eq!(rect.size, wry::dpi::LogicalSize::new(1200.0, 762.0).into());
        // A band taller than the window leaves an empty launcher, never a
        // negative one.
        let rect = content_rect(tauri::PhysicalSize::new(400, 300), 1.0, 500.0);
        assert_eq!(rect.size, wry::dpi::LogicalSize::new(400.0, 0.0).into());
    }

    #[test]
    fn a_parked_launcher_keeps_its_size_and_never_overlaps_the_content() {
        for (size, scale, top) in [
            (tauri::PhysicalSize::new(2400, 1600), 2.0, 0.0),
            (tauri::PhysicalSize::new(1280, 720), 1.0, 0.0),
            (tauri::PhysicalSize::new(2400, 1600), 2.0, 38.0),
        ] {
            let content = content_rect(size, scale, top);
            let parked = parked_rect(size, scale, top);
            assert_eq!(parked.size, content.size);
            let logical = size.to_logical::<f64>(scale);
            assert_eq!(
                parked.position,
                wry::dpi::LogicalPosition::new(-logical.width, top).into()
            );
            // Its right edge is the content's left edge, so a window of any
            // later width still has no point over it.
            let wry::dpi::Position::Logical(at) = parked.position else {
                panic!("parked position is logical");
            };
            assert_eq!(at.x + logical.width, 0.0);
        }
    }

    #[test]
    fn stage_budgets_match_the_transition_script() {
        // The Rust side sleeps these between stages; the script's literals
        // are the animation lengths they cover.
        assert!(TRANSITION_JS.contains(&format!("const SLIDE_MS = {SLIDE_MS};")));
        for stage in [
            "hostCovered",
            "hostUncovered",
            "hostOut",
            "hostPrimeOut",
            "hostReset",
            "hostPrimeIn",
            "hostIn",
            "launcherPrimeIn",
            "launcherPrimeOut",
            "launcherIn",
            "launcherOut",
            "launcherReset",
        ] {
            assert!(
                TRANSITION_JS.contains(&format!("    {stage}(")),
                "launcher_transition.js must define {stage}"
            );
        }
    }

    #[test]
    fn transition_selectors_are_the_pages_own() {
        // Both cards use their mount node; pages without one use body.
        const WORKSPACE_HTML: &str = include_str!("../../../web/packages/workspace-app/index.html");
        const LAUNCHER_HTML: &str = include_str!("../../../web/packages/launcher/index.html");
        assert!(TRANSITION_JS.contains("getElementById('app')"));
        assert!(WORKSPACE_HTML.contains("<div id=\"app\"></div>"));
        assert!(LAUNCHER_HTML.contains("<div id=\"app\"></div>"));
    }

    #[test]
    fn the_covered_marker_is_the_one_the_terminal_reads() {
        // The host page's terminal skips its resume refocus on this root
        // attribute, and the window tab bar hides its contents on it, both
        // through the page's keyboard owner module; both sides spell it from
        // one constant each.
        const KEYBOARD_OWNER: &str =
            include_str!("../../../web/packages/workspace-app/src/state/keyboardOwner.svelte.ts");
        const TERMINAL_TAB: &str =
            include_str!("../../../web/packages/workspace-app/src/components/TerminalTab.svelte");
        const WINDOW_TAB_BAR: &str =
            include_str!("../../../web/packages/workspace-app/src/components/WindowTabBar.svelte");
        assert!(TRANSITION_JS.contains("const COVERED = 'data-launcher-shown';"));
        assert!(TRANSITION_JS
            .contains("hostCovered() { document.documentElement.setAttribute(COVERED, ''); }"));
        assert!(TRANSITION_JS
            .contains("hostUncovered() { document.documentElement.removeAttribute(COVERED); }"));
        assert!(
            KEYBOARD_OWNER.contains("export const LAUNCHER_SHOWN_ATTR = \"data-launcher-shown\";")
        );
        assert!(
            KEYBOARD_OWNER.contains("document.documentElement.hasAttribute(LAUNCHER_SHOWN_ATTR)")
        );
        assert!(TERMINAL_TAB.contains("from \"../state/keyboardOwner.svelte\";"));
        assert!(TERMINAL_TAB.contains("if (launcherShownOverWindow()) return;"));
        assert!(KEYBOARD_OWNER.contains("attributeFilter: [LAUNCHER_SHOWN_ATTR]"));
        assert!(WINDOW_TAB_BAR.contains("$derived(launcherCovers())"));
    }

    #[test]
    fn every_end_of_a_shown_launcher_uncovers_its_host() {
        // A host left marked skips its terminal's resume refocus with no
        // launcher over it, until the next toggle. The marker goes with the
        // hide, with a launcher dropped while its host is hidden in place,
        // and with a show that gave the launcher no keyboard.
        const SOURCE: &str = include_str!("launcher_panel.rs");
        let body = |head: &str| {
            let (_, rest) = SOURCE.split_once(head).expect("the function exists");
            rest.split_once("\n}\n")
                .expect("it ends at a column-0 brace")
                .0
        };
        let hide = body("\nasync fn hide_async(");
        assert!(hide.contains("eval_host(host_window, \"hostUncovered\", 0)"));
        let close = body("\npub(crate) fn close_for_host<");
        assert!(close.contains("stage_js(\"hostUncovered\", 0)"));
        let show = body("\nasync fn show_async(");
        let covered = show
            .find("\"hostCovered\"")
            .expect("the show marks the host");
        let uncovered = show
            .find("\"hostUncovered\"")
            .expect("a show that did not happen unmarks it");
        assert!(covered < uncovered);
        assert!(show.contains("if !matches!(shown, Ok(true))"));
    }

    #[test]
    fn a_shown_launcher_asks_every_devserver_feed_for_a_ping() {
        // The Computers screen shows each card's connection face fresh: a
        // launcher that took the keyboard asks the feeds for one ping, and a
        // show that did not happen asks for none.
        const SOURCE: &str = include_str!("launcher_panel.rs");
        let (_, rest) = SOURCE
            .split_once("\nfn show_now(")
            .expect("the function exists");
        let show = rest
            .split_once("\n}\n")
            .expect("it ends at a column-0 brace")
            .0;
        let ping = show
            .find("devserver_feed.ping_now()")
            .expect("the show asks the feeds for a ping");
        let unshown = show.find("return false;").expect("a show can fail");
        assert!(
            unshown < ping,
            "a show that did not happen asked for a ping"
        );
    }

    #[test]
    fn a_launcher_reports_its_own_focus_on_windows_and_none_once_hidden() {
        // On Windows a window's focus is read from its own webview's WebView2
        // controller, so a launcher holding the keyboard reads as a window
        // without the focus unless the launcher's controller reports for
        // itself. A hidden or dropped launcher holds no focus, whatever its
        // controller reported last.
        const SOURCE: &str = include_str!("launcher_panel.rs");
        let body = |head: &str| {
            let (_, rest) = SOURCE.split_once(head).expect("the function exists");
            rest.split_once("\n}\n")
                .expect("it ends at a column-0 brace")
                .0
        };
        let build = body("\nfn build_panel(");
        assert!(build.contains("#[cfg(windows)]\n        report_focus(app, &label, &webview);"));
        let report = body("\nfn report_focus(");
        let at = |needle: &str| {
            report
                .find(needle)
                .expect("the launcher watches both edges")
        };
        let gain = at("if gained {");
        let got = at("controller.add_GotFocus(&handler, &mut token)");
        let loss = at("} else {");
        let lost = at("controller.add_LostFocus(&handler, &mut token)");
        assert!(
            gain < got && got < loss && loss < lost,
            "a gain is watched by add_GotFocus and a loss by add_LostFocus"
        );
        assert!(report.contains(".screen_focus(&host_for_event, gained)"));
        let hide = body("\nfn hide_now(");
        let hidden = hide
            .find("webview.set_visible(false)")
            .expect("the hide hides the launcher");
        let cleared = hide
            .find(".screen_focus(host, false)")
            .expect("a hidden launcher holds no focus");
        assert!(hidden < cleared);
        let close = body("\npub(crate) fn close_for_host<");
        let dropped = close
            .find("launchers.remove(&host)")
            .expect("the close drops the launcher");
        let cleared = close
            .find(".screen_focus(&host, false)")
            .expect("a dropped launcher holds no focus");
        assert!(dropped < cleared);
    }

    #[test]
    fn a_shown_launcher_takes_the_keyboard_back_when_its_window_or_host_page_comes_back() {
        // A focus change in the host page makes its webview the window's
        // first responder. The launcher takes the keyboard back when the
        // window regains focus, and when a host page load finishes, since
        // the new document boots without the mark: re-marked, then focused.
        const SOURCE: &str = include_str!("launcher_panel.rs");
        const MAIN: &str = include_str!("main.rs");
        let body = |head: &str| {
            let (_, rest) = SOURCE.split_once(head).expect("the function exists");
            rest.split_once("\n}\n")
                .expect("it ends at a column-0 brace")
                .0
        };
        let hook = body("\nfn build_panel(");
        assert!(hook
            .contains("WindowEvent::Focused(true) => reclaim_keyboard(host_for_events.label())"));
        let reclaim = body("\npub(crate) fn reclaim_keyboard(");
        assert!(reclaim.contains("if !panel_is_visible(host)"));
        assert!(reclaim.contains("webview.focus()"));
        let loaded = body("\npub(crate) fn host_page_loaded(");
        let marked = loaded
            .find("stage_js(\"hostCovered\", 0)")
            .expect("the load re-marks the host");
        let reclaimed = loaded
            .find("reclaim_keyboard(&host)")
            .expect("and takes the keyboard back");
        assert!(marked < reclaimed);
        // A hide that raced such a load uncovers the host again once the
        // launcher no longer reads as shown.
        let hide = body("\nfn hide_now(");
        let unshown = hide
            .find("remove(host)")
            .expect("the hide unlists the launcher");
        let uncovered = hide
            .find("stage_js(\"hostUncovered\", 0)")
            .expect("and uncovers the host after that");
        assert!(unshown < uncovered);
        assert!(MAIN.contains("launcher_panel::host_page_loaded(webview)"));
        assert!(MAIN.contains("PageLoadEvent::Finished"));
    }

    #[test]
    fn one_transition_per_host_at_a_time() {
        let first = TransitionGuard::take("local::w-guard").expect("first take");
        assert!(TransitionGuard::take("local::w-guard").is_none());
        assert!(TransitionGuard::take("local::w-other").is_some());
        drop(first);
        assert!(TransitionGuard::take("local::w-guard").is_some());
    }

    /// The invoke names in a source: `tauriInvoke("...")` or
    /// `tauriInvoke<T>("...")` calls in the SPA's desktop module, and
    /// `invoke('...'` calls in the key bridge.
    fn invoked(src: &str, needle: &str, quote: char) -> Vec<String> {
        src.match_indices(needle)
            .filter_map(|(at, _)| {
                let rest = &src[at + needle.len()..];
                rest.split_once(quote).map(|(name, _)| name.to_string())
            })
            .collect()
    }

    fn spa_tauri_invokes(src: &str) -> Vec<String> {
        let mut commands = Vec::new();
        for (at, _) in src.match_indices("tauriInvoke") {
            let rest = &src[at + "tauriInvoke".len()..];
            let rest = match rest.strip_prefix('<') {
                Some(generics) => match generics.find(">(") {
                    Some(close) => &generics[close + 1..],
                    None => continue,
                },
                None => rest,
            };
            let Some(args) = rest.strip_prefix('(') else {
                continue;
            };
            let Some(quoted) = args.trim_start().strip_prefix('"') else {
                continue;
            };
            let Some((name, _)) = quoted.split_once('"') else {
                continue;
            };
            commands.push(name.to_string());
        }
        commands
    }

    #[test]
    fn the_launcher_ipc_answers_every_invoke_the_launcher_makes() {
        const LAUNCHER_DESKTOP_TS: &str =
            include_str!("../../../web/packages/launcher/src/api/desktop.ts");
        const MOBILE_ONLY_LAUNCHER_COMMANDS: &[&str] =
            &["native_vocabulary", "mobile_recover_connection"];
        let spa = spa_tauri_invokes(LAUNCHER_DESKTOP_TS);
        // Parser honesty: both plain and generic tauriInvoke calls parse into
        // this exact list; the function definition line takes a parameter name,
        // not a quoted literal, so only real calls are found.
        assert_eq!(
            spa,
            vec![
                "toggle_launcher_panel",
                "native_vocabulary",
                "mobile_recover_connection",
                "reload_window",
                "restart_desktop_after_update",
                "request_app_quit"
            ],
            "the launcher's invoke vocabulary changed; teach LauncherCommand the new command",
        );
        for command in MOBILE_ONLY_LAUNCHER_COMMANDS {
            assert!(
                spa.iter().any(|entry| entry == command),
                "mobile-only launcher command `{command}` is no longer invoked by launcher desktop.ts",
            );
            assert_eq!(
                LauncherCommand::parse(command),
                None,
                "mobile-only launcher command `{command}` is answered by desktop LauncherCommand; remove the stale exclusion",
            );
        }
        let bridge = invoked(LAUNCHER_BRIDGE_JS, "invoke('", '\'');
        assert_eq!(
            bridge,
            vec![
                "reload_window",
                "toggle_launcher_panel",
                "zoom_in",
                "zoom_out",
                "zoom_reset"
            ]
        );
        for command in spa
            .iter()
            .filter(|cmd| !MOBILE_ONLY_LAUNCHER_COMMANDS.contains(&cmd.as_str()))
            .chain(bridge.iter())
        {
            assert!(
                LauncherCommand::parse(command).is_some(),
                "the launcher invokes `{command}` but the in-window IPC does not answer it",
            );
        }
        assert_eq!(LauncherCommand::parse("open_devtools"), None);
        assert_eq!(LauncherCommand::parse("probe_url"), None);
    }

    /// The bridge carries the launcher menubar's own chords by the ids of
    /// the items they run, each only while the desktop says the window wears
    /// no menubar.
    #[test]
    fn the_bridge_carries_the_menubar_chords_by_item_id() {
        let named = invoked(LAUNCHER_BRIDGE_JS, "return '", '\'');
        assert_eq!(
            named, MENU_CHORD_ITEMS,
            "the bridge's chords name these items"
        );
        for id in MENU_CHORD_ITEMS {
            assert_eq!(
                LauncherCommand::parse(id),
                Some(LauncherCommand::MenuItem(id))
            );
        }
        assert_eq!(LauncherCommand::parse("app-new-window"), None);
        assert_eq!(LauncherCommand::parse("view-toggle-launcher"), None);
        assert!(LAUNCHER_BRIDGE_JS
            .contains("if (window.__chanLauncherMenuChords !== true) return null;"));
        assert_eq!(MENU_CHORDS_GLOBAL, "window.__chanLauncherMenuChords");
        assert_eq!(
            menu_chords_js(true),
            "window.__chanLauncherMenuChords = true;"
        );
        assert_eq!(
            menu_chords_js(false),
            "window.__chanLauncherMenuChords = false;"
        );
    }

    /// Each chord is the accelerator of the menubar item it runs.
    #[test]
    fn each_bridge_chord_is_its_menubar_items_accelerator() {
        const MAIN: &str = include_str!("main.rs");
        let (_, submenu) = MAIN
            .split_once("\npub(crate) fn launcher_submenu(")
            .expect("the launcher menubar's builder");
        let submenu = submenu
            .split_once("\n}\n")
            .expect("it ends at a column-0 brace")
            .0;
        for (id, accelerator, chord) in [
            (
                "app-new-terminal",
                "CmdOrCtrl+Shift+T",
                "if (key === 't' && e.shiftKey && !e.altKey) return 'app-new-terminal';",
            ),
            (
                "app-close-window",
                "CmdOrCtrl+Alt+W",
                "if (key === 'w' && e.altKey && !e.shiftKey) return 'app-close-window';",
            ),
            (
                "chan-quit",
                "CmdOrCtrl+Q",
                "if (key === 'q' && !e.shiftKey && !e.altKey) return 'chan-quit';",
            ),
        ] {
            let (_, item) = submenu
                .split_once(&format!("MenuItemBuilder::with_id(\"{id}\""))
                .unwrap_or_else(|| panic!("the menubar has {id}"));
            let item = item.split_once(".build(app)").expect("the item is built").0;
            assert!(
                item.contains(&format!(".accelerator(\"{accelerator}\")")),
                "{id} is {accelerator} in the menubar"
            );
            assert!(
                LAUNCHER_BRIDGE_JS.contains(chord),
                "{id} is {accelerator} in the bridge"
            );
        }
        assert!(
            LAUNCHER_BRIDGE_JS.contains("if (!e.ctrlKey || e.metaKey || e.repeat) return null;")
        );
    }

    /// Only a Windows window in the mode, which wears no menubar while its
    /// launcher shows, has its chords served by the bridge; everywhere else
    /// the menubar's accelerators serve them and a bridge invoke is refused,
    /// so no chord runs twice.
    #[test]
    fn only_a_window_without_a_menubar_has_the_bridge_serve_its_chords() {
        assert!(bridge_serves_menu_chords(true, true));
        assert!(!bridge_serves_menu_chords(true, false));
        assert!(!bridge_serves_menu_chords(false, true));
        assert!(!bridge_serves_menu_chords(false, false));
    }

    /// The bridge hears the desktop's decision on every menubar decision and
    /// after every launcher page load, and the desktop checks it again
    /// before it runs an item. Pinned in the source because each needs a
    /// live Windows window.
    #[test]
    fn the_chord_decision_reaches_the_bridge_and_gates_the_item() {
        const SOURCE: &str = include_str!("launcher_panel.rs");
        let (production, _) = SOURCE
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        let body = |head: &str| {
            let (_, rest) = production.split_once(head).expect("the function exists");
            rest.split_once("\n}\n")
                .expect("it ends at a column-0 brace")
                .0
        };
        let menu = body("\nfn sync_launcher_menu(");
        let told = menu
            .find("sync_menu_chords(host);")
            .expect("the menubar decision tells the bridge");
        let decided = menu
            .find("if wears == host.menu().is_some()")
            .expect("before the early return");
        assert!(told < decided);
        let sync = body("\nfn sync_menu_chords(");
        assert!(sync.contains("menu_chords_js(serves_menu_chords(host))"));
        let build = body("\nfn build_panel(");
        let loaded = build
            .split_once("wry::PageLoadEvent::Finished")
            .expect("the page load hook")
            .1;
        assert!(loaded.contains("sync_menu_chords(&window);"));
        let ipc = body("\nfn handle_ipc(");
        let (_, item) = ipc
            .split_once("Some(LauncherCommand::MenuItem(id)) =>")
            .expect("the IPC answers a menubar item");
        let gate = item
            .find("serves_menu_chords(&window)")
            .expect("the item runs only where the bridge serves it");
        let run = item
            .find("crate::run_menu_item(app, id, Some(host));")
            .expect("as the menubar runs it, for the window the chord came from");
        assert!(gate < run);
    }

    #[test]
    fn every_event_the_launcher_listens_to_reaches_it() {
        const LAUNCHER_APP: &str = include_str!("../../../web/packages/launcher/src/App.svelte");
        const MOBILE_ONLY_LAUNCHER_EVENTS: &[&str] = &["mobile-recovery-state"];
        let mut listened: Vec<String> = LAUNCHER_APP
            .match_indices("onTauriEvent")
            .skip(1) // the import line
            .filter_map(|(at, _)| {
                let rest = &LAUNCHER_APP[at..];
                let open = rest.find('"')?;
                let name = &rest[open + 1..];
                name.split_once('"').map(|(name, _)| name.to_string())
            })
            .collect();
        listened.extend(invoked(crate::privacy::BRIDGE, "listen('", '\''));
        listened.sort();
        for event in MOBILE_ONLY_LAUNCHER_EVENTS {
            assert!(
                listened.iter().any(|entry| entry == event),
                "mobile-only launcher event `{event}` is no longer subscribed in launcher App.svelte",
            );
            assert!(
                !FORWARDED_EVENTS.contains(event) && *event != SHOW_CARD_EVENT,
                "mobile-only launcher event `{event}` is forwarded by desktop; remove the stale exclusion",
            );
        }
        // The card event is the one the desktop addresses to a single
        // launcher, and the only one.
        let mut delivered: Vec<String> = FORWARDED_EVENTS
            .iter()
            .chain([&SHOW_CARD_EVENT])
            .chain(MOBILE_ONLY_LAUNCHER_EVENTS.iter())
            .map(|e| e.to_string())
            .collect();
        delivered.sort();
        assert_eq!(listened, delivered);
        assert!(!FORWARDED_EVENTS.contains(&SHOW_CARD_EVENT));
    }

    /// The card event names the devserver by the card's key, or no devserver
    /// for the screen's first card, in the field the launcher reads.
    #[test]
    fn the_card_event_names_the_devserver_or_none() {
        const COMPUTER_ACTIONS: &str =
            include_str!("../../../web/packages/launcher/src/state/computerActions.ts");
        assert_eq!(
            show_card_js(Some("ds-1")),
            r#"window.__chanLauncherHost&&window.__chanLauncherHost.emit("launcher-show-devserver-card",{"devserverId":"ds-1"});"#
        );
        assert_eq!(
            show_card_js(None),
            r#"window.__chanLauncherHost&&window.__chanLauncherHost.emit("launcher-show-devserver-card",{"devserverId":null});"#
        );
        // A quote in an id stays inside its JSON string.
        assert!(show_card_js(Some("a\"b")).contains(r#"{"devserverId":"a\"b"}"#));
        assert!(COMPUTER_ACTIONS.contains("devserverId"));
    }

    /// The card goes to the host's own launcher once a show has made it
    /// visible, under the host's transition guard so no toggle interleaves,
    /// and never through the broadcast every launcher hears. Pinned in the
    /// source because the show needs a live webview.
    #[test]
    fn the_card_follows_the_show_in_the_hosts_launcher_alone() {
        const SOURCE: &str = include_str!("launcher_panel.rs");
        let (production, _) = SOURCE
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        let (_, rest) = production
            .split_once("\npub(crate) async fn show_card(")
            .expect("the function exists");
        let show = rest
            .split_once("\n}\n")
            .expect("it ends at a column-0 brace")
            .0;
        let guard = show
            .find("TransitionGuard::take(host)")
            .expect("the card waits for the host's transition guard");
        let shown = show
            .find("show_async(app, host).await?;")
            .expect("a hidden screen is shown first");
        let checked = show
            .find("if !panel_is_visible(host) {\n            return Err(")
            .expect("a show that did not happen is refused");
        let keyboard = show
            .find("reclaim_keyboard(&host);")
            .expect("the shown launcher holds the keyboard");
        let card = show
            .find("evaluate_in_launcher(&host, &script);")
            .expect("the card goes to this host's launcher");
        assert!(guard < shown && shown < checked && checked < keyboard && keyboard < card);
        assert!(!show.contains("emit("), "the card is not broadcast");
    }

    #[test]
    fn the_ipc_shim_stands_in_for_the_tauri_calls_the_launcher_makes() {
        // api/desktop.ts reaches `__TAURI__.core.invoke` and
        // `__TAURI__.event.listen`, and reads an event's `payload`.
        assert!(
            LAUNCHER_IPC_JS.contains("window.__TAURI__ = { core: { invoke }, event: { listen } };")
        );
        assert!(LAUNCHER_IPC_JS.contains("handler({ event, payload });"));
        assert!(LAUNCHER_IPC_JS.contains("window.ipc.postMessage("));
        assert!(LAUNCHER_IPC_JS.contains("    settle(id, ok, value) {"));
    }

    #[test]
    fn the_launcher_lives_inside_its_host_window() {
        // A second webview in the host's own native window, never a window
        // of its own: built with wry against the host, and never through a
        // Tauri window builder. concat! so the pins don't match this test.
        const LAUNCHER_PANEL_RS: &str = include_str!("launcher_panel.rs");
        let (production, _) = LAUNCHER_PANEL_RS
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        assert!(!production.contains(concat!("WebviewWindow", "Builder")));
        assert!(production.contains(concat!(".build_as_child", "(host)")));
        assert!(production.contains(concat!(".build_gtk", "(&panel)")));
    }

    #[test]
    fn gtk_launcher_panel_opts_out_of_show_all() {
        // tao's window.show() calls gtk_widget_show_all on the host window;
        // without no-show-all, raising a window (for example on titlebar close)
        // re-shows a hidden launcher panel over the host page and its dialogs.
        const LAUNCHER_PANEL_RS: &str = include_str!("launcher_panel.rs");
        let (production, _) = LAUNCHER_PANEL_RS
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        let no_show_all = production
            .find("panel.set_no_show_all(true);")
            .expect("the GTK launcher panel must opt out of ancestor show_all");
        let hide = production
            .find("panel.hide();")
            .expect("the GTK launcher panel starts hidden");
        assert!(no_show_all < hide);
    }

    #[test]
    fn launcher_bridge_claims_reload_and_the_ctrl_shift_toggle() {
        assert!(LAUNCHER_BRIDGE_JS.contains("invoke('reload_window'"));
        assert!(LAUNCHER_BRIDGE_JS.contains("invoke('toggle_launcher_panel'"));
        assert!(LAUNCHER_BRIDGE_JS.contains("key === 'p' && e.shiftKey && !e.metaKey"));
    }

    #[test]
    fn launcher_zoom_uses_the_window_steps_bounds_and_reset() {
        let Some(LauncherCommand::Zoom(up)) = LauncherCommand::parse("zoom_in") else {
            panic!("zoom_in must be a zoom action");
        };
        let Some(LauncherCommand::Zoom(down)) = LauncherCommand::parse("zoom_out") else {
            panic!("zoom_out must be a zoom action");
        };
        let Some(LauncherCommand::Zoom(reset)) = LauncherCommand::parse("zoom_reset") else {
            panic!("zoom_reset must be a zoom action");
        };
        assert!((up.next(1.0) - 1.1).abs() < f64::EPSILON);
        assert!((down.next(1.0) - 0.9).abs() < f64::EPSILON);
        assert_eq!(up.next(4.95), crate::ZOOM_MAX);
        assert_eq!(down.next(0.3), crate::ZOOM_MIN);
        assert_eq!(up.next(crate::ZOOM_MAX), crate::ZOOM_MAX);
        assert_eq!(down.next(crate::ZOOM_MIN), crate::ZOOM_MIN);
        assert_eq!(reset.next(crate::ZOOM_MIN), 1.0);
        assert_eq!(reset.next(crate::ZOOM_MAX), 1.0);
    }
}
