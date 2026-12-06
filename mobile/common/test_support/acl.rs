//! Assertions shared by the iOS and Android platform test crates.
//!
//! The caller builds MockRuntime from its own generated context so this
//! helper checks the real platform capability and permission manifests.

use std::collections::{BTreeSet, HashSet};

use tauri::utils::acl::capability::CapabilityFile;
use tauri::{App, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use chan_mobile::runtime_capability::{
    exact_origin_capability_json, launcher_capability_json, mint_exact_origin_grant,
    mint_launcher_origin_grant, GATEWAY_WINDOW_COMMANDS, LAUNCHER_PERMISSIONS,
};

const EXACT_ORIGIN: &str = "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app";
const GATEWAY_PAGE: &str =
    "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app/api/notes-1a2b3c/index.html";
const SIBLING_PAGE: &str = "https://bob--1a2b3c4d5e6f.p1.proxy.chan.app/";
const LOOPBACK_PAGE: &str = "http://127.0.0.1:8471/";
const LAUNCHER_ADDR: &str = "127.0.0.1:8471";
const OTHER_LOOPBACK_PAGES: &[&str] = &["http://127.0.0.1:8472/", "http://localhost:8471/"];
/// The app's own local origin on a host's MockRuntime (`tauri://localhost`;
/// on a phone `http://tauri.localhost` for Android).
const LOCAL_PAGE: &str = "tauri://localhost/";
const IPV6_ORIGIN: &str = "http://[::1]:7011";
const IPV6_PAGE: &str = "http://[::1]:7011/notes/index.html?w=1";

const WORKSPACE_APP_DESKTOP_TS: &str =
    include_str!("../../../web/packages/workspace-app/src/api/desktop.ts");
const WORKSPACE_APP_EXTERNAL_LINKS_TS: &str =
    include_str!("../../../web/packages/workspace-app/src/editor/external_links.ts");

// These SPA calls have desktop-specific implementations. Every other app
// command in the shipped sources must reach the shared mobile handler.
const DESKTOP_ONLY_COMMANDS: &[&str] = &[
    "answer_window_close",
    "append_generated_download",
    "begin_generated_download",
    "cancel_generated_download",
    "cancel_native_transfer",
    "download_file_native",
    "dropped_files",
    "finish_generated_download",
    "hide_window_from_close_confirm",
    "native_terminal_state",
    "native_transfer_status",
    "open_devtools",
    "prepare_window_close",
    "read_clipboard_html",
    "read_clipboard_image",
    "read_clipboard_text",
    "read_dropped_file",
    "read_dropped_paths",
    "read_primary_selection",
    "set_titlebar_tabs",
    "set_titlebar_tabs_preference",
    "titlebar_chrome",
    "titlebar_menu_popup",
    "titlebar_tabs_preference",
    "titlebar_window_control",
    "upload_files_native",
    "write_clipboard_html",
    "write_clipboard_image",
    "write_clipboard_text",
    "write_primary_selection",
];

fn handler_commands(source: &str) -> HashSet<String> {
    source
        .split_once("fn app_invoke_handler(")
        .expect("shared invoke handler exists")
        .1
        .split_once("tauri::generate_handler![")
        .expect("shared handler list exists")
        .1
        .split_once(']')
        .expect("shared handler list ends")
        .0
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
        .collect()
}

fn spa_invoke_commands(source: &str) -> Vec<String> {
    let mut commands = Vec::new();
    for (index, _) in source.match_indices("tauriInvoke") {
        let rest = &source[index + "tauriInvoke".len()..];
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
        let Some(end) = quoted.find('"') else {
            continue;
        };
        commands.push(quoted[..end].to_string());
    }
    commands
}

fn direct_invoke_commands(source: &str) -> Vec<String> {
    source
        .match_indices("invoke(\"")
        .map(|(index, _)| {
            let quoted = &source[index + "invoke(\"".len()..];
            let end = quoted.find('"').expect("invoke literal closes");
            quoted[..end].to_string()
        })
        .collect()
}

/// Walk the shipped SPA call sites against a platform's loopback capability
/// and the shared exact-origin grant, with explicit desktop-only exceptions.
pub fn assert_spa_vocabulary(capability_json: &str, handler_source: &str) {
    let mut vocabulary: BTreeSet<String> = spa_invoke_commands(WORKSPACE_APP_DESKTOP_TS)
        .into_iter()
        .collect();
    vocabulary.extend(direct_invoke_commands(WORKSPACE_APP_EXTERNAL_LINKS_TS));
    for expected in ["mobile_back_to_computers", "download_file_native"] {
        assert!(vocabulary.contains(expected), "SPA parser lost {expected}");
    }
    assert!(
        vocabulary.contains("plugin:opener|open_url") || vocabulary.contains("open_external_url"),
        "SPA parser lost the external-link invoke",
    );

    let static_grants: serde_json::Value =
        serde_json::from_str(capability_json).expect("platform capability parses");
    assert!(
        static_grants.get("remote").is_none(),
        "the static capability names no remote origin: the launcher's is granted at run time"
    );
    assert_eq!(
        static_grants.get("local"),
        Some(&serde_json::Value::Bool(false)),
        "the static capability grants nothing to the app's own origin"
    );
    let mut listed: Vec<&str> = static_grants["permissions"]
        .as_array()
        .expect("platform capability permissions")
        .iter()
        .map(|entry| entry.as_str().expect("static permission name"))
        .collect();
    let mut launcher = LAUNCHER_PERMISSIONS.to_vec();
    listed.sort_unstable();
    launcher.sort_unstable();
    assert_eq!(
        listed, launcher,
        "the static capability lists the launcher's permissions"
    );
    let static_grants: HashSet<&str> = static_grants["permissions"]
        .as_array()
        .expect("platform capability permissions")
        .iter()
        .map(|entry| entry.as_str().expect("static permission name"))
        .collect();
    let minted = exact_origin_capability_json(EXACT_ORIGIN).unwrap();
    let minted: serde_json::Value = serde_json::from_str(&minted).unwrap();
    let launcher: serde_json::Value =
        serde_json::from_str(&launcher_capability_json(LAUNCHER_ADDR.parse().unwrap()).unwrap())
            .unwrap();
    for (name, capability) in [("exact-origin", &minted), ("launcher", &launcher)] {
        assert_eq!(
            capability["local"],
            serde_json::Value::Bool(false),
            "the {name} capability grants nothing to the app's own origin"
        );
    }
    let remote_grants: HashSet<&str> = minted["permissions"]
        .as_array()
        .expect("remote capability permissions")
        .iter()
        .map(|entry| entry.as_str().expect("remote permission name"))
        .collect();
    let registered = handler_commands(handler_source);

    for command in &vocabulary {
        if DESKTOP_ONLY_COMMANDS.contains(&command.as_str())
            || command == "plugin:window|set_fullscreen"
        {
            continue;
        }
        if command == "plugin:opener|open_url" {
            assert!(static_grants.contains("opener:allow-open-url"));
            assert!(remote_grants.contains("opener:allow-open-url"));
            continue;
        }
        assert!(
            GATEWAY_WINDOW_COMMANDS.contains(&command.as_str()),
            "SPA invokes {command} without a mobile grant or named desktop-only exception",
        );
        assert!(
            registered.contains(command),
            "mobile handler omits {command}"
        );
        let permission = format!("allow-{}", command.replace('_', "-"));
        assert!(
            remote_grants.contains(permission.as_str()),
            "remote grant omits {command}"
        );
    }

    for command in [
        "mobile_back_to_computers",
        "terminal_background_opacity",
        "set_terminal_background_opacity",
        "toggle_launcher_panel",
        "native_vocabulary",
        "open_external_url",
        "mobile_deliver_pending_show_card",
    ] {
        let permission = format!("allow-{}", command.replace('_', "-"));
        assert!(
            static_grants.contains(permission.as_str()),
            "loopback grant omits {command}",
        );
    }
}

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

    let actual = handler_commands(handler_source);
    let expected = expected.into_iter().collect::<HashSet<_>>();
    assert_eq!(actual, expected, "shared invoke handler command parity");
}

/// Exercise the platform's generated ACL with a real MockRuntime app, both
/// before and after minting the exact-origin remote grant.
/// Run once per test process: the mint registry is global to the process.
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
        WebviewUrl::External(LOOPBACK_PAGE.parse().unwrap()),
    )
    .build()
    .unwrap();
    let launcher_commands = [
        "mobile_back_to_computers",
        "terminal_background_opacity",
        "set_terminal_background_opacity",
        "toggle_launcher_panel",
        "native_vocabulary",
        "open_external_url",
        "mobile_deliver_pending_show_card",
    ];
    // No loopback page holds the launcher's commands until its exact origin
    // is granted, and then no other loopback port or localhost does.
    for command in launcher_commands {
        assert!(
            !invoke_allowed(&main, LOOPBACK_PAGE, command),
            "an ungranted loopback page must be denied {command}"
        );
        assert!(
            !invoke_allowed(&main, LOCAL_PAGE, command),
            "the app's own origin must be denied {command}"
        );
    }
    assert_eq!(
        mint_launcher_origin_grant(app, LAUNCHER_ADDR.parse().unwrap()),
        Ok(true)
    );
    for allowed in launcher_commands {
        assert!(
            invoke_allowed(&main, LOOPBACK_PAGE, allowed),
            "launcher must allow {allowed}"
        );
        for other_page in OTHER_LOOPBACK_PAGES {
            assert!(
                !invoke_allowed(&main, other_page, allowed),
                "{other_page} must be denied {allowed}"
            );
        }
        assert!(
            !invoke_allowed(&other, LOOPBACK_PAGE, allowed),
            "non-main loopback window must deny {allowed}"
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
        "open_reverse_tunnel",
        "list_reverse_tunnels",
        "open_reverse_tunnel_view",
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

    // A direct devserver on this device at an IPv6 literal earns a grant too.
    for command in GATEWAY_WINDOW_COMMANDS {
        assert!(
            !invoke_allowed(&main, IPV6_PAGE, command),
            "unminted IPv6 origin must deny {command}"
        );
    }
    assert_eq!(mint_exact_origin_grant(app, IPV6_ORIGIN), Ok(true));
    assert_eq!(
        mint_exact_origin_grant(app, "http://[0:0::1]:7011"),
        Ok(false),
        "the canonical origin is the once-per-process key"
    );
    for command in GATEWAY_WINDOW_COMMANDS {
        assert!(
            invoke_allowed(&main, IPV6_PAGE, command),
            "minted IPv6 origin must allow {command}"
        );
        for other_page in ["http://[::1]:7012/", "http://[::2]:7011/"] {
            assert!(
                !invoke_allowed(&main, other_page, command),
                "{other_page} must deny {command}"
            );
        }
    }
    // With every grant minted, the app's own origin still holds none.
    for command in launcher_commands.iter().chain(GATEWAY_WINDOW_COMMANDS) {
        assert!(
            !invoke_allowed(&main, LOCAL_PAGE, command),
            "the app's own origin must be denied {command}"
        );
    }
}
