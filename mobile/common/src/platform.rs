//! Native operations required by the shared mobile runtime.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use tokio::sync::watch;

use crate::auth::StoredPat;
use crate::gateway::GatewayAttempt;
use crate::wireguard::AccessGuard;

static PLATFORM: OnceLock<Arc<dyn MobilePlatform>> = OnceLock::new();

pub(crate) fn install_global(platform: Arc<dyn MobilePlatform>) -> Result<(), String> {
    PLATFORM
        .set(platform)
        .map_err(|_| "mobile platform initialized more than once".to_string())
}

pub(crate) fn global() -> Result<&'static dyn MobilePlatform, String> {
    PLATFORM
        .get()
        .map(Arc::as_ref)
        .ok_or_else(|| "mobile platform is not initialized".to_string())
}

#[cfg(test)]
thread_local! {
    static TEST_PLATFORM: std::cell::RefCell<Option<Arc<dyn MobilePlatform>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
pub(crate) fn test_global() -> Option<Arc<dyn MobilePlatform>> {
    TEST_PLATFORM.with(|cell| cell.borrow().clone())
}

#[cfg(test)]
pub(crate) fn with_test_platform<T>(
    platform: Arc<dyn MobilePlatform>,
    run: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Arc<dyn MobilePlatform>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_PLATFORM.with(|cell| {
                cell.replace(self.0.take());
            });
        }
    }
    let previous = TEST_PLATFORM.with(|cell| cell.replace(Some(platform)));
    let _restore = Restore(previous);
    run()
}

/// A process-lifetime native adapter. Implementations own their Tauri app
/// handle and dispatch WebView or browser work to the platform UI thread.
/// Setup and page-stop work run on Tauri's event loop. On Android, wry calls
/// page-load hooks on the Java UI thread; lifecycle notifications originate
/// from platform callbacks. Cookie installation and sign-in start run on
/// their callers and may block them; adapters must bound native waits.
/// PAT reads may run inside async tasks,
/// so implementations must avoid unbounded blocking there as well.
pub trait MobilePlatform: Send + Sync + 'static {
    /// Prefix for the credential label shown during gateway sign-in.
    fn client_label_prefix(&self) -> &'static str;

    /// Identifier stamped by the platform crate's build script.
    fn build_id(&self) -> &'static str;

    /// Confirm the native WebView proxy before constructing a WebView.
    fn install_webview_proxy(&self, addr: SocketAddr) -> Result<(), String>;

    /// Confirm both session cookies, retaining the origin writer until the
    /// native completion callback finishes even if the caller times out.
    fn install_cookies(
        &self,
        origin: &str,
        gate: &str,
        csrf: &str,
        access: Option<AccessGuard>,
    ) -> Result<(), String>;

    /// Stop a protected page from Tauri's event loop before returning home.
    fn stop_webview_loading(&self, window_label: &str) -> Result<(), String>;

    /// Schedule browser sign-in; the callback settles the current attempt.
    fn start_signin(
        &self,
        authorize_url: &str,
        gateway_id: &str,
        attempt: Arc<GatewayAttempt>,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), String>;

    /// Read a credential; an absent or invalidated entry returns `Ok(None)`.
    fn load_pat(&self, account: &str) -> Result<Option<StoredPat>, String>;

    /// Store a credential without including its secret in errors or logs.
    fn store_pat(&self, account: &str, pat: &StoredPat) -> Result<(), String>;

    /// Remove a credential; an already absent entry is success.
    fn clear_pat(&self, account: &str) -> Result<(), String>;

    /// Install a platform Back affordance after main exists and after each
    /// finished main page load.
    fn on_main_webview_ready(&self) {}

    /// Register platform lifecycle delivery after shared setup completes.
    fn install_lifecycle_observer(&self) -> Result<(), String> {
        Ok(())
    }

    /// Keep the directory `dir` and everything in it out of device backups.
    /// A no-op where the app's files are not backed up: Android's backup
    /// and device-transfer rules already exclude them.
    fn exclude_from_backup(&self, _dir: &Path) -> Result<(), String> {
        Ok(())
    }

    /// Clear the WebView's HTTP caches and service workers, keeping local
    /// storage and cookies, and call `done` with the outcome, once. The
    /// default has nothing to clear: Android's activity deletes the
    /// WebView's cache before any WebView exists.
    fn clear_webview_cache(&self, done: Box<dyn FnOnce(Result<(), String>) + Send>) {
        done(Ok(()));
    }

    /// Whether the WebView's cache is cleared from here
    /// ([`Self::clear_webview_cache`]), so boot holds the launcher until the
    /// clear answers. Android's activity deletes the cache before any WebView
    /// exists, so it has nothing to hold for, and its main is built on the
    /// launcher's URL, which a WebView re-created after a configuration change
    /// loads again.
    fn clears_webview_cache(&self) -> bool {
        false
    }

    /// Show `url`, a `cs tunnel` listener on the phone's loopback, in a
    /// native view that carries no IPC and keeps the app in the foreground,
    /// so the tunnel stays open while it shows.
    fn open_tunnel_view(&self, _url: &str) -> Result<(), String> {
        Err("this platform has no view to open a tunnel in".to_string())
    }

    /// Offer `path`, a file the main WebView downloaded, through the
    /// platform's share sheet over the WebView.
    fn share_download(&self, _path: &Path) -> Result<(), String> {
        Err("this platform has no share sheet for downloads".to_string())
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct FakePlatform {
    pub(crate) calls: std::sync::Mutex<Vec<String>>,
    pub(crate) pat: std::sync::Mutex<Option<StoredPat>>,
    pub(crate) fail_signin: std::sync::atomic::AtomicBool,
    pub(crate) fail_stop: std::sync::atomic::AtomicBool,
    /// Act as a platform that clears nothing from Rust, as Android does.
    pub(crate) no_cache_clear: std::sync::atomic::AtomicBool,
    #[allow(clippy::type_complexity)]
    pub(crate) clear_done: std::sync::Mutex<Option<Box<dyn FnOnce(Result<(), String>) + Send>>>,
}

#[cfg(test)]
impl MobilePlatform for FakePlatform {
    fn client_label_prefix(&self) -> &'static str {
        "fake"
    }
    fn build_id(&self) -> &'static str {
        "fake-build"
    }
    fn install_webview_proxy(&self, _addr: SocketAddr) -> Result<(), String> {
        Ok(())
    }
    fn install_cookies(
        &self,
        origin: &str,
        gate: &str,
        csrf: &str,
        _access: Option<AccessGuard>,
    ) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("cookies:{origin}:{gate}:{csrf}"));
        Ok(())
    }
    fn stop_webview_loading(&self, label: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("stop:{label}"));
        if self.fail_stop.load(std::sync::atomic::Ordering::Relaxed) {
            Err("fake stop failed".into())
        } else {
            Ok(())
        }
    }
    fn start_signin(
        &self,
        _url: &str,
        id: &str,
        _attempt: Arc<GatewayAttempt>,
        _shutdown: watch::Receiver<bool>,
    ) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("signin:{id}"));
        if self.fail_signin.load(std::sync::atomic::Ordering::Relaxed) {
            Err("fake signin failed".into())
        } else {
            Ok(())
        }
    }
    fn load_pat(&self, account: &str) -> Result<Option<StoredPat>, String> {
        self.calls.lock().unwrap().push(format!("load:{account}"));
        Ok(self.pat.lock().unwrap().clone())
    }
    fn store_pat(&self, account: &str, pat: &StoredPat) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("store:{account}"));
        *self.pat.lock().unwrap() = Some(pat.clone());
        Ok(())
    }
    fn clear_pat(&self, account: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("clear:{account}"));
        self.pat.lock().unwrap().take();
        Ok(())
    }
    fn exclude_from_backup(&self, dir: &Path) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("exclude-from-backup:{}", dir.display()));
        Ok(())
    }
    fn clear_webview_cache(&self, done: Box<dyn FnOnce(Result<(), String>) + Send>) {
        self.calls
            .lock()
            .unwrap()
            .push("clear-webview-cache".into());
        *self.clear_done.lock().unwrap() = Some(done);
    }
    fn clears_webview_cache(&self) -> bool {
        !self
            .no_cache_clear
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    fn open_tunnel_view(&self, url: &str) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("open-tunnel-view:{url}"));
        Ok(())
    }
}
