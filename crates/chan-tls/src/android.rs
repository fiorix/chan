//! Android's system-only trust store, with the platform's removal markers.

use std::fs;
use std::io;
use std::path::Path;

use rustls::pki_types::{pem::PemObject, CertificateDer};
use rustls::RootCertStore;
use rustls_native_certs::{CertificateResult, Error, ErrorKind};

#[cfg(target_os = "android")]
pub(super) fn load_native_certs() -> CertificateResult {
    load(
        Path::new("/apex/com.android.conscrypt/cacerts"),
        Path::new("/system/etc/security/cacerts"),
        Path::new("/data/misc/user/0/cacerts-removed"),
    )
}

fn load(apex: &Path, legacy: &Path, removed: &Path) -> CertificateResult {
    let mut result = CertificateResult::default();
    // An empty APEX store is not active; do not merge an active one with
    // the older partition's roots, which may have since been withdrawn.
    let directory = match fs::read_dir(apex) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                apex
            } else {
                legacy
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => legacy,
        Err(error) => {
            io_error(&mut result, apex, error);
            return result;
        }
    };
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            io_error(&mut result, directory, error);
            return result;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                io_error(&mut result, directory, error);
                continue;
            }
        };
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_file() => {}
            Ok(_) => continue,
            Err(error) => {
                io_error(&mut result, &path, error);
                continue;
            }
        }
        // Network Security Config removes system roots by filename. Never
        // accept a root if its removal status could not be read.
        let marker = removed.join(entry.file_name());
        match marker.try_exists() {
            Ok(false) => {}
            Ok(true) => continue,
            Err(error) => {
                io_error(&mut result, &marker, error);
                continue;
            }
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                io_error(&mut result, &path, error);
                continue;
            }
        };
        let cert = match CertificateDer::from_pem_slice(&bytes) {
            Ok(cert) => cert,
            Err(rustls::pki_types::pem::Error::NoItemsFound) => CertificateDer::from(bytes),
            Err(error) => {
                result.errors.push(Error {
                    context: "cannot decode Android system certificate",
                    kind: ErrorKind::Pem(error),
                });
                continue;
            }
        };
        // CertificateDer also accepts arbitrary bytes. Validate DER before
        // reporting an anchor as loaded, including the non-PEM path.
        if let Err(error) = RootCertStore::empty().add(cert.clone()) {
            result.errors.push(Error {
                context: "invalid Android system certificate",
                kind: ErrorKind::Os(Box::new(error)),
            });
            continue;
        }
        result.certs.push(cert);
    }
    result
}

fn io_error(result: &mut CertificateResult, path: &Path, error: io::Error) {
    result.errors.push(Error {
        context: "cannot read Android system certificate store",
        kind: ErrorKind::Io {
            inner: error,
            path: path.to_owned(),
        },
    });
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::{config_with, platform, provider, testing::pki};

    struct Store(PathBuf);

    impl Store {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "chan-tls-android-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            for name in ["apex", "legacy", "removed", "added"] {
                fs::create_dir(root.join(name)).unwrap();
            }
            Self(root)
        }

        fn load(&self) -> CertificateResult {
            load(
                &self.0.join("apex"),
                &self.0.join("legacy"),
                &self.0.join("removed"),
            )
        }
    }

    impl Drop for Store {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn pem_and_der_system_roots_verify_their_servers() {
        let store = Store::new();
        let pem_ca = pki::ca("Android PEM root");
        let der_ca = pki::ca("Android DER root");
        fs::write(store.0.join("apex/pem.0"), pem_ca.pem()).unwrap();
        fs::write(store.0.join("apex/der.0"), &der_ca.cert).unwrap();
        let loaded = store.load();
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert_eq!(loaded.certs.len(), 2);
        let roots = platform::roots_with_floor(loaded.certs);
        assert_eq!(roots.system, 2);
        let config =
            config_with(platform::webpki_verifier(roots.store, provider()).unwrap()).unwrap();
        for ca in [&pem_ca, &der_ca] {
            pki::handshake(config.clone(), &pki::leaf(ca)).unwrap();
        }
    }

    #[test]
    fn active_apex_does_not_merge_legacy_or_user_added_roots() {
        let store = Store::new();
        let active = pki::ca("active system root");
        fs::write(store.0.join("apex/active.0"), active.pem()).unwrap();
        for name in ["legacy", "added"] {
            fs::write(store.0.join(name).join("other.0"), pki::ca(name).pem()).unwrap();
        }
        assert_eq!(store.load().certs, [active.cert]);
    }

    #[test]
    fn missing_or_empty_apex_uses_legacy_store() {
        let store = Store::new();
        let ca = pki::ca("legacy system root");
        fs::write(store.0.join("legacy/root.0"), ca.pem()).unwrap();
        assert_eq!(
            store.load().certs.as_slice(),
            std::slice::from_ref(&ca.cert)
        );
        fs::remove_dir(store.0.join("apex")).unwrap();
        assert_eq!(store.load().certs, [ca.cert]);
    }

    #[test]
    fn removed_system_root_is_not_trusted() {
        let store = Store::new();
        let ca = pki::ca("disabled system root");
        fs::write(store.0.join("apex/root.0"), ca.pem()).unwrap();
        // The platform checks marker presence, not its encoding or contents.
        fs::write(store.0.join("removed/root.0"), b"").unwrap();
        let loaded = store.load();
        assert!(loaded.errors.is_empty());
        assert!(loaded.certs.is_empty());
        let roots = platform::roots_with_floor(loaded.certs);
        let config =
            config_with(platform::webpki_verifier(roots.store, provider()).unwrap()).unwrap();
        assert!(pki::handshake(config, &pki::leaf(&ca)).is_err());
    }

    #[test]
    fn invalid_files_are_skipped_beside_valid_roots() {
        let store = Store::new();
        let ca = pki::ca("valid system root");
        fs::write(store.0.join("apex/root.0"), ca.pem()).unwrap();
        fs::write(store.0.join("apex/garbage.0"), b"not a certificate").unwrap();
        fs::write(
            store.0.join("apex/bad-pem.0"),
            b"-----BEGIN CERTIFICATE-----\n!\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        fs::create_dir(store.0.join("apex/not-a-file")).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.certs, [ca.cert]);
        assert_eq!(loaded.errors.len(), 2);
    }

    #[test]
    fn unreadable_removal_status_does_not_trust_the_root() {
        let store = Store::new();
        fs::write(store.0.join("apex/root.0"), pki::ca("system root").pem()).unwrap();
        fs::remove_dir(store.0.join("removed")).unwrap();
        // A non-directory ancestor produces a deterministic read error even as root.
        fs::write(store.0.join("removed"), b"").unwrap();
        let loaded = store.load();
        assert!(loaded.certs.is_empty());
        assert_eq!(loaded.errors.len(), 1);
    }

    #[test]
    fn empty_store_keeps_only_the_bundled_floor() {
        let store = Store::new();
        let loaded = store.load();
        assert!(loaded.errors.is_empty());
        let roots = platform::roots_with_floor(loaded.certs);
        assert_eq!((roots.system, roots.ignored), (0, 0));
        assert_eq!(roots.store.len(), webpki_roots::TLS_SERVER_ROOTS.len());
        assert!(platform::webpki_verifier(roots.store, provider()).is_ok());
    }
}
