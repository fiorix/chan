//! Android's native library owns the device entry point.

fn main() {
    #[cfg(target_os = "android")]
    chan_android::run();
}
