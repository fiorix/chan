//! Runtime-minted IPC grants for authenticated devserver origins on mobile,
//! and for the launcher's own loopback origin ([`mint_launcher_origin_grant`]).
//!
//! A grant is minted for one exact origin: a gateway devserver's, after the
//! gateway entry endpoint authorizes one explicit roster target, or a direct
//! devserver's, after it accepted its token, when its address earns native
//! commands (https, or this device). Its `remote.urls` holds a pattern that
//! matches that canonical exact origin and nothing else, never a wildcard.
//! Official and self-hosted gateways use the same path.
//!
//! Rules the mint must never break, pinned by shared and platform tests:
//!
//! - NO scoped permissions: runtime scope ids collide with build-time ids.
//! - NO deny entries: deny entries are origin-blind in Tauri's `resolve_access`
//!   (the origin-match result of a denied command is discarded), so any deny
//!   entry would kill the command on every origin.
//! - Once per exact origin and process: re-adding a capability accumulates
//!   duplicate resolved-command entries; duplicates are harmless to resolution
//!   but grow the authority without bound. There is no `remove_capability`, so
//!   an origin's runtime ACL entry persists until the app restarts after its
//!   devserver is removed; `gateway_csrf_token` independently checks a
//!   gateway's live connection state.
//! - The minted JSON must parse and every permission must resolve:
//!   `add_capability`'s string form panics on malformed JSON and on permissions
//!   missing from the build-time ACL manifests. [`mint_exact_origin_grant`]
//!   parses as a guard before handing the string over, and each platform's
//!   tests pin resolution against its real `tauri::generate_context!()`.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use tauri::utils::acl::capability::CapabilityFile;
use tauri::utils::acl::RemoteUrlPattern;
use tauri::Manager;

/// Canonicalize and validate the one exact origin a runtime capability may
/// carry: scheme, host and port only, and a host of letters, digits, `.`,
/// `-` and `_`, or an IP literal, so it holds no URL pattern syntax but an
/// IPv6 literal's colons, which [`exact_origin_remote_urls`] escapes.
fn canonical_exact_origin(exact_origin: &str) -> Result<url::Url, String> {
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
    let plain_host = match parsed.host() {
        Some(url::Host::Domain(domain)) => domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')),
        Some(url::Host::Ipv4(_) | url::Host::Ipv6(_)) => true,
        None => false,
    };
    if !plain_host {
        return Err(format!(
            "exact origin {exact_origin:?} has a host with characters other than letters, digits, '.', '-' and '_'"
        ));
    }
    url::Url::parse(&parsed.origin().ascii_serialization())
        .map_err(|e| format!("invalid exact origin: {e}"))
}

/// The remote URL Tauri matches pages against for one exact origin. An IPv6
/// literal's colons are escaped: a bare colon starts a named group in Tauri's
/// URL pattern syntax, which fails to parse or matches more than the origin.
pub fn exact_origin_remote_urls(exact_origin: &str) -> Result<Vec<String>, String> {
    let origin = canonical_exact_origin(exact_origin)?;
    let host = origin.host_str().expect("canonical origin has a host");
    let host = match origin.host() {
        Some(url::Host::Ipv6(_)) => host.replace(':', "\\:"),
        _ => host.to_owned(),
    };
    let port = origin.port().map(|p| format!(":{p}")).unwrap_or_default();
    let remote_url = format!("{}://{host}{port}", origin.scheme());
    let pattern: RemoteUrlPattern = remote_url
        .parse()
        .map_err(|e| format!("exact origin {remote_url:?} is not a URL pattern: {e:?}"))?;
    if !pattern.test(&origin) {
        return Err(format!(
            "URL pattern {remote_url:?} does not match its own origin"
        ));
    }
    Ok(vec![remote_url])
}

/// Every app command the minted grant carries on `"main"`.
/// `native_vocabulary` returns this list so a remotely served page knows what
/// this build provides before invoking a command.
pub const GATEWAY_WINDOW_COMMANDS: &[&str] = &[
    "abandon_devserver_for_window",
    "close_window_refusal",
    "create_library_window",
    "focus_library_window",
    "gateway_csrf_token",
    "list_reverse_tunnels",
    "mobile_back_to_computers",
    "mobile_recover_connection",
    "native_vocabulary",
    "open_external_url",
    "open_new_window",
    "open_reverse_tunnel",
    "open_reverse_tunnel_view",
    "reconnect_devserver_for_window",
    "request_close_window",
    "reload_window",
    "set_terminal_background_opacity",
    "show_computers_for_window",
    "terminal_background_opacity",
    "toggle_launcher_panel",
];

/// The capability JSON minted for one authenticated exact origin on the single
/// mobile webview (`"main"`). No scoped permissions and no deny entries.
pub fn exact_origin_capability_json(exact_origin: &str) -> Result<String, String> {
    let remote_urls = exact_origin_remote_urls(exact_origin)?;
    Ok(serde_json::json!({
        "identifier": "gateway-window",
        "description": "authenticated exact-origin grant for the main webview on a devserver origin",
        "remote": { "urls": remote_urls },
        "local": false,
        "windows": ["main"],
        "permissions": [
            "allow-abandon-devserver-for-window",
            "allow-close-window-refusal",
            "allow-create-library-window",
            "allow-focus-library-window",
            "allow-gateway-csrf-token",
            "allow-list-reverse-tunnels",
            "allow-mobile-back-to-computers",
            "allow-mobile-recover-connection",
            "allow-native-vocabulary",
            "allow-open-external-url",
            "allow-open-new-window",
            "allow-open-reverse-tunnel",
            "allow-open-reverse-tunnel-view",
            "allow-reconnect-devserver-for-window",
            "allow-request-close-window",
            "allow-reload-window",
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

/// The launcher's grant on `"main"`, minted for the embedded server's exact
/// loopback origin at boot and again whenever the listener moves to a fresh
/// port ([`mint_launcher_origin_grant`]), so no other loopback port and no
/// `localhost` page holds it. Each platform's static capability lists the
/// same permissions and names no remote origin (pinned by the platform
/// tests).
pub const LAUNCHER_PERMISSIONS: &[&str] = &[
    "allow-mobile-back-to-computers",
    "allow-mobile-recover-connection",
    "allow-reload-window",
    "allow-terminal-background-opacity",
    "allow-set-terminal-background-opacity",
    "allow-toggle-launcher-panel",
    "allow-native-vocabulary",
    "allow-open-external-url",
    "allow-mobile-deliver-pending-show-card",
    "core:event:allow-listen",
    "core:event:allow-unlisten",
    "opener:default",
    "opener:allow-open-url",
];

/// The capability JSON minted for the launcher's exact loopback origin on
/// `"main"`.
pub fn launcher_capability_json(addr: std::net::SocketAddr) -> Result<String, String> {
    if addr.ip() != std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) {
        return Err(format!(
            "the launcher's origin must be on 127.0.0.1, not {addr}"
        ));
    }
    let remote_urls = exact_origin_remote_urls(&format!("http://{addr}"))?;
    Ok(serde_json::json!({
        "identifier": "launcher-origin",
        "description": "the launcher's grant for the main webview on the embedded server's exact loopback origin",
        "remote": { "urls": remote_urls },
        "local": false,
        "windows": ["main"],
        "permissions": LAUNCHER_PERMISSIONS,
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
    let origin = canonical_exact_origin(exact_origin)?
        .origin()
        .ascii_serialization();
    // Poison-tolerant: an unwind inside add_capability must not wedge every
    // later mint into a panic on this lock; recovering a possibly-stale set
    // risks at most one duplicate re-mint, which resolution tolerates.
    let mut minted = minted_origins().lock().unwrap_or_else(|e| e.into_inner());
    if minted.contains(&origin) {
        tracing::debug!(
            exact_origin = %origin,
            "gateway-window capability already minted for this origin"
        );
        return Ok(false);
    }
    let json = exact_origin_capability_json(&origin)?;
    // Parse first: the string form of add_capability panics on malformed JSON,
    // so guard with the fallible parse before handing the string over.
    json.parse::<CapabilityFile>()
        .map_err(|e| format!("minted capability does not parse: {e}"))?;
    manager
        .add_capability(json)
        .map_err(|e| format!("adding devserver capability: {e}"))?;
    tracing::info!(
        exact_origin = %origin,
        "minted the gateway-window capability for main on this origin"
    );
    minted.insert(origin);
    Ok(true)
}

/// The ports of every launcher origin this process granted: the live one and
/// each the listener left. Tauri cannot take a grant back, so each keeps the
/// launcher's commands until the app restarts.
pub(crate) fn launcher_granted_ports() -> Vec<u16> {
    let minted = minted_origins().lock().unwrap_or_else(|e| e.into_inner());
    minted
        .iter()
        .filter_map(|key| key.strip_prefix("launcher http://"))
        .filter_map(|addr| addr.parse::<std::net::SocketAddr>().ok())
        .map(|addr| addr.port())
        .collect()
}

/// Grant `"main"` the launcher's commands on the embedded server's exact
/// loopback origin, once per origin and process. A port the listener has
/// left keeps its grant until the app restarts, as Tauri has no
/// `remove_capability`. The listener leaves a port when it cannot prove it
/// still owns it, so another process may serve that origin, and its page
/// would hold the launcher's commands if `"main"` showed it.
pub fn mint_launcher_origin_grant<R: tauri::Runtime>(
    manager: &impl Manager<R>,
    addr: std::net::SocketAddr,
) -> Result<bool, String> {
    let json = launcher_capability_json(addr)?;
    let key = format!("launcher http://{addr}");
    let mut minted = minted_origins().lock().unwrap_or_else(|e| e.into_inner());
    if minted.contains(&key) {
        return Ok(false);
    }
    json.parse::<CapabilityFile>()
        .map_err(|e| format!("minted launcher capability does not parse: {e}"))?;
    manager
        .add_capability(json)
        .map_err(|e| format!("adding the launcher's capability: {e}"))?;
    tracing::info!(%addr, "minted the launcher capability for main on its origin");
    minted.insert(key);
    Ok(true)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use tauri::utils::acl::manifest::Manifest;
    use tauri::utils::acl::resolved::Resolved;
    use tauri::utils::acl::{Permission, PermissionSet, APP_ACL_KEY};
    use tauri::{WebviewUrl, WebviewWindowBuilder};

    pub(crate) fn mock_mobile_app() -> tauri::App<tauri::test::MockRuntime> {
        // Shared behavior tests need to admit a runtime grant during gateway
        // entry. Platform tests use their generated contexts to check the
        // actual permissions and command dispatch.
        let mut app_manifest = Manifest::default();
        let launcher_commands = super::LAUNCHER_PERMISSIONS
            .iter()
            .filter_map(|permission| permission.strip_prefix("allow-"))
            .map(|command| command.replace('-', "_"));
        for command in super::GATEWAY_WINDOW_COMMANDS
            .iter()
            .map(|command| command.to_string())
            .chain(launcher_commands)
        {
            let identifier = format!("allow-{}", command.replace('_', "-"));
            app_manifest.permissions.insert(
                identifier.clone(),
                Permission {
                    identifier,
                    ..Default::default()
                },
            );
        }
        let mut event_manifest = Manifest::default();
        for identifier in ["allow-listen", "allow-unlisten"] {
            event_manifest.permissions.insert(
                identifier.into(),
                Permission {
                    identifier: identifier.into(),
                    ..Default::default()
                },
            );
        }
        let mut opener_manifest = Manifest::default();
        opener_manifest.permissions.insert(
            "allow-open-url".into(),
            Permission {
                identifier: "allow-open-url".into(),
                ..Default::default()
            },
        );
        opener_manifest.default_permission = Some(PermissionSet {
            identifier: "default".into(),
            description: "shared test grant".into(),
            permissions: Vec::new(),
        });
        let mut acl = BTreeMap::new();
        acl.insert(APP_ACL_KEY.into(), app_manifest);
        acl.insert("core:event".into(), event_manifest);
        acl.insert("opener".into(), opener_manifest);
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        *context.runtime_authority_mut() =
            tauri::ipc::RuntimeAuthority::new(acl, Resolved::default());
        tauri::test::mock_builder()
            .plugin(tauri_plugin_opener::init())
            .build(context)
            .expect("shared mobile mock app")
    }

    pub(crate) fn window_at(
        app: &tauri::App<tauri::test::MockRuntime>,
        label: &str,
        url: &str,
    ) -> tauri::WebviewWindow<tauri::test::MockRuntime> {
        WebviewWindowBuilder::new(app, label, WebviewUrl::External(url.parse().unwrap()))
            .build()
            .expect("shared mobile mock webview")
    }

    fn pattern_of(origin: &str) -> tauri::utils::acl::RemoteUrlPattern {
        let urls = super::exact_origin_remote_urls(origin).expect("origin admitted");
        assert_eq!(urls.len(), 1);
        urls[0]
            .parse()
            .expect("Tauri parses the remote URL pattern")
    }

    fn matches(pattern: &tauri::utils::acl::RemoteUrlPattern, page: &str) -> bool {
        pattern.test(&page.parse().unwrap())
    }

    /// The launcher's grant names its exact loopback origin on main, with
    /// the launcher's permissions, once per origin.
    #[test]
    fn the_launcher_grant_is_for_its_exact_loopback_origin_once() {
        let addr: std::net::SocketAddr = "127.0.0.1:21011".parse().unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&super::launcher_capability_json(addr).unwrap()).unwrap();
        assert_eq!(
            json["remote"]["urls"],
            serde_json::json!(["http://127.0.0.1:21011"])
        );
        assert_eq!(json["windows"], serde_json::json!(["main"]));
        assert_eq!(
            json["permissions"],
            serde_json::json!(super::LAUNCHER_PERMISSIONS)
        );
        let launcher = pattern_of("http://127.0.0.1:21011");
        assert!(matches(&launcher, "http://127.0.0.1:21011/?t=tok"));
        assert!(!matches(&launcher, "http://127.0.0.1:21012/"));
        assert!(!matches(&launcher, "http://localhost:21011/"));
        for elsewhere in ["0.0.0.0:21011", "[::1]:21011", "192.168.1.2:21011"] {
            assert!(
                super::launcher_capability_json(elsewhere.parse().unwrap()).is_err(),
                "{elsewhere} is not the launcher's loopback origin"
            );
        }
        let app = mock_mobile_app();
        assert_eq!(
            super::mint_launcher_origin_grant(app.handle(), addr),
            Ok(true)
        );
        assert_eq!(
            super::mint_launcher_origin_grant(app.handle(), addr),
            Ok(false)
        );
        let moved: std::net::SocketAddr = "127.0.0.1:21012".parse().unwrap();
        assert_eq!(
            super::mint_launcher_origin_grant(app.handle(), moved),
            Ok(true)
        );
    }

    #[test]
    fn an_ipv6_literal_origin_is_a_pattern_for_that_origin_only() {
        let loopback = pattern_of("http://[::1]:7011");
        assert!(matches(&loopback, "http://[::1]:7011/notes/index.html?w=1"));
        assert!(!matches(&loopback, "http://[::1]:7012/"));
        assert!(!matches(&loopback, "http://[::2]:7011/"));
        assert!(!matches(&loopback, "http://127.0.0.1:7011/"));
        let global = pattern_of("https://[2001:db8:abcd:ef::1]");
        assert!(matches(&global, "https://[2001:db8:abcd:ef::1]/"));
        assert!(!matches(&global, "https://[2001:db8:ffff:ef::1]/"));
        assert!(!matches(&global, "https://[2001:db8:abcd:ef::2]/"));
        // A zone id never parses; a mapped IPv4 address and a host in
        // capitals are canonical before they become a pattern.
        assert!(super::exact_origin_remote_urls("http://[fe80::1%25en0]:7011").is_err());
        assert_eq!(
            super::exact_origin_remote_urls("HTTPS://[::FFFF:127.0.0.1]:443").unwrap(),
            vec![r"https://[\:\:ffff\:7f00\:1]".to_string()]
        );
        assert_eq!(
            super::exact_origin_remote_urls("https://Example.COM.:443").unwrap(),
            vec!["https://example.com.".to_string()]
        );
    }

    #[test]
    fn hosts_carrying_url_pattern_syntax_are_refused() {
        // The URL parser keeps these characters in a host. Tauri's URL
        // pattern reads the first three as syntax; the rest are refused too.
        for host in [
            "a(b)", "a{b}", "a+b", "a!b", "a$b", "a,b", "a;b", "a=b", "a~b",
        ] {
            let origin = format!("https://{host}.example");
            assert!(
                url::Url::parse(&origin).is_ok(),
                "{origin} must reach the host check"
            );
            assert!(
                super::exact_origin_remote_urls(&origin).is_err(),
                "{origin} must be refused"
            );
        }
        assert_eq!(
            super::exact_origin_remote_urls("https://xn--bcher-kva.example:8443").unwrap(),
            vec!["https://xn--bcher-kva.example:8443".to_string()]
        );
        assert_eq!(
            super::exact_origin_remote_urls("http://dev_box.local:8787").unwrap(),
            vec!["http://dev_box.local:8787".to_string()]
        );
    }
}
