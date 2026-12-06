//! WireGuard enrollment shapes shared by identity and profile.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A canonical, padded base64 public key, or `None` for invalid input.
pub fn canonical_public_key(raw: &str) -> Option<String> {
    if raw.len() != 44 {
        return None;
    }
    let bytes = STANDARD.decode(raw).ok()?;
    (bytes.len() == 32).then(|| STANDARD.encode(bytes))
}

/// Decode a canonical, padded base64 32-byte WireGuard preshared key, rejecting
/// all-zero keys (which WireGuard treats as "no preshared key").
pub fn canonical_preshared_key(raw: &str) -> Option<[u8; 32]> {
    if raw.len() != 44 {
        return None;
    }
    let bytes: [u8; 32] = STANDARD.decode(raw).ok()?.try_into().ok()?;
    if STANDARD.encode(bytes) != raw || bytes == [0u8; 32] {
        return None;
    }
    Some(bytes)
}

/// A host identifier uses the same lowercase DNS-label grammar as a proxy id.
pub fn valid_host(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 63
        && !raw.starts_with('-')
        && !raw.ends_with('-')
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// One WireGuard ingress: the kernel interface of one proxy node, as a
/// desktop reaches it. A gateway offers one per node that terminates
/// WireGuard, and every ingress lists every enrolled peer. Identity writes
/// it into discovery and nothing in the gateway reads it back, so it only
/// serializes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Ingress {
    /// The node's proxy id, which is also the host its peer agent reads.
    pub id: String,
    /// `host:port` of the interface, an IPv6 literal in brackets.
    pub endpoint: String,
    /// The interface's public key, canonical padded base64.
    pub public_key: String,
}

/// The persisted peer returned by profile after enrollment or token replacement.
#[derive(Clone, Deserialize, Serialize)]
pub struct EnrolledPeer {
    pub id: Uuid,
    pub user_id: Uuid,
    pub token_id: Uuid,
    /// The host the enroll request named, echoed; absent when it named none.
    /// A peer belongs to no host: the field is there for an identity one
    /// release behind, which names a host and requires it in the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub public_key: String,
    /// The peer's one address set, the same on every ingress host.
    pub addresses: Vec<String>,
    /// Freshly minted 256-bit WireGuard preshared key (canonical padded base64).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preshared_key: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl std::fmt::Debug for EnrolledPeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnrolledPeer")
            .field("id", &self.id)
            .field("user_id", &self.user_id)
            .field("token_id", &self.token_id)
            .field("host", &self.host)
            .field("public_key", &self.public_key)
            .field("addresses", &self.addresses)
            .field(
                "preshared_key",
                &self.preshared_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl Drop for EnrolledPeer {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        if let Some(psk) = self.preshared_key.as_mut() {
            psk.zeroize();
        }
    }
}

/// One active peer and the single-address prefixes the kernel interface may
/// accept from it.
#[derive(Clone, Deserialize, Serialize)]
pub struct ActivePeer {
    pub public_key: String,
    pub allowed_ips: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preshared_key: Option<String>,
}

impl std::fmt::Debug for ActivePeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActivePeer")
            .field("public_key", &self.public_key)
            .field("allowed_ips", &self.allowed_ips)
            .field(
                "preshared_key",
                &self.preshared_key.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl Drop for ActivePeer {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        if let Some(psk) = self.preshared_key.as_mut() {
            psk.zeroize();
        }
    }
}

/// The gateway's complete active set as one ingress host reads it. `host`
/// echoes the id the reader asked with, which an agent checks against its own;
/// the peers are the same for every host.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PeerList {
    pub host: String,
    pub peers: Vec<ActivePeer>,
}

/// Profile's conditional response, retained as bytes to preserve its ETag.
#[derive(Debug)]
pub enum PeerListResponse {
    Modified { body: Vec<u8>, etag: String },
    NotModified { etag: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_keys_require_32_bytes_of_padded_standard_base64() {
        let key = STANDARD.encode([7; 32]);
        assert_eq!(canonical_public_key(&key), Some(key.clone()));
        for invalid in [
            key[..43].to_string(),
            format!("{key}="),
            "!".repeat(44),
            STANDARD.encode([7; 31]),
            STANDARD.encode([7; 33]),
        ] {
            assert_eq!(canonical_public_key(&invalid), None);
        }
    }

    #[test]
    fn ingress_wire_shape_is_id_endpoint_and_public_key() {
        let ingress = Ingress {
            id: "p1".into(),
            endpoint: "p1.proxy.example.test:51820".into(),
            public_key: STANDARD.encode([7; 32]),
        };
        assert_eq!(
            serde_json::to_value(&ingress).unwrap(),
            serde_json::json!({
                "id": "p1",
                "endpoint": "p1.proxy.example.test:51820",
                "public_key": ingress.public_key,
            })
        );
    }

    #[test]
    fn enrolled_peer_host_is_absent_or_a_string_never_null() {
        let mut body = serde_json::json!({
            "id": Uuid::nil(),
            "user_id": Uuid::nil(),
            "token_id": Uuid::nil(),
            "public_key": STANDARD.encode([7; 32]),
            "addresses": ["10.7.0.2/32"],
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
        });
        let peer: EnrolledPeer = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(peer.host, None);
        assert_eq!(serde_json::to_value(&peer).unwrap(), body);
        body["host"] = "p1".into();
        let peer: EnrolledPeer = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(peer.host.as_deref(), Some("p1"));
        assert_eq!(serde_json::to_value(&peer).unwrap(), body);
    }

    #[test]
    fn hosts_are_single_lowercase_dns_labels() {
        for valid in ["p1", "a", "1", "proxy-1"] {
            assert!(valid_host(valid), "{valid}");
        }
        for invalid in ["", "P1", "p1.example", "-p1", "p1-", "p_1", " p1"] {
            assert!(!valid_host(invalid), "{invalid}");
        }
        assert!(valid_host(&"a".repeat(63)));
        assert!(!valid_host(&"a".repeat(64)));
    }

    #[test]
    fn preshared_keys_require_nonzero_canonical_base64_and_redact_in_debug() {
        let psk = STANDARD.encode([9u8; 32]);
        assert_eq!(canonical_preshared_key(&psk), Some([9u8; 32]));
        assert_eq!(canonical_preshared_key(&STANDARD.encode([0u8; 32])), None);
        assert_eq!(canonical_preshared_key(&psk[..43]), None);
        let active = ActivePeer {
            public_key: STANDARD.encode([1u8; 32]),
            allowed_ips: vec!["10.7.0.2/32".into()],
            preshared_key: Some(psk.clone()),
        };
        assert!(!format!("{active:?}").contains(&psk));
        assert!(format!("{active:?}").contains("[REDACTED]"));
    }
}
