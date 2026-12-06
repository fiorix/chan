//! Peer sets as the agent holds them: public key to allowed IPs and optional
//! preshared key (desired) or its SHA-256 digest (persisted managed state).
//!
//! Public keys, preshared keys and CIDRs are checked here before they reach a
//! `wg` argument or stdin pipe. Raw preshared keys live only in memory inside
//! [`PresharedKey`] (zeroized on drop, redacted in `Debug`) and never touch
//! `peers.json` or command-line arguments.

use std::collections::BTreeMap;
use std::net::IpAddr;

use base64::Engine;
use gateway_common::wireguard::canonical_preshared_key;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroize;

/// Validated canonical 32-byte WireGuard preshared key in standard base64,
/// paired with its lowercase hex SHA-256 digest for state comparison.
#[derive(Clone)]
pub struct PresharedKey {
    base64: String,
    sha256_hex: String,
}

impl std::fmt::Debug for PresharedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresharedKey")
            .field("base64", &"[REDACTED]")
            .field("sha256_hex", &self.sha256_hex)
            .finish()
    }
}

impl PartialEq for PresharedKey {
    fn eq(&self, other: &Self) -> bool {
        self.sha256_hex == other.sha256_hex
    }
}

impl Eq for PresharedKey {}

impl Drop for PresharedKey {
    fn drop(&mut self) {
        self.base64.zeroize();
    }
}

impl PresharedKey {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut bytes = canonical_preshared_key(raw)
            .ok_or_else(|| "invalid WireGuard preshared key".to_string())?;
        let digest = Sha256::digest(bytes);
        bytes.zeroize();
        let sha256_hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        Ok(Self {
            base64: raw.to_string(),
            sha256_hex,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.base64
    }

    pub fn sha256_hex(&self) -> &str {
        &self.sha256_hex
    }
}

/// One desired peer read from identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesiredPeer {
    pub allowed_ips: Vec<String>,
    pub preshared_key: Option<PresharedKey>,
}

impl DesiredPeer {
    pub fn preshared_key_str(&self) -> Option<&str> {
        self.preshared_key.as_ref().map(PresharedKey::as_str)
    }

    pub fn managed(&self) -> ManagedPeer {
        ManagedPeer {
            allowed_ips: self.allowed_ips.clone(),
            psk_sha256: self
                .preshared_key
                .as_ref()
                .map(|psk| psk.sha256_hex().to_owned()),
        }
    }
}

/// One peer recorded in `peers.json`: public allowed IPs plus an optional
/// 64-char lowercase hex SHA-256 of the applied preshared key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedPeer {
    pub allowed_ips: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psk_sha256: Option<String>,
}

/// Desired peer set (in memory only, holding live preshared keys).
pub type DesiredSet = BTreeMap<String, DesiredPeer>;

/// Managed peer set persisted to `peers.json` (holding digests only).
pub type ManagedSet = BTreeMap<String, ManagedPeer>;

/// Valid 64-character lowercase hex SHA-256 digest.
pub fn valid_sha256_hex(raw: &str) -> bool {
    raw.len() == 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A WireGuard public key: standard base64 of exactly 32 bytes, in the
/// canonical spelling `wg` itself prints. Any other spelling is refused, so
/// a key compares equal to the one `wg show` reports.
pub fn valid_public_key(key: &str) -> bool {
    match base64::engine::general_purpose::STANDARD.decode(key) {
        Ok(bytes) => {
            bytes.len() == 32 && base64::engine::general_purpose::STANDARD.encode(&bytes) == key
        }
        Err(_) => false,
    }
}

/// An address and prefix length (`10.7.0.23/32`, `fd00:7::23/128`) in the
/// canonical text form, or `None` when it is not one.
pub fn canonical_cidr(raw: &str) -> Option<String> {
    let (address, prefix) = raw.split_once('/')?;
    let address: IpAddr = address.parse().ok()?;
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let prefix: u8 = prefix.parse().ok()?;
    let max = if address.is_ipv4() { 32 } else { 128 };
    (prefix <= max).then(|| format!("{address}/{prefix}"))
}

/// Check one peer and return its allowed IPs in canonical, sorted form.
pub fn canonical_peer(key: &str, allowed_ips: &[String]) -> Result<Vec<String>, String> {
    if !valid_public_key(key) {
        return Err(format!("{key:?} is not a WireGuard public key"));
    }
    if allowed_ips.is_empty() {
        return Err(format!("peer {key} has no allowed IPs"));
    }
    let mut canonical = Vec::with_capacity(allowed_ips.len());
    for ip in allowed_ips {
        canonical
            .push(canonical_cidr(ip).ok_or_else(|| format!("peer {key}: {ip:?} is not a CIDR"))?);
    }
    canonical.sort();
    canonical.dedup();
    Ok(canonical)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A valid public or preshared key derived from one non-zero byte, for fixtures.
    pub(crate) fn key(n: u8) -> String {
        base64::engine::general_purpose::STANDARD.encode([n; 32])
    }

    #[test]
    fn public_keys_are_canonical_base64_of_32_bytes() {
        assert!(valid_public_key(&key(1)));
        assert!(!valid_public_key(&key(1)[..43]));
        assert!(!valid_public_key(
            &base64::engine::general_purpose::STANDARD.encode([1u8; 31])
        ));
        assert!(!valid_public_key("not base64!"));
        assert!(!valid_public_key(""));
        let mut odd = key(1);
        odd.replace_range(42..43, "B");
        assert!(!valid_public_key(&odd));
        assert!(!valid_public_key(&format!("-{}", &key(1)[1..])));
    }

    #[test]
    fn preshared_keys_reject_zero_and_redact_secret_bytes() {
        let raw = key(7);
        let psk = PresharedKey::parse(&raw).unwrap();
        assert_eq!(psk.as_str(), raw);
        assert!(valid_sha256_hex(psk.sha256_hex()));
        assert!(!format!("{psk:?}").contains(&raw));
        assert!(PresharedKey::parse(&key(0)).is_err());
        assert!(PresharedKey::parse("bad").is_err());
    }

    #[test]
    fn cidrs_are_checked_and_canonicalized() {
        assert_eq!(
            canonical_cidr("10.7.0.23/32").as_deref(),
            Some("10.7.0.23/32")
        );
        assert_eq!(
            canonical_cidr("fd00:0007:0000::0023/128").as_deref(),
            Some("fd00:7::23/128")
        );
        for bad in [
            "10.7.0.23",
            "10.7.0.23/33",
            "fd00::1/129",
            "10.7.0.256/32",
            "10.7.0.1/",
            "10.7.0.1/+8",
            "host/32",
            "-10.0.0.1/32",
        ] {
            assert_eq!(canonical_cidr(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_peer_sorts_and_dedups_its_allowed_ips() {
        assert_eq!(
            canonical_peer(
                &key(2),
                &[
                    "fd00:7::2/128".into(),
                    "10.7.0.2/32".into(),
                    "10.7.0.2/32".into()
                ]
            )
            .unwrap(),
            ["10.7.0.2/32", "fd00:7::2/128"]
        );
        assert!(canonical_peer(&key(2), &[]).is_err());
        assert!(canonical_peer("bad", &["10.7.0.2/32".into()]).is_err());
        assert!(canonical_peer(&key(2), &["10.7.0.2".into()]).is_err());
    }
}
