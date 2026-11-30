//! Native operations required by the shared mobile runtime.

use std::net::SocketAddr;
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

/// A process-lifetime native adapter. Implementations own their Tauri app
/// handle and dispatch WebView or browser work to the platform UI thread.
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

    /// Stop a protected page on the UI thread before returning home.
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

    /// Install a platform back affordance after the main WebView exists.
    fn on_main_webview_ready(&self) {}

    /// Register platform lifecycle delivery after shared setup completes.
    fn install_lifecycle_observer(&self) -> Result<(), String> {
        Ok(())
    }
}
