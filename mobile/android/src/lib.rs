//! Android's Tauri application context and native entry point.

/// Commit identity stamped by the build script, or `unknown` outside a checkout.
pub const BUILD_ID: &str = env!("CHAN_ANDROID_BUILD_ID");

/// Platform-owned context, including the single-webview capability manifest.
pub fn context() -> tauri::Context<tauri::Wry> {
    tauri::generate_context!()
}

/// Start the Android event loop.
#[cfg(target_os = "android")]
#[tauri::mobile_entry_point]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .run(context())
        .expect("Android application event loop failed");
}
