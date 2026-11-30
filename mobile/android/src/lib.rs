//! Android's Tauri application context and native entry point.

#[cfg(target_os = "android")]
mod android;
#[cfg(any(target_os = "android", test))]
mod cookies;
#[cfg(any(target_os = "android", test))]
mod dispatch;
#[cfg(any(target_os = "android", test))]
mod lifecycle;
#[cfg(target_os = "android")]
mod native;

/// Commit identity stamped by the build script, or `unknown` outside a checkout.
pub const BUILD_ID: &str = env!("CHAN_ANDROID_BUILD_ID");

/// Prefix used for Android gateway personal access token labels.
pub const PAT_LABEL_PREFIX: &str = "chan-android";

/// Platform-owned context, including the single-webview capability manifest.
pub fn context<R: tauri::Runtime>() -> tauri::Context<R> {
    tauri::generate_context!()
}

/// Start the Android event loop.
#[cfg(target_os = "android")]
#[tauri::mobile_entry_point]
pub fn run() {
    let native = native::Native::new().expect("Android application storage is unavailable");
    chan_mobile::run(context(), move |app| {
        android::AndroidPlatform::install(app, native)
    });
}
