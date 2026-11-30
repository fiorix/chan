//! Pure version check for the iOS WebView CONNECT proxy capability.

/// Refuse protected browsing on iOS versions without WebView proxy support.
pub fn require_supported_version(major: isize) -> Result<(), String> {
    if major < 17 {
        return Err("WireGuard requires iOS 17 or later for WebView proxy support".into());
    }
    Ok(())
}
