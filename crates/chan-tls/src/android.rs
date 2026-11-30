//! Android's system-only trust store, with the platform's removal markers.

use std::fs;
use std::io::{self, Read};
use std::path::Path;

use rustls::pki_types::{pem::PemObject, CertificateDer};
use rustls::RootCertStore;
use rustls_native_certs::{CertificateResult, Error, ErrorKind};

const APEX_STORE: &str = "/apex/com.android.conscrypt/cacerts";
const LEGACY_STORE: &str = "/system/etc/security/cacerts";
const USER_CONFIG_DIRECTORY: &str = "/data/misc/user";
const MAX_CERTIFICATE_BYTES: usize = 1024 * 1024;

#[cfg(target_os = "android")]
pub(super) fn load_native_certs() -> CertificateResult {
    load_system_certs(Path::new("/"))
}

// The same path selection runs against a private filesystem root in tests.
fn load_system_certs(root: &Path) -> CertificateResult {
    let status_path = root.join("proc/self/status");
    let user = match fs::read_to_string(&status_path).and_then(|status| android_user(&status)) {
        Ok(user) => user,
        Err(error) => {
            let mut result = CertificateResult::default();
            io_error(&mut result, &status_path, error);
            return result;
        }
    };
    let removed = root
        .join(USER_CONFIG_DIRECTORY.trim_start_matches('/'))
        .join(user.to_string())
        .join("cacerts-removed");
    load(
        &root.join(APEX_STORE.trim_start_matches('/')),
        &root.join(LEGACY_STORE.trim_start_matches('/')),
        &removed,
    )
}

fn android_user(status: &str) -> io::Result<u32> {
    // Android allocates 100000 UIDs to each user, including managed profiles.
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|uids| uids.split_whitespace().next())
        .and_then(|uid| uid.parse::<u32>().ok())
        .map(|uid| uid / 100000)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing or invalid process UID"))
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
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                io_error(
                    &mut result,
                    &path,
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "not a regular certificate file",
                    ),
                );
                continue;
            }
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
            Ok(true) => {
                tracing::debug!(path = %path.display(), "skipping removed Android system certificate");
                continue;
            }
            Err(error) => {
                io_error(&mut result, &marker, error);
                continue;
            }
        }
        let bytes = match read_certificate(&path) {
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
                tracing::warn!(path = %path.display(), %error, "skipping undecodable Android system certificate");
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
            tracing::warn!(path = %path.display(), %error, "skipping invalid Android system certificate");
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

fn read_certificate(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    // The extra byte detects an oversized file without reading it whole,
    // even if its length changes after the metadata check.
    fs::File::open(path)?
        .take((MAX_CERTIFICATE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_CERTIFICATE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Android system certificate exceeds 1 MiB",
        ));
    }
    Ok(bytes)
}

fn io_error(result: &mut CertificateResult, path: &Path, error: io::Error) {
    tracing::warn!(path = %path.display(), %error, "skipping unreadable Android system certificate or store");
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
    use std::os::unix::fs::{symlink, PermissionsExt};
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
            for name in [
                "apex/com.android.conscrypt/cacerts",
                "system/etc/security/cacerts",
                "data/misc/user/0/cacerts-removed",
                "data/misc/user/0/cacerts-added",
                "proc/self",
            ] {
                fs::create_dir_all(root.join(name)).unwrap();
            }
            fs::write(
                root.join("proc/self/status"),
                "Name:\tchan\nUid:\t10123\t10123\t10123\t10123\n",
            )
            .unwrap();
            Self(root)
        }

        fn load(&self) -> CertificateResult {
            load_system_certs(&self.0)
        }

        fn apex(&self) -> PathBuf {
            self.0.join("apex/com.android.conscrypt/cacerts")
        }

        fn legacy(&self) -> PathBuf {
            self.0.join("system/etc/security/cacerts")
        }

        fn user_config(&self, user: u32) -> PathBuf {
            self.0.join(format!("data/misc/user/{user}"))
        }
    }

    impl Drop for Store {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct RestorePermissions(PathBuf, fs::Permissions);

    impl RestorePermissions {
        fn deny(path: &Path) -> Self {
            let restore = Self(path.to_owned(), fs::metadata(path).unwrap().permissions());
            fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
            restore
        }
    }

    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            fs::set_permissions(&self.0, self.1.clone()).unwrap();
        }
    }

    #[test]
    fn device_paths_never_add_a_user_store() {
        assert_eq!(APEX_STORE, "/apex/com.android.conscrypt/cacerts");
        assert_eq!(LEGACY_STORE, "/system/etc/security/cacerts");
        assert_eq!(USER_CONFIG_DIRECTORY, "/data/misc/user");
        let store = Store::new();
        fs::write(
            store.user_config(0).join("cacerts-added/user.0"),
            pki::ca("user-installed root").pem(),
        )
        .unwrap();
        // Neither fallback to an empty system store nor an active APEX
        // admits the user store as a second source of trust anchors.
        assert!(store.load().certs.is_empty());
        let system = pki::ca("system root");
        fs::write(store.apex().join("system.0"), system.pem()).unwrap();
        assert_eq!(store.load().certs, [system.cert]);
    }

    #[test]
    fn removal_markers_belong_to_the_calling_android_user() {
        for (uid, user, other_user) in [(0, 0, 10), (1010123, 10, 0)] {
            let store = Store::new();
            fs::write(
                store.0.join("proc/self/status"),
                format!("Name:\tchan\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\nGid:\t0\n"),
            )
            .unwrap();
            let kept = pki::ca("enabled root");
            fs::write(store.apex().join("kept.0"), kept.pem()).unwrap();
            fs::write(
                store.apex().join("removed.0"),
                pki::ca("removed root").pem(),
            )
            .unwrap();
            for id in [user, other_user] {
                fs::create_dir_all(store.user_config(id).join("cacerts-removed")).unwrap();
            }
            fs::write(
                store.user_config(user).join("cacerts-removed/removed.0"),
                b"",
            )
            .unwrap();
            fs::write(
                store.user_config(other_user).join("cacerts-removed/kept.0"),
                b"",
            )
            .unwrap();
            let loaded = store.load();
            assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
            assert_eq!(loaded.certs, [kept.cert], "UID {uid}");
        }
    }

    #[test]
    fn unknown_process_uid_does_not_select_another_users_store() {
        let store = Store::new();
        fs::write(store.apex().join("root.0"), pki::ca("system root").pem()).unwrap();
        let status = store.0.join("proc/self/status");
        for invalid in ["", "Uid:\n", "Uid:\t-1\n", "Uid:\t4294967296\n"] {
            fs::write(&status, invalid).unwrap();
            let loaded = store.load();
            assert!(loaded.certs.is_empty());
            assert_eq!(loaded.errors.len(), 1);
        }
        fs::remove_file(&status).unwrap();
        let loaded = store.load();
        assert!(loaded.certs.is_empty());
        assert_eq!(loaded.errors.len(), 1);
    }

    #[test]
    fn pem_and_der_system_roots_verify_their_servers() {
        let store = Store::new();
        let pem_ca = pki::ca("Android PEM root");
        let der_ca = pki::ca("Android DER root");
        fs::write(store.apex().join("pem.0"), pem_ca.pem()).unwrap();
        fs::write(store.apex().join("der.0"), &der_ca.cert).unwrap();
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
        fs::write(store.apex().join("active.0"), active.pem()).unwrap();
        for path in [store.legacy(), store.user_config(0).join("cacerts-added")] {
            fs::write(path.join("other.0"), pki::ca("other root").pem()).unwrap();
        }
        assert_eq!(store.load().certs, [active.cert]);
    }

    #[test]
    fn missing_or_empty_apex_uses_legacy_store() {
        let store = Store::new();
        let ca = pki::ca("legacy system root");
        fs::write(store.legacy().join("root.0"), ca.pem()).unwrap();
        assert_eq!(
            store.load().certs.as_slice(),
            std::slice::from_ref(&ca.cert)
        );
        fs::remove_dir(store.apex()).unwrap();
        assert_eq!(store.load().certs, [ca.cert]);
    }

    #[test]
    fn removed_system_root_is_not_trusted() {
        let store = Store::new();
        let ca = pki::ca("disabled system root");
        fs::write(store.apex().join("root.0"), ca.pem()).unwrap();
        // The platform checks marker presence, not its encoding or contents.
        fs::write(store.user_config(0).join("cacerts-removed/root.0"), b"").unwrap();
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
        fs::write(store.apex().join("root.0"), ca.pem()).unwrap();
        fs::write(store.apex().join("garbage.0"), b"not a certificate").unwrap();
        fs::write(
            store.apex().join("bad-pem.0"),
            b"-----BEGIN CERTIFICATE-----\n!\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        fs::create_dir(store.apex().join("not-a-file")).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.certs, [ca.cert]);
        assert_eq!(loaded.errors.len(), 3);
    }

    #[test]
    fn symlinks_follow_regular_files_and_keep_the_link_names_removals() {
        let store = Store::new();
        let ca = pki::ca("symlinked system root");
        let target = store.0.join("system-root.pem");
        fs::write(&target, ca.pem()).unwrap();
        symlink(&target, store.apex().join("link.0")).unwrap();
        let loaded = store.load();
        assert!(loaded.errors.is_empty());
        assert_eq!(loaded.certs.as_slice(), std::slice::from_ref(&ca.cert));
        fs::write(store.user_config(0).join("cacerts-removed/link.0"), b"").unwrap();
        assert!(store.load().certs.is_empty());
    }

    #[test]
    fn broken_links_and_links_to_directories_are_reported() {
        let store = Store::new();
        symlink("missing", store.apex().join("broken.0")).unwrap();
        symlink(store.legacy(), store.apex().join("directory.0")).unwrap();
        let loaded = store.load();
        assert!(loaded.certs.is_empty());
        assert_eq!(loaded.errors.len(), 2);
        for name in ["broken.0", "directory.0"] {
            assert!(loaded.errors.iter().any(|error| matches!(
                &error.kind, ErrorKind::Io { path, .. } if path == &store.apex().join(name)
            )));
        }
    }

    #[test]
    fn unreadable_apex_keeps_only_the_bundled_floor() {
        let store = Store::new();
        fs::write(store.legacy().join("root.0"), pki::ca("older root").pem()).unwrap();
        let apex = store.apex();
        let _restore = RestorePermissions::deny(&apex);
        assert_eq!(
            fs::read_dir(&apex).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied,
            "the fixture must deny directory listing by this non-root test user"
        );
        let loaded = store.load();
        assert!(loaded.certs.is_empty());
        assert_eq!(loaded.errors.len(), 1);
        assert!(matches!(&loaded.errors[0].kind, ErrorKind::Io { path, .. } if path == &apex));
        let roots = platform::roots_with_floor(loaded.certs);
        assert_eq!(roots.system, 0);
        assert_eq!(roots.store.len(), webpki_roots::TLS_SERVER_ROOTS.len());
    }

    #[test]
    fn unreadable_file_is_reported_beside_valid_roots() {
        let store = Store::new();
        let ca = pki::ca("readable root");
        fs::write(store.apex().join("readable.0"), ca.pem()).unwrap();
        let denied = store.apex().join("unreadable.0");
        fs::write(&denied, pki::ca("unreadable root").pem()).unwrap();
        let _restore = RestorePermissions::deny(&denied);
        assert_eq!(
            fs::read(&denied).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied,
            "the fixture must deny a plain read by this non-root test user"
        );
        let loaded = store.load();
        assert_eq!(loaded.certs, [ca.cert]);
        assert_eq!(loaded.errors.len(), 1);
        assert!(matches!(&loaded.errors[0].kind, ErrorKind::Io { path, .. } if path == &denied));
    }

    #[test]
    fn pem_followed_by_androids_text_dump_loads() {
        let store = Store::new();
        let ca = pki::ca("system root with text dump");
        fs::write(
            store.apex().join("root.0"),
            format!(
                "{}Certificate:\n    Data:\n        Version: 3 (0x2)\n",
                ca.pem()
            ),
        )
        .unwrap();
        let loaded = store.load();
        assert!(loaded.errors.is_empty());
        assert_eq!(loaded.certs, [ca.cert]);
    }

    #[test]
    fn certificate_files_are_limited_to_one_mebibyte() {
        let store = Store::new();
        let ca = pki::ca("root at size limit");
        let mut bytes = ca.pem().into_bytes();
        bytes.resize(1024 * 1024, b' ');
        let path = store.apex().join("root.0");
        fs::write(&path, &bytes).unwrap();
        let loaded = store.load();
        assert!(loaded.errors.is_empty());
        assert_eq!(loaded.certs, [ca.cert]);
        bytes.push(b' ');
        fs::write(&path, &bytes).unwrap();
        let loaded = store.load();
        assert!(
            loaded.certs.is_empty(),
            "an oversized PEM prefix must not be trusted"
        );
        assert_eq!(loaded.errors.len(), 1);
        assert!(
            matches!(&loaded.errors[0].kind, ErrorKind::Io { inner, path: failed }
            if inner.kind() == io::ErrorKind::InvalidData && failed == &path)
        );
    }

    #[test]
    fn unreadable_removal_status_does_not_trust_the_root() {
        let store = Store::new();
        fs::write(store.apex().join("root.0"), pki::ca("system root").pem()).unwrap();
        fs::remove_dir(store.user_config(0).join("cacerts-removed")).unwrap();
        // A non-directory ancestor produces a deterministic read error even as root.
        fs::write(store.user_config(0).join("cacerts-removed"), b"").unwrap();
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
