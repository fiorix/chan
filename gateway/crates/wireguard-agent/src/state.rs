//! The managed set: the peers this agent added to the interface, with the
//! allowed IPs and preshared-key SHA-256 digests it gave them, kept in
//! `peers.json` under the state directory. It is what lets the agent remove
//! its own peers and never an operator's: a key outside it is never removed
//! or changed. Raw preshared keys never enter this file.
//!
//! Format version 2 stores `{allowed_ips, psk_sha256?}` per peer; version 1
//! files (`peers: {key: [cidr, ...]}`) from the previous release load with
//! `psk_sha256: None` and upgrade in place on the next write.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use crate::peers::{canonical_peer, valid_sha256_hex, ManagedPeer, ManagedSet};

pub const STATE_FILE: &str = "peers.json";
const FORMAT_VERSION_V1: u32 = 1;
const FORMAT_VERSION: u32 = 2;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOnDisk {
    version: u32,
    interface: String,
    peers: serde_json::Value,
}

#[derive(Serialize)]
struct OnDiskV2<'a> {
    version: u32,
    interface: &'a str,
    peers: &'a ManagedSet,
}

#[derive(Debug)]
pub struct StateFile {
    path: PathBuf,
    interface: String,
}

impl StateFile {
    pub fn new(state_dir: &Path, interface: &str) -> Self {
        Self {
            path: state_dir.join(STATE_FILE),
            interface: interface.to_string(),
        }
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read the managed set; an absent file is an empty one.
    pub fn load(&self) -> anyhow::Result<ManagedSet> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ManagedSet::new())
            }
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", self.path.display()))
            }
        };
        let corrupt = || {
            format!(
                "{} is not a managed-peer file this agent wrote; refusing to start rather \
                 than guess which peers it added (move it aside only after checking the \
                 interface's peers by hand)",
                self.path.display()
            )
        };
        let raw: RawOnDisk = serde_json::from_slice(&bytes).with_context(corrupt)?;
        let peers: ManagedSet = match raw.version {
            FORMAT_VERSION_V1 => {
                let v1: BTreeMap<String, Vec<String>> =
                    serde_json::from_value(raw.peers).with_context(corrupt)?;
                v1.into_iter()
                    .map(|(key, allowed_ips)| {
                        (
                            key,
                            ManagedPeer {
                                allowed_ips,
                                psk_sha256: None,
                            },
                        )
                    })
                    .collect()
            }
            FORMAT_VERSION => serde_json::from_value(raw.peers).with_context(corrupt)?,
            other => bail!("{}: unknown format version {other}", corrupt()),
        };
        if raw.interface != self.interface {
            bail!(
                "{} records peers added to interface {:?}, not {:?}; remove them from that \
                 interface and the file before pointing the agent at another one",
                self.path.display(),
                raw.interface,
                self.interface
            );
        }
        for (key, peer) in &peers {
            let canonical = canonical_peer(key, &peer.allowed_ips)
                .map_err(|e| anyhow::anyhow!(e))
                .with_context(corrupt)?;
            if canonical != peer.allowed_ips {
                bail!("{}: peer {key} is not in canonical form", corrupt());
            }
            if let Some(digest) = &peer.psk_sha256 {
                if !valid_sha256_hex(digest) {
                    bail!("{}: peer {key} has an invalid psk_sha256", corrupt());
                }
            }
        }
        Ok(peers)
    }

    /// Replace the file with `peers` in format version 2: written to a
    /// sibling, flushed, renamed over the old one and the directory flushed.
    pub fn store(&self, peers: &ManagedSet) -> anyhow::Result<()> {
        let dir = self
            .path
            .parent()
            .context("the state file has no parent directory")?;
        let tmp = dir.join(format!(".{STATE_FILE}.tmp"));
        let body = serde_json::to_vec_pretty(&OnDiskV2 {
            version: FORMAT_VERSION,
            interface: &self.interface,
            peers,
        })?;
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("writing {}", tmp.display()))?;
        file.write_all(&body)
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.sync_all())
            .with_context(|| format!("writing {}", tmp.display()))?;
        drop(file);
        fs::rename(&tmp, &self.path)
            .with_context(|| format!("replacing {}", self.path.display()))?;
        File::open(dir)
            .and_then(|d| d.sync_all())
            .with_context(|| format!("flushing {}", dir.display()))?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::peers::tests::key;

    /// A private directory under the test's TMPDIR, removed on drop.
    pub(crate) struct TempDir(pub PathBuf);

    impl TempDir {
        pub(crate) fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "wireguard-agent-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn managed() -> ManagedSet {
        ManagedSet::from([
            (
                key(1),
                ManagedPeer {
                    allowed_ips: vec!["10.7.0.2/32".to_string()],
                    psk_sha256: Some("a".repeat(64)),
                },
            ),
            (
                key(2),
                ManagedPeer {
                    allowed_ips: vec!["10.7.0.3/32".into(), "fd00:7::3/128".into()],
                    psk_sha256: None,
                },
            ),
        ])
    }

    #[test]
    fn the_managed_set_survives_a_restart_and_upgrades_v1_files() {
        let dir = TempDir::new("state-roundtrip");
        let state = StateFile::new(&dir.0, "wg0");

        // Legacy v1 peers.json loads cleanly with psk_sha256 = None.
        let v1 = format!(
            r#"{{"version":1,"interface":"wg0","peers":{{"{}":["10.7.0.2/32"]}}}}"#,
            key(1)
        );
        fs::write(state.path(), v1).unwrap();
        let upgraded = state.load().unwrap();
        assert_eq!(
            upgraded.get(&key(1)),
            Some(&ManagedPeer {
                allowed_ips: vec!["10.7.0.2/32".into()],
                psk_sha256: None,
            })
        );

        state.store(&managed()).unwrap();
        assert_eq!(StateFile::new(&dir.0, "wg0").load().unwrap(), managed());
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(state.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!dir.0.join(format!(".{STATE_FILE}.tmp")).exists());
    }

    #[test]
    fn an_absent_file_manages_nothing() {
        let dir = TempDir::new("state-absent");
        assert!(StateFile::new(&dir.0, "wg0").load().unwrap().is_empty());
    }

    #[test]
    fn a_corrupt_or_foreign_file_refuses_startup() {
        let dir = TempDir::new("state-corrupt");
        let state = StateFile::new(&dir.0, "wg0");
        for body in [
            "not json".to_string(),
            "{}".to_string(),
            r#"{"version":3,"interface":"wg0","peers":{}}"#.to_string(),
            format!(
                r#"{{"version":1,"interface":"wg0","peers":{{"{}":["10.7.0.2"]}}}}"#,
                key(1)
            ),
            format!(
                r#"{{"version":2,"interface":"wg0","peers":{{"{}":{{"allowed_ips":["10.7.0.2/32"],"psk_sha256":"SHORT"}}}}}}"#,
                key(1)
            ),
            r#"{"version":1,"interface":"wg0","peers":{"short":["10.7.0.2/32"]}}"#.to_string(),
            format!(
                r#"{{"version":2,"interface":"wg0","peers":{{}},"extra":true,"k":"{}"}}"#,
                key(1)
            ),
        ] {
            fs::write(state.path(), &body).unwrap();
            let error = format!("{:#}", state.load().expect_err(&body));
            assert!(error.contains("refusing to start"), "{body}: {error}");
        }
        StateFile::new(&dir.0, "wg1").store(&managed()).unwrap();
        let error = format!("{:#}", state.load().expect_err("another interface"));
        assert!(
            error.contains("records peers added to interface \"wg1\""),
            "{error}"
        );
    }
}
