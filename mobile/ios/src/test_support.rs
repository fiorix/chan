//! Mock-runtime context and IPC helpers using this platform crate's ACL.

use tauri::ipc::{CallbackFn, InvokeBody};
use tauri::test::{get_ipc_response, mock_builder, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tauri::{WebviewUrl, WebviewWindowBuilder};

const EXACT_ORIGIN: &str = "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app";
const GATEWAY_PAGE: &str =
    "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app/api/notes-1a2b3c/index.html";
const SIBLING_PAGE: &str = "https://bob--1a2b3c4d5e6f.p1.proxy.chan.app/";
const LOOPBACK_PAGE: &str = "http://127.0.0.1:8471/";

#[tauri::command]
fn mobile_back_to_computers() -> &'static str {
    "stub-back"
}

#[tauri::command]
fn gateway_csrf_token() -> &'static str {
    "stub-csrf"
}

#[tauri::command]
fn terminal_background_opacity() -> &'static str {
    "stub-opacity"
}

#[tauri::command]
fn set_terminal_background_opacity() -> &'static str {
    "stub-set-opacity"
}

#[tauri::command]
fn native_vocabulary() -> &'static str {
    "stub-vocab"
}

#[tauri::command]
fn open_external_url() -> &'static str {
    "stub-external-url"
}

#[tauri::command]
fn close_window_refusal() -> &'static str {
    "stub-close-refusal"
}

#[tauri::command]
fn request_close_window() -> &'static str {
    "stub-close"
}

#[tauri::command]
fn focus_library_window() -> &'static str {
    "stub-focus"
}

#[tauri::command]
fn create_library_window() -> &'static str {
    "stub-create"
}

#[tauri::command]
fn open_new_window() -> &'static str {
    "stub-new-window"
}

#[tauri::command]
fn toggle_launcher_panel() -> &'static str {
    "stub-toggle"
}

#[tauri::command]
fn show_computers_for_window() -> &'static str {
    "stub-computers"
}

#[tauri::command]
fn reconnect_devserver_for_window() -> &'static str {
    "stub-reconnect"
}

#[tauri::command]
fn mobile_recover_connection() -> &'static str {
    "stub-recover"
}

#[tauri::command]
fn reload_window() -> &'static str {
    "stub-reload"
}

#[tauri::command]
fn abandon_devserver_for_window() -> &'static str {
    "stub-abandon"
}

#[tauri::command]
fn mobile_deliver_pending_show_card() -> &'static str {
    "stub-deliver-card"
}

#[tauri::command]
fn open_reverse_tunnel() -> &'static str {
    "stub-open-tunnel"
}

#[tauri::command]
fn list_reverse_tunnels() -> &'static str {
    "stub-list-tunnels"
}

#[tauri::command]
fn open_reverse_tunnel_view() -> &'static str {
    "stub-tunnel-view"
}

pub fn mock_app_with_context_and_handler<F>(handler: F) -> tauri::App<tauri::test::MockRuntime>
where
    F: Fn(tauri::ipc::Invoke<tauri::test::MockRuntime>) -> bool + Send + Sync + 'static,
{
    mock_builder()
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(handler)
        .build(tauri::generate_context!())
        .expect("mock app builds from the real chan-ios context")
}

pub fn mock_app_with_context() -> tauri::App<tauri::test::MockRuntime> {
    mock_app_with_context_and_handler(|_| false)
}

pub fn mock_ios_app() -> tauri::App<tauri::test::MockRuntime> {
    mock_app_with_context_and_handler(tauri::generate_handler![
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
}

pub fn window_at(
    app: &tauri::App<tauri::test::MockRuntime>,
    label: &str,
    url: &str,
) -> tauri::WebviewWindow<tauri::test::MockRuntime> {
    WebviewWindowBuilder::new(app, label, WebviewUrl::External(url.parse().unwrap()))
        .build()
        .expect("mock webview window")
}

pub fn invoke_from(
    webview: &tauri::WebviewWindow<tauri::test::MockRuntime>,
    url: &str,
    cmd: &str,
) -> Result<String, serde_json::Value> {
    get_ipc_response(
        webview,
        InvokeRequest {
            cmd: cmd.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: url.parse().unwrap(),
            body: InvokeBody::default(),
            headers: Default::default(),
            invoke_key: INVOKE_KEY.to_string(),
        },
    )
    .map(|body| body.deserialize::<String>().expect("string response"))
}
