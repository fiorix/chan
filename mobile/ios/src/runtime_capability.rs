//! iOS-generated ACL context tests for the shared mobile capability logic.

pub(crate) use chan_mobile::runtime_capability::*;

#[cfg(test)]
#[path = "../../common/test_support/acl.rs"]
mod acl_assertions;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use crate::test_support::{invoke_from, mock_ios_app};
    use tauri::utils::acl::capability::CapabilityFile;

    const EXACT_ORIGIN: &str = "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app";

    #[test]
    fn host_test_sources_expand_generated_context_once() {
        // macOS embeds a global Info.plist symbol per expansion. Linux links
        // duplicates without that symbol, so keep this source-level pin.
        let macro_name = ["generate_", "context!()"].concat();
        let count = [
            include_str!("lib.rs"),
            include_str!("main.rs"),
            include_str!("webview_proxy.rs"),
            include_str!("runtime_capability.rs"),
            include_str!("test_support.rs"),
            include_str!("../../common/test_support/acl.rs"),
        ]
        .iter()
        .map(|source| source.matches(&macro_name).count())
        .sum::<usize>();
        assert_eq!(count, 1);
    }

    #[test]
    fn ios_boot_keeps_webview_gesture_on_live_scene_windows() {
        const IOS_RS: &str = include_str!("ios.rs");
        for required in [
            "with_webview",
            "gestureRecognizer:shouldRecognizeSimultaneouslyWithGestureRecognizer:",
        ] {
            assert!(IOS_RS.contains(required), "ios.rs must contain {required}");
        }
        assert!(
            !IOS_RS.contains("[&*app, windows]"),
            "iOS must enumerate scene windows rather than legacy UIApplication.windows"
        );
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
            ]
        );
    }

    #[test]
    fn gateway_window_commands_match_exact_origin_grant_app_toml_and_invoke_handler() {
        super::acl_assertions::assert_manifest_parity(
            include_str!("../permissions/app.toml"),
            include_str!("../../common/src/lib.rs"),
        );
    }

    #[test]
    fn mobile_spa_invoke_vocabulary_has_loopback_and_remote_grants() {
        super::acl_assertions::assert_spa_vocabulary(
            include_str!("../capabilities/ios.json"),
            include_str!("../../common/src/lib.rs"),
        );
    }

    #[test]
    fn mint_exact_origin_grant_resolves_deduplicates_and_enforces_acl() {
        let app = mock_ios_app();
        assert_eq!(app.config().identifier, "app.chan.ios");
        assert_eq!(
            app.package_info().version.to_string(),
            env!("CARGO_PKG_VERSION")
        );
        super::acl_assertions::assert_generated_context_acl(&app, |window, url, command| {
            invoke_from(window, url, command).is_ok()
        });
    }
}
