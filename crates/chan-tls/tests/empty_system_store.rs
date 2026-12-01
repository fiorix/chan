//! The real loader under an empty system store. `SSL_CERT_FILE` naming an empty file makes rustls-native-certs read that file instead of the platform's bundle, which is how a machine without ca-certificates looks.
//! iOS, macOS and Windows use the platform verifier; Android uses fixed system directories.
#![cfg(not(any(
    target_os = "ios",
    target_os = "macos",
    target_os = "windows",
    target_os = "android"
)))]

#[test]
fn an_empty_system_store_still_builds_the_trust_decision() {
    let empty =
        std::env::temp_dir().join(format!("chan-tls-empty-store-{}.pem", std::process::id()));
    std::fs::write(&empty, b"").unwrap();
    // The only test in this binary, so nothing else reads the environment
    // while it changes.
    std::env::set_var("SSL_CERT_FILE", &empty);
    std::env::remove_var("SSL_CERT_DIR");
    let config = chan_tls::client_config();
    let _ = std::fs::remove_file(&empty);
    let config = config.expect("the bundled roots are the floor under an empty store");
    assert!(config.alpn_protocols.is_empty());
}
