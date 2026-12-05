//! Android's generated ACL, callback and live protected-route contract.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use chan_mobile::AccessGuard;
use chan_wireguard::config::Config as WgConfig;
use chan_wireguard::x25519::{PublicKey, StaticSecret};
use chan_wireguard::{ConnectProxy, HostRoute, ProtectedDestinations, ProxyRoute, Tunnel};
use sha2::{Digest, Sha256};
use tauri::ipc::{CallbackFn, InvokeBody};
use tauri::test::{get_ipc_response, mock_builder, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UdpSocket;

#[path = "../../common/test_support/acl.rs"]
mod acl;
#[path = "../src/cookies.rs"]
mod cookies;

macro_rules! stub_command {
    ($name:ident) => {
        #[tauri::command]
        fn $name() -> &'static str {
            stringify!($name)
        }
    };
}

stub_command!(mobile_back_to_computers);
stub_command!(gateway_csrf_token);
stub_command!(terminal_background_opacity);
stub_command!(set_terminal_background_opacity);
stub_command!(native_vocabulary);
stub_command!(open_external_url);
stub_command!(close_window_refusal);
stub_command!(request_close_window);
stub_command!(focus_library_window);
stub_command!(create_library_window);
stub_command!(open_new_window);
stub_command!(toggle_launcher_panel);
stub_command!(show_computers_for_window);
stub_command!(reconnect_devserver_for_window);
stub_command!(mobile_recover_connection);
stub_command!(reload_window);
stub_command!(abandon_devserver_for_window);
stub_command!(mobile_deliver_pending_show_card);
stub_command!(open_reverse_tunnel);
stub_command!(list_reverse_tunnels);
stub_command!(open_reverse_tunnel_view);

fn mock_android_app() -> tauri::App<tauri::test::MockRuntime> {
    mock_builder()
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            mobile_back_to_computers,
            gateway_csrf_token,
            terminal_background_opacity,
            set_terminal_background_opacity,
            native_vocabulary,
            open_external_url,
            close_window_refusal,
            request_close_window,
            focus_library_window,
            create_library_window,
            open_new_window,
            toggle_launcher_panel,
            show_computers_for_window,
            reconnect_devserver_for_window,
            mobile_recover_connection,
            reload_window,
            abandon_devserver_for_window,
            mobile_deliver_pending_show_card,
            open_reverse_tunnel,
            list_reverse_tunnels,
            open_reverse_tunnel_view,
        ])
        .build(chan_android::context::<tauri::test::MockRuntime>())
        .expect("Android generated context builds with MockRuntime")
}

#[test]
fn android_test_sources_expand_generated_context_once() {
    // A second expansion links on Linux but duplicates a global symbol on macOS.
    let macro_name = ["generate_", "context!()"].concat();
    let count = [
        include_str!("../src/lib.rs"),
        include_str!("../src/main.rs"),
        include_str!("../src/android.rs"),
        include_str!("../src/cookies.rs"),
        include_str!("../src/dispatch.rs"),
        include_str!("../src/lifecycle.rs"),
        include_str!("../src/native.rs"),
        include_str!("android_e2e_harness.rs"),
        include_str!("../../common/test_support/acl.rs"),
    ]
    .iter()
    .map(|source| source.matches(&macro_name).count())
    .sum::<usize>();
    assert_eq!(count, 1);
}

fn invoke_allowed(
    window: &tauri::WebviewWindow<tauri::test::MockRuntime>,
    url: &str,
    command: &str,
) -> bool {
    get_ipc_response(
        window,
        InvokeRequest {
            cmd: command.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: url.parse().unwrap(),
            body: InvokeBody::default(),
            headers: Default::default(),
            invoke_key: INVOKE_KEY.to_string(),
        },
    )
    .is_ok()
}

#[test]
fn android_permission_manifest_matches_shared_gateway_commands_and_handler() {
    acl::assert_manifest_parity(
        include_str!("../permissions/app.toml"),
        include_str!("../../common/src/lib.rs"),
    );
}

#[test]
fn android_spa_invoke_vocabulary_has_loopback_and_remote_grants() {
    acl::assert_spa_vocabulary(
        include_str!("../capabilities/android.json"),
        include_str!("../../common/src/lib.rs"),
    );
}

#[test]
fn android_generated_context_enforces_loopback_and_exact_remote_acl() {
    let app = mock_android_app();
    assert_eq!(app.config().identifier, "app.chan.android");
    assert_eq!(
        app.package_info().version.to_string(),
        env!("CARGO_PKG_VERSION")
    );
    acl::assert_generated_context_acl(&app, invoke_allowed);
}

#[test]
fn android_cookie_request_rechecks_epoch_before_native_write_and_completion() {
    const ORIGIN: &str = "https://tenant.private.example";
    let epoch = Arc::new(AtomicU64::new(0));
    let guard = AccessGuard::for_test_epoch(ORIGIN, Arc::clone(&epoch));
    let writer = Arc::new(tokio::sync::Mutex::new(()));
    let requests = cookies::CookieRequests::default();
    let (request, reply) = requests
        .begin(
            1,
            ORIGIN.into(),
            Some(guard.clone()),
            Arc::clone(&writer).try_lock_owned().unwrap(),
        )
        .unwrap();
    assert!(requests.current(1));

    epoch.store(1, Ordering::Release);
    assert!(
        !requests.current(1),
        "backgrounding denies the pending write"
    );
    epoch.store(2, Ordering::Release);
    assert!(guard.check(ORIGIN).is_ok(), "the route recovered");
    assert!(
        !requests.current(1),
        "recovery does not revive a request from the old epoch"
    );
    requests.finish(1, Ok(()));
    let error = request.wait(reply, Duration::from_secs(1)).unwrap_err();
    assert!(error.contains("background transition"), "{error}");
    drop(request);
    assert!(writer.try_lock_owned().is_ok());
}

#[test]
fn android_callback_url_rejects_authority_and_path_confusion() {
    assert_eq!(chan_mobile::MOBILE_REDIRECT_URI, "chan://auth/callback");
    assert_eq!(
        chan_mobile::mobile_callback_query("chan://auth/callback?code=c1&state=s1"),
        Ok("code=c1&state=s1".into()),
    );
    assert_eq!(
        chan_mobile::mobile_callback_query("chan://auth/callback?code=c1#ignored"),
        Ok("code=c1".into()),
        "fragments do not enter the callback query",
    );
    for forged in [
        "https://auth/callback?code=c1&state=s1",
        "chan:///auth/callback?code=c1&state=s1",
        "chan://evil.example/callback?code=c1&state=s1",
        "chan://user@auth/callback?code=c1&state=s1",
        "chan://auth:9000/callback?code=c1&state=s1",
        "chan://auth/callback/other?code=c1&state=s1",
        "chan://auth?code=c1&state=s1",
        "not-a-url",
    ] {
        assert!(
            chan_mobile::mobile_callback_query(forged).is_err(),
            "forged Android callback {forged:?} must fail",
        );
    }
}

#[test]
fn android_pkce_state_and_pat_label_use_shared_production_functions() {
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    let oracle = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(VERIFIER.as_bytes()));
    assert_eq!(chan_mobile::pkce_s256_challenge(VERIFIER), CHALLENGE);
    assert_eq!(chan_mobile::pkce_s256_challenge(VERIFIER), oracle);

    let nonce = "0123456789abcdef0123456789abcdef";
    assert!(chan_mobile::constant_time_state_equal(nonce, nonce));
    for forged in [
        "1123456789abcdef0123456789abcdef",
        "0123456789abcdef0123456789abcdee",
        "0123456789abcdef",
    ] {
        assert!(!chan_mobile::constant_time_state_equal(nonce, forged));
    }
    assert_eq!(
        chan_mobile::mobile_pat_label(chan_android::PAT_LABEL_PREFIX, "pixel.example"),
        "chan-android @ pixel.example",
    );
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn client_config(secret: &StaticSecret, peer: &PublicKey, endpoint: SocketAddr) -> WgConfig {
    WgConfig::parse(&format!(
        "[Interface]\nPrivateKey = {}\nAddress = 10.7.0.1/32\n\n\
         [Peer]\nPublicKey = {}\nEndpoint = {endpoint}\nAllowedIPs = 10.7.0.2/32\n",
        b64(&secret.to_bytes()),
        b64(peer.as_bytes()),
    ))
    .expect("client WireGuard config")
}

fn peer_config(secret: &StaticSecret, client: &PublicKey) -> WgConfig {
    WgConfig::parse(&format!(
        "[Interface]\nPrivateKey = {}\nAddress = 10.7.0.2/32\n\n\
         [Peer]\nPublicKey = {}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.1/32\n",
        b64(&secret.to_bytes()),
        b64(client.as_bytes()),
    ))
    .expect("peer WireGuard config")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn android_tunnel_proxy_routes_and_retirement_fail_closed() {
    let client_secret = StaticSecret::from([71u8; 32]);
    let peer_secret = StaticSecret::from([83u8; 32]);
    let client_public = PublicKey::from(&client_secret);
    let peer_public = PublicKey::from(&peer_secret);
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let endpoint = udp.local_addr().unwrap();
    let peer = Tunnel::start_on(
        peer_config(&peer_secret, &client_public),
        udp,
        "127.0.0.1:9".parse().unwrap(),
    )
    .expect("peer tunnel");
    let mut listener = peer.listen(8080).expect("peer HTTP listener");
    let peer_task = tokio::spawn(async move {
        while let Ok(mut stream) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                    match stream.read(&mut byte).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => request.push(byte[0]),
                    }
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\nandroid-wg-ok")
                    .await;
            });
        }
    });
    let client = Tunnel::start(client_config(&client_secret, &peer_public, endpoint))
        .expect("client tunnel");
    let proxy = Arc::new(
        ConnectProxy::bind_routed_with_loopback_bypass(
            Vec::new(),
            SocketAddr::from(([127, 0, 0, 1], 0)),
        )
        .await
        .expect("local CONNECT proxy"),
    );
    let protected = ProtectedDestinations {
        hosts: vec!["*.p1.wg-e2e.invalid".into()],
        networks: Vec::new(),
    };
    proxy
        .replace_protected_routes(
            vec![(
                "gw/android".into(),
                ProxyRoute {
                    tunnel: client.clone(),
                    hosts: vec![HostRoute {
                        name: "alice.p1.wg-e2e.invalid".into(),
                        addresses: vec![IpAddr::V4(Ipv4Addr::new(10, 7, 0, 2))],
                    }],
                },
            )],
            protected.clone(),
        )
        .unwrap()
        .wait()
        .await;
    let http = reqwest::Client::builder()
        .proxy(reqwest::Proxy::http(format!("http://{}", proxy.local_addr())).unwrap())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let live = http
        .get("http://alice.p1.wg-e2e.invalid:8080/ping")
        .send()
        .await
        .expect("protected request through live peer");
    assert_eq!(live.status(), reqwest::StatusCode::OK);
    assert_eq!(live.text().await.unwrap(), "android-wg-ok");
    let unrouted = http
        .get("http://unrouted.p1.wg-e2e.invalid:8080/ping")
        .send()
        .await
        .expect("protected refusal response");
    assert_eq!(unrouted.status(), reqwest::StatusCode::BAD_GATEWAY);
    proxy
        .replace_protected_routes(Vec::new(), protected)
        .unwrap()
        .wait()
        .await;
    let retired = http
        .get("http://alice.p1.wg-e2e.invalid:8080/ping")
        .send()
        .await
        .expect("retired route refusal response");
    assert_eq!(retired.status(), reqwest::StatusCode::BAD_GATEWAY);
    peer_task.abort();
}
