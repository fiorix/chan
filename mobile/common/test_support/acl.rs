//! Assertions shared by the iOS and Android platform test crates.
//!
//! The caller builds MockRuntime from its own `generate_context!()` so this
//! helper checks the real platform capability and permission manifests.

use std::collections::HashSet;

use tauri::utils::acl::capability::CapabilityFile;
use tauri::{App, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use chan_mobile::runtime_capability::{
    exact_origin_capability_json, mint_exact_origin_grant, GATEWAY_WINDOW_COMMANDS,
};

const EXACT_ORIGIN: &str = "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app";
const GATEWAY_PAGE: &str =
    "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app/api/notes-1a2b3c/index.html";
const SIBLING_PAGE: &str = "https://bob--1a2b3c4d5e6f.p1.proxy.chan.app/";
const LOOPBACK_PAGE: &str = "http://127.0.0.1:8471/";

/// Pin the minted grant, platform permission manifest and shared invoke table
/// to the same exact native command vocabulary.
pub fn assert_manifest_parity(app_toml: &str, handler_source: &str) {
    let json = exact_origin_capability_json(EXACT_ORIGIN).unwrap();
    json.parse::<CapabilityFile>()
        .expect("minted capability parses");
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    let mut granted = parsed["permissions"]
        .as_array()
        .expect("minted permission list")
        .iter()
        .filter_map(|value| value.as_str())
        .filter_map(|name| name.strip_prefix("allow-"))
        .map(|name| name.replace('-', "_"))
        .collect::<Vec<_>>();
    granted.sort();
    let mut advertised = GATEWAY_WINDOW_COMMANDS
        .iter()
        .map(|name| (*name).to_string())
        .collect::<Vec<_>>();
    advertised.sort();
    assert_eq!(
        granted, advertised,
        "minted grant must advertise every native command"
    );

    let app_toml: toml::Value = toml::from_str(app_toml).expect("valid platform app.toml");
    let entries = app_toml["permission"].as_array().expect("permission array");
    let mut manifest_commands = Vec::new();
    for entry in entries {
        if let Some(allowed) = entry
            .get("commands")
            .and_then(|commands| commands.get("allow"))
            .and_then(toml::Value::as_array)
        {
            manifest_commands.extend(
                allowed
                    .iter()
                    .map(|command| command.as_str().expect("permission command").to_string()),
            );
        }
    }
    manifest_commands.sort();
    let mut expected = advertised;
    expected.push("mobile_deliver_pending_show_card".to_string());
    expected.sort();
    assert_eq!(
        manifest_commands, expected,
        "platform app.toml command parity"
    );

    let handler = handler_source
        .split_once("fn app_invoke_handler(")
        .expect("shared invoke handler exists")
        .1
        .split_once("tauri::generate_handler![")
        .expect("shared handler list exists")
        .1
        .split_once(']')
        .expect("shared handler list ends")
        .0;
    let actual = handler
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("//"))
        .map(|line| {
            line.trim_end_matches(',')
                .rsplit("::")
                .next()
                .unwrap()
                .to_string()
        })
        .collect::<HashSet<_>>();
    let expected = expected.into_iter().collect::<HashSet<_>>();
    assert_eq!(actual, expected, "shared invoke handler command parity");
}

/// Exercise the platform's generated ACL with a real MockRuntime app, both
/// before and after minting the exact-origin remote grant.
pub fn assert_generated_context_acl(
    app: &App<tauri::test::MockRuntime>,
    invoke_allowed: impl Fn(&WebviewWindow<tauri::test::MockRuntime>, &str, &str) -> bool,
) {
    let main = WebviewWindowBuilder::new(
        app,
        "main",
        WebviewUrl::External(LOOPBACK_PAGE.parse().unwrap()),
    )
    .build()
    .unwrap();
    let other = WebviewWindowBuilder::new(
        app,
        "other",
        WebviewUrl::External(GATEWAY_PAGE.parse().unwrap()),
    )
    .build()
    .unwrap();
    for allowed in [
        "mobile_back_to_computers",
        "terminal_background_opacity",
        "set_terminal_background_opacity",
        "toggle_launcher_panel",
        "native_vocabulary",
        "mobile_deliver_pending_show_card",
    ] {
        assert!(
            invoke_allowed(&main, LOOPBACK_PAGE, allowed),
            "launcher must allow {allowed}"
        );
    }
    for denied in [
        "gateway_csrf_token",
        "close_window_refusal",
        "request_close_window",
        "focus_library_window",
        "create_library_window",
        "open_new_window",
        "show_computers_for_window",
        "reconnect_devserver_for_window",
        "abandon_devserver_for_window",
    ] {
        assert!(
            !invoke_allowed(&main, LOOPBACK_PAGE, denied),
            "launcher must deny {denied}"
        );
    }
    for command in GATEWAY_WINDOW_COMMANDS {
        assert!(
            !invoke_allowed(&main, GATEWAY_PAGE, command),
            "unminted origin must deny {command}"
        );
    }
    assert_eq!(mint_exact_origin_grant(app, EXACT_ORIGIN), Ok(true));
    assert_eq!(mint_exact_origin_grant(app, EXACT_ORIGIN), Ok(false));
    assert_eq!(
        mint_exact_origin_grant(app, "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app:443"),
        Ok(false),
    );
    for command in GATEWAY_WINDOW_COMMANDS {
        assert!(
            invoke_allowed(&main, GATEWAY_PAGE, command),
            "minted origin must allow {command}"
        );
        assert!(
            !invoke_allowed(&main, SIBLING_PAGE, command),
            "sibling must deny {command}"
        );
        assert!(
            !invoke_allowed(&other, GATEWAY_PAGE, command),
            "non-main must deny {command}"
        );
    }
    assert!(
        !invoke_allowed(&main, GATEWAY_PAGE, "mobile_deliver_pending_show_card"),
        "remote origin must not receive loopback-only card delivery",
    );
}
