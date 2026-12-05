//! The one-time clean-up of the WebView's HTTP caches.
//!
//! Builds before v0.137.0 let the WebView cache the launcher's hashed assets
//! as `immutable` for a year on a loopback port the app reuses, and a process
//! that once held that port could have planted entries with cache headers of
//! its own. A chunk whose bytes do not change between builds keeps its name,
//! so such an entry can outlive updates. On a start without the marker, boot
//! opens `"main"` on a native page, the platform clears the HTTP caches
//! (local storage and cookies stay), and only then does `"main"` open the
//! launcher. The marker is written only after a clear succeeds, so a failed
//! or timed-out clear runs again at the next start. A port that leaves the
//! bounded list of ports `cs tunnel` listeners held removes the marker, so
//! the clear runs again before the launcher could take that port.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::Manager;

use crate::AppState;

/// How long boot waits for the platform's clear before it opens the
/// launcher anyway; the next start then tries again.
pub(crate) const CLEAR_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether this start still has the clear to run: the platform clears from
/// here and no clear has succeeded yet.
pub(crate) fn clear_pending(state: &AppState, platform: &dyn crate::MobilePlatform) -> bool {
    platform.clears_webview_cache() && !state.store.lock().unwrap().webview_cache_marker().exists()
}

fn mark_cleared(state: &AppState) -> std::io::Result<()> {
    let marker = state.store.lock().unwrap().webview_cache_marker();
    if let Some(dir) = marker.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(marker, b"cleared\n")
}

/// The native page `"main"` shows while the clear runs: no request leaves
/// it, so nothing reaches the cache being cleared.
pub(crate) fn starting_url() -> url::Url {
    const PAGE: &str = "data:text/html,%3Chtml%3E%3Cmeta%20name%3Dviewport%20content%3Dwidth%3Ddevice-width%3E%3Cbody%3E%3Cp%3EStarting%20Chan%3C%2Fp%3E%3C%2Fbody%3E%3C%2Fhtml%3E";
    PAGE.parse().expect("static starting page URL")
}

/// Ask the platform to clear and return at once. [`finish`] runs once: at
/// the platform's answer, or after `timeout` if none came.
pub(crate) fn start_clear<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    platform: &dyn crate::MobilePlatform,
    timeout: Duration,
) {
    let once = Arc::new(Mutex::new(Some(app.clone())));
    let answered = Arc::clone(&once);
    platform.clear_webview_cache(Box::new(move |result| {
        let app = answered.lock().unwrap().take();
        if let Some(app) = app {
            finish(&app, result);
        }
    }));
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(timeout).await;
        let app = once.lock().unwrap().take();
        if let Some(app) = app {
            finish(&app, Err("the WebView cache clear timed out".into()));
        }
    });
}

/// Record a clear that succeeded, then open on `"main"` what boot would
/// have opened: the launcher, or the native Computers page while the
/// listeners are not proved.
pub(crate) fn finish<R: tauri::Runtime>(app: &tauri::AppHandle<R>, result: Result<(), String>) {
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    match result {
        Ok(()) => {
            if let Err(error) = mark_cleared(&state) {
                tracing::warn!(%error, "the WebView cache was cleared but its marker was not written");
            }
        }
        Err(error) => {
            tracing::warn!(%error, "the WebView cache was not cleared; the next start tries again");
        }
    }
    if let Some(main) = app.get_webview_window("main") {
        crate::boot::open_main_after_clear(app, &state, &main);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    async fn ready_state() -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("desktop").join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let fabric = crate::wireguard::tests::fabric().await;
        state.gateway_manager.fabric.set(fabric).ok().unwrap();
        state.listeners_proved.store(true, Ordering::Release);
        (dir, state)
    }

    /// `"main"` on the starting page, opened as boot opens it: Tauri builds
    /// no webview on a `data:` URL, so a blank one is navigated there.
    fn main_on_starting_page(
        app: &tauri::App<tauri::test::MockRuntime>,
    ) -> tauri::WebviewWindow<tauri::test::MockRuntime> {
        let main = crate::runtime_capability::tests::window_at(app, "main", "about:blank");
        main.navigate(starting_url()).unwrap();
        main
    }

    /// A platform that clears nothing from Rust (Android, whose activity
    /// deletes the cache first) never holds the launcher, so its main is
    /// built on the launcher's URL, the one a re-created WebView loads again.
    #[tokio::test]
    async fn a_platform_that_clears_nothing_from_here_holds_nothing() {
        let (_dir, state) = ready_state().await;
        let platform = crate::platform::FakePlatform::default();
        assert!(clear_pending(&state, &platform), "the first start clears");
        platform.no_cache_clear.store(true, Ordering::Relaxed);
        assert!(
            !clear_pending(&state, &platform),
            "nothing to hold the launcher for"
        );
    }

    /// The marker is written only by a clear that succeeded, so a failed
    /// clear runs again at the next start and a cleared one never does.
    #[tokio::test]
    async fn only_a_successful_clear_ends_the_clean_up() {
        let (_dir, state) = ready_state().await;
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let _main = main_on_starting_page(&app);
        assert!(clear_pending(
            &state,
            &crate::platform::FakePlatform::default()
        ));
        finish(app.handle(), Err("refused".into()));
        assert!(
            clear_pending(&state, &crate::platform::FakePlatform::default()),
            "a failed clear is tried again"
        );
        finish(app.handle(), Ok(()));
        assert!(
            !clear_pending(&state, &crate::platform::FakePlatform::default()),
            "a successful clear is not repeated"
        );
    }

    /// Main stays on the native page until the platform answers, then opens
    /// the launcher.
    #[tokio::test]
    async fn the_launcher_opens_only_after_the_clear() {
        let (_dir, state) = ready_state().await;
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = main_on_starting_page(&app);
        let platform = crate::platform::FakePlatform::default();
        start_clear(app.handle(), &platform, Duration::from_secs(30));
        assert_eq!(
            platform.calls.lock().unwrap().as_slice(),
            ["clear-webview-cache"]
        );
        assert_eq!(
            main.url().unwrap(),
            starting_url(),
            "main waits for the clear"
        );
        let done = platform.clear_done.lock().unwrap().take().unwrap();
        done(Ok(()));
        let home = crate::mobile_auth::mobile_launcher_url(&state).unwrap();
        assert_eq!(main.url().unwrap(), home);
        assert!(!clear_pending(
            &state,
            &crate::platform::FakePlatform::default()
        ));
    }

    /// A platform that never answers does not keep main on the native page:
    /// the timeout opens the launcher and leaves the clear for the next
    /// start, and an answer after it changes nothing.
    #[tokio::test]
    async fn a_clear_that_never_answers_times_out_once() {
        let (_dir, state) = ready_state().await;
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = main_on_starting_page(&app);
        let platform = crate::platform::FakePlatform::default();
        start_clear(app.handle(), &platform, Duration::from_millis(50));
        let home = crate::mobile_auth::mobile_launcher_url(&state).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while main.url().unwrap() != home {
            assert!(
                std::time::Instant::now() < deadline,
                "the timeout never opened the launcher"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            clear_pending(&state, &crate::platform::FakePlatform::default()),
            "a timed-out clear is tried again"
        );
        let late = platform.clear_done.lock().unwrap().take().unwrap();
        late(Ok(()));
        assert!(
            clear_pending(&state, &crate::platform::FakePlatform::default()),
            "an answer after the timeout is ignored"
        );
    }
}
