//! Runtime-minted IPC grants for authenticated gateway devserver origins on iOS.
//!
//! A grant is minted only after the gateway entry endpoint authorizes one
//! explicit roster target. Its `remote.urls` contains that response's validated
//! canonical exact origin, never a discovery-apex wildcard. Official and
//! self-hosted gateways use the same path.
//!
//! Rules the mint must never break, each pinned by a test below:
//!
//! - NO scoped permissions: runtime scope ids collide with build-time ids.
//! - NO deny entries: deny entries are origin-blind in Tauri's `resolve_access`
//!   (the origin-match result of a denied command is discarded), so any deny
//!   entry would kill the command on every origin.
//! - Once per exact origin and process: re-adding a capability accumulates
//!   duplicate resolved-command entries; duplicates are harmless to resolution
//!   but grow the authority without bound. There is no `remove_capability`, so
//!   a removed gateway's runtime ACL entry persists until the app restarts while
//!   `gateway_csrf_token` independently checks live connection state.
//! - The minted JSON must parse and every permission must resolve:
//!   `add_capability`'s string form panics on malformed JSON and on permissions
//!   missing from the build-time ACL manifests. [`mint_exact_origin_grant`]
//!   parses as a guard before handing the string over, and the tests pin
//!   resolution against the real `tauri::generate_context!()`.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use tauri::utils::acl::capability::CapabilityFile;
use tauri::Manager;

/// Canonicalize and validate the one exact origin a runtime capability may
/// carry. The entry validator already enforces the gateway namespace; this
/// guard keeps accidental wildcard, path, query, or userinfo inputs away from
/// `add_capability`.
pub fn exact_origin_remote_urls(exact_origin: &str) -> Result<Vec<String>, String> {
    let parsed = url::Url::parse(exact_origin).map_err(|e| format!("invalid exact origin: {e}"))?;
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https") {
        return Err(format!("exact origin {exact_origin:?} must be http(s)"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("exact origin {exact_origin:?} has no host"))?;
    if host.contains('*')
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(format!(
            "exact origin {exact_origin:?} must contain only scheme, host, and port"
        ));
    }
    Ok(vec![parsed.origin().ascii_serialization()])
}

/// Every app command the minted gateway grant carries on `"main"`.
/// `native_vocabulary` returns this list so a remotely served page knows what
/// this build provides before invoking a command.
pub const GATEWAY_WINDOW_COMMANDS: &[&str] = &[
    "abandon_devserver_for_window",
    "close_window_refusal",
    "create_library_window",
    "focus_library_window",
    "gateway_csrf_token",
    "mobile_back_to_computers",
    "native_vocabulary",
    "open_new_window",
    "reconnect_devserver_for_window",
    "request_close_window",
    "set_terminal_background_opacity",
    "show_computers_for_window",
    "terminal_background_opacity",
    "toggle_launcher_panel",
];

/// The capability JSON minted for one authenticated exact origin on the single
/// iOS webview (`"main"`). No scoped permissions and no deny entries.
pub fn exact_origin_capability_json(exact_origin: &str) -> Result<String, String> {
    let remote_urls = exact_origin_remote_urls(exact_origin)?;
    Ok(serde_json::json!({
        "identifier": "gateway-window",
        "description": "authenticated exact-origin grant for the main webview on a gateway tenant",
        "remote": { "urls": remote_urls },
        "windows": ["main"],
        "permissions": [
            "allow-abandon-devserver-for-window",
            "allow-close-window-refusal",
            "allow-create-library-window",
            "allow-focus-library-window",
            "allow-gateway-csrf-token",
            "allow-mobile-back-to-computers",
            "allow-native-vocabulary",
            "allow-open-new-window",
            "allow-reconnect-devserver-for-window",
            "allow-request-close-window",
            "allow-set-terminal-background-opacity",
            "allow-show-computers-for-window",
            "allow-terminal-background-opacity",
            "allow-toggle-launcher-panel",
            "core:event:allow-listen",
            "core:event:allow-unlisten",
            "opener:default",
            "opener:allow-open-url",
        ],
    })
    .to_string())
}

fn minted_origins() -> &'static Mutex<HashSet<String>> {
    static MINTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    MINTED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Grant `"main"` on `exact_origin` its native IPC vocabulary once per process.
/// An already-open `"main"` webview gains the grant on its next invoke.
pub fn mint_exact_origin_grant<R: tauri::Runtime>(
    manager: &impl Manager<R>,
    exact_origin: &str,
) -> Result<bool, String> {
    let urls = exact_origin_remote_urls(exact_origin)?;
    // Poison-tolerant: an unwind inside add_capability must not wedge every
    // later mint into a panic on this lock; recovering a possibly-stale set
    // risks at most one duplicate re-mint, which resolution tolerates.
    let mut minted = minted_origins().lock().unwrap_or_else(|e| e.into_inner());
    if minted.contains(&urls[0]) {
        tracing::debug!(
            exact_origin = %urls[0],
            "gateway-window capability already minted for this origin"
        );
        return Ok(false);
    }
    let json = exact_origin_capability_json(&urls[0])?;
    // Parse first: the string form of add_capability panics on malformed JSON,
    // so guard with the fallible parse before handing the string over.
    json.parse::<CapabilityFile>()
        .map_err(|e| format!("minted capability does not parse: {e}"))?;
    manager
        .add_capability(json)
        .map_err(|e| format!("adding gateway capability: {e}"))?;
    let origin = urls.into_iter().next().expect("urls is non-empty");
    tracing::info!(
        exact_origin = %origin,
        "minted the gateway-window capability for main on this origin"
    );
    minted.insert(origin);
    Ok(true)
}

#[cfg(test)]
pub(crate) mod tests {
    pub(crate) use ios_test_host::test_support::{
        invoke_from, mock_app_with_context, mock_ios_app, window_at,
    };
}
