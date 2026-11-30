//! iOS-generated ACL context tests for the shared mobile capability logic.

use std::collections::HashSet;

pub(crate) use chan_mobile::runtime_capability::*;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use crate::test_support::{invoke_from, mock_ios_app, window_at};
    use tauri::utils::acl::capability::CapabilityFile;

    const EXACT_ORIGIN: &str = "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app";
    const GATEWAY_PAGE: &str =
        "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app/api/notes-1a2b3c/index.html";
    const SIBLING_PAGE: &str = "https://bob--1a2b3c4d5e6f.p1.proxy.chan.app/";
    const LOOPBACK_PAGE: &str = "http://127.0.0.1:8471/";

    #[test]
    fn host_test_sources_expand_generated_context_once() {
        // macOS embeds a global Info.plist symbol per expansion. Linux links
        // duplicates without that symbol, so keep this source-level pin.
        let macro_name = ["generate_", "context!()"].concat();
        let count = [
            include_str!("runtime_capability.rs"),
            include_str!("test_support.rs"),
        ]
        .iter()
        .map(|source| source.matches(&macro_name).count())
        .sum::<usize>();
        assert_eq!(count, 1);
    }

    #[test]
    fn remote_urls_reject_wildcards_paths_queries_and_userinfo() {
        assert_eq!(
            exact_origin_remote_urls(EXACT_ORIGIN).unwrap(),
            vec![EXACT_ORIGIN.to_string()]
        );
        assert_eq!(
            exact_origin_remote_urls("https://alice--0a1b2c3d4e5f.p1.proxy.chan.app:443").unwrap(),
            vec![EXACT_ORIGIN.to_string()],
            "effective default ports canonicalize"
        );
        assert_eq!(
            exact_origin_remote_urls("http://127.0.0.1:7002").unwrap(),
            vec!["http://127.0.0.1:7002".to_string()],
        );
        for invalid in [
            "ftp://alice--0a1b2c3d4e5f.p1.proxy.chan.app",
            "not a url",
            "https://*.p1.proxy.chan.app",
            "https://user@alice--0a1b2c3d4e5f.p1.proxy.chan.app",
            "https://user:pass@alice--0a1b2c3d4e5f.p1.proxy.chan.app",
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app/path",
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app/?q=1",
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app/#fragment",
        ] {
            assert!(
                exact_origin_remote_urls(invalid).is_err(),
                "{invalid} must be rejected"
            );
        }
    }

    #[test]
    fn exact_origin_capability_json_parses_and_targets_main() {
        let json = exact_origin_capability_json(EXACT_ORIGIN).unwrap();
        json.parse::<CapabilityFile>()
            .expect("minted JSON parses as a CapabilityFile");

        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(parsed["windows"], serde_json::json!(["main"]));
        assert_eq!(parsed["remote"]["urls"], serde_json::json!([EXACT_ORIGIN]),);
        let perms = parsed["permissions"].as_array().expect("permissions array");
        let names: Vec<&str> = perms
            .iter()
            .map(|entry| entry.as_str().expect("unscoped string permission"))
            .collect();
        assert_eq!(
            names,
            vec![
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
            ]
        );
    }

    #[test]
    fn gateway_window_commands_match_exact_origin_grant_app_toml_and_invoke_handler() {
        let json = exact_origin_capability_json(EXACT_ORIGIN).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        let mut granted_cmds: Vec<String> = parsed["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .filter_map(|perm| perm.strip_prefix("allow-"))
            .map(|cmd| cmd.replace('-', "_"))
            .collect();
        granted_cmds.sort();

        let mut advertised: Vec<String> = GATEWAY_WINDOW_COMMANDS
            .iter()
            .map(|c| (*c).to_string())
            .collect();
        advertised.sort();
        assert_eq!(granted_cmds, advertised);

        let app_toml: toml::Value =
            toml::from_str(include_str!("../permissions/app.toml")).expect("valid app.toml");
        let perms = app_toml["permission"].as_array().expect("permission array");
        let mut allowed_in_toml = HashSet::new();
        for perm in perms {
            if let Some(cmds) = perm
                .get("commands")
                .and_then(|c| c.get("allow"))
                .and_then(|a| a.as_array())
            {
                for cmd in cmds {
                    allowed_in_toml.insert(cmd.as_str().unwrap().to_string());
                }
            }
        }
        for cmd in GATEWAY_WINDOW_COMMANDS
            .iter()
            .copied()
            .chain(std::iter::once("mobile_deliver_pending_show_card"))
        {
            assert!(
                allowed_in_toml.contains(cmd),
                "{cmd} missing from permissions/app.toml"
            );
        }

        let lib_rs = include_str!("../../common/src/lib.rs");
        let handler = lib_rs
            .split_once("pub(crate) fn app_invoke_handler(")
            .expect("app_invoke_handler exists")
            .1
            .split_once("\n}\n")
            .expect("app_invoke_handler ends")
            .0;
        for cmd in GATEWAY_WINDOW_COMMANDS
            .iter()
            .copied()
            .chain(std::iter::once("mobile_deliver_pending_show_card"))
        {
            assert!(
                handler.contains(cmd),
                "{cmd} missing from app_invoke_handler()"
            );
        }
    }

    #[test]
    fn mint_exact_origin_grant_resolves_deduplicates_and_enforces_acl() {
        let app = mock_ios_app();
        let main = window_at(&app, "main", LOOPBACK_PAGE);
        let other = window_at(&app, "other", GATEWAY_PAGE);

        // Static ios.json allows loopback launcher commands on main, including
        // toggle_launcher_panel, native_vocabulary, and card delivery, while
        // keeping remote-only and gateway CSRF commands off loopback.
        for allowed in [
            "mobile_back_to_computers",
            "terminal_background_opacity",
            "set_terminal_background_opacity",
            "toggle_launcher_panel",
            "native_vocabulary",
            "mobile_deliver_pending_show_card",
        ] {
            assert!(
                invoke_from(&main, LOOPBACK_PAGE, allowed).is_ok(),
                "loopback origin must permit {allowed}"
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
                invoke_from(&main, LOOPBACK_PAGE, denied).is_err(),
                "loopback origin must not hold {denied}"
            );
        }

        // Before minting, main on the gateway origin is denied all IPC commands.
        for cmd in GATEWAY_WINDOW_COMMANDS {
            assert!(
                invoke_from(&main, GATEWAY_PAGE, cmd).is_err(),
                "unminted remote origin must deny {cmd}"
            );
        }

        assert_eq!(
            mint_exact_origin_grant(&app, EXACT_ORIGIN),
            Ok(true),
            "first mint installs the exact-origin capability"
        );
        assert_eq!(
            mint_exact_origin_grant(&app, EXACT_ORIGIN),
            Ok(false),
            "repeat mint for the same canonical origin deduplicates"
        );
        assert_eq!(
            mint_exact_origin_grant(&app, "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app:443"),
            Ok(false),
            "canonicalized equivalent origin also deduplicates"
        );

        // Already-open main gains every GATEWAY_WINDOW_COMMANDS entry on the
        // minted exact origin, while loopback-only card delivery stays denied.
        for cmd in GATEWAY_WINDOW_COMMANDS {
            assert!(
                invoke_from(&main, GATEWAY_PAGE, cmd).is_ok(),
                "minted exact origin must permit {cmd}"
            );
        }
        assert!(
            invoke_from(&main, GATEWAY_PAGE, "mobile_deliver_pending_show_card").is_err(),
            "remote origin must never hold loopback-only card delivery"
        );

        // Sibling origin and non-main labels stay denied for every command.
        for cmd in GATEWAY_WINDOW_COMMANDS {
            assert!(
                invoke_from(&main, SIBLING_PAGE, cmd).is_err(),
                "sibling gateway tenant origin must stay denied for {cmd}"
            );
            assert!(
                invoke_from(&other, GATEWAY_PAGE, cmd).is_err(),
                "non-main window label must stay denied for {cmd}"
            );
        }
    }
}
