//! Peer enrollment and gateway-wide address allocation.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use anyhow::Context;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use chrono::{DateTime, Utc};
use gateway_common::wireguard::{
    canonical_public_key, valid_host, ActivePeer, EnrolledPeer, PeerList,
};
use ipnet::{Ipv4Net, Ipv6Net};
use rand::RngCore;
use serde::Deserialize;
use sqlx::{FromRow, PgPool};
use subtle::ConstantTimeEq;
use uuid::Uuid;
use zeroize::Zeroize;

use crate::http::AppState;
use crate::{Error, Result};

/// Allocation pools and explicit exclusions for the whole gateway: a peer has
/// one address set, valid on every ingress host.
#[derive(Clone, Debug)]
pub struct Pool {
    v4: Ipv4Net,
    v6: Option<Ipv6Net>,
    reserved: BTreeSet<IpAddr>,
}

const PSK_ENVELOPE_VERSION: u8 = 1;
const PSK_NONCE_LEN: usize = 12;
const PSK_LEN: usize = 32;
const PSK_TAG_LEN: usize = 16;
const PSK_ENVELOPE_LEN: usize = 1 + PSK_NONCE_LEN + PSK_LEN + PSK_TAG_LEN;

/// One-or-two-key ChaCha20-Poly1305 envelope ring (`WIREGUARD_PSK_KEYS`) for
/// sealing WireGuard preshared keys at rest in `wireguard_peers`.
///
/// The first key seals new enrollments and rotations; every key in the ring is
/// tried on open so operators can rotate the envelope key without invalidating
/// existing peers.
#[derive(Clone)]
pub struct PskRing {
    keys: Vec<[u8; PSK_LEN]>,
}

impl std::fmt::Debug for PskRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PskRing")
            .field("keys", &"[REDACTED]")
            .field("len", &self.keys.len())
            .finish()
    }
}

impl Drop for PskRing {
    fn drop(&mut self) {
        for key in &mut self.keys {
            key.zeroize();
        }
    }
}

impl PskRing {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let parts: Vec<&str> = raw
            .split(';')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();
        if parts.is_empty() || parts.len() > 2 || raw.split(';').any(|p| p.trim().is_empty()) {
            anyhow::bail!(
                "WIREGUARD_PSK_KEYS must list 1 or 2 semicolon-separated 32-byte keys (64-char hex or 44-char base64)"
            );
        }
        let mut keys = Vec::with_capacity(parts.len());
        for part in parts {
            let key = decode_psk_ring_entry(part).context(
                "WIREGUARD_PSK_KEYS entries must be non-zero 32-byte keys in 64-char hex or canonical 44-char base64",
            )?;
            keys.push(key);
        }
        if keys.len() == 2 && bool::from(keys[0].ct_eq(&keys[1])) {
            for key in &mut keys {
                key.zeroize();
            }
            anyhow::bail!("WIREGUARD_PSK_KEYS must not repeat the same key");
        }
        Ok(Self { keys })
    }

    fn aad(peer_id: Uuid, public_key_b64: &str) -> Result<[u8; 48]> {
        let pk = BASE64
            .decode(public_key_b64)
            .ok()
            .filter(|bytes| bytes.len() == 32)
            .ok_or_else(|| {
                Error::Db(sqlx::Error::Decode(
                    "invalid stored wireguard public_key".into(),
                ))
            })?;
        let mut aad = [0u8; 48];
        aad[..16].copy_from_slice(peer_id.as_bytes());
        aad[16..].copy_from_slice(&pk);
        Ok(aad)
    }

    pub(crate) fn mint_and_seal(
        &self,
        peer_id: Uuid,
        public_key_b64: &str,
    ) -> Result<(Vec<u8>, String)> {
        let aad = Self::aad(peer_id, public_key_b64)?;
        let mut psk = [0u8; PSK_LEN];
        loop {
            rand::rngs::OsRng.fill_bytes(&mut psk);
            if psk != [0u8; PSK_LEN] {
                break;
            }
        }
        let mut nonce_bytes = [0u8; PSK_NONCE_LEN];
        rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);

        let cipher = ChaCha20Poly1305::new(Key::from_slice(&self.keys[0]));
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &psk,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                psk.zeroize();
                Error::Db(sqlx::Error::Encode("failed to seal wireguard psk".into()))
            })?;
        let encoded = BASE64.encode(psk);
        psk.zeroize();

        let mut envelope = Vec::with_capacity(PSK_ENVELOPE_LEN);
        envelope.push(PSK_ENVELOPE_VERSION);
        envelope.extend_from_slice(&nonce_bytes);
        envelope.extend_from_slice(&ct);
        Ok((envelope, encoded))
    }

    pub(crate) fn open(
        &self,
        peer_id: Uuid,
        public_key_b64: &str,
        envelope: &[u8],
    ) -> Result<String> {
        if envelope.len() != PSK_ENVELOPE_LEN || envelope[0] != PSK_ENVELOPE_VERSION {
            tracing::error!(
                peer_id = %peer_id,
                len = envelope.len(),
                "invalid wireguard preshared_key_ciphertext envelope"
            );
            return Err(Error::Db(sqlx::Error::Decode(
                "invalid wireguard preshared_key_ciphertext envelope".into(),
            )));
        }
        let aad = Self::aad(peer_id, public_key_b64)?;
        let nonce = Nonce::from_slice(&envelope[1..1 + PSK_NONCE_LEN]);
        let ct = &envelope[1 + PSK_NONCE_LEN..];
        for key in &self.keys {
            let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
            if let Ok(mut pt) = cipher.decrypt(nonce, Payload { msg: ct, aad: &aad }) {
                if pt.len() == PSK_LEN && pt.as_slice() != [0u8; PSK_LEN] {
                    let encoded = BASE64.encode(&pt);
                    pt.zeroize();
                    return Ok(encoded);
                }
                pt.zeroize();
            }
        }
        tracing::error!(
            peer_id = %peer_id,
            "failed to decrypt wireguard preshared_key_ciphertext with configured WIREGUARD_PSK_KEYS"
        );
        Err(Error::Db(sqlx::Error::Decode(
            "failed to decrypt wireguard preshared_key_ciphertext".into(),
        )))
    }
}

fn decode_psk_ring_entry(part: &str) -> anyhow::Result<[u8; PSK_LEN]> {
    let bytes: [u8; PSK_LEN] = if part.len() == 64 && part.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = [0u8; PSK_LEN];
        for (i, chunk) in part.as_bytes().chunks_exact(2).enumerate() {
            let s = std::str::from_utf8(chunk)?;
            out[i] = u8::from_str_radix(s, 16)?;
        }
        out
    } else if part.len() == 44 {
        let decoded = BASE64
            .decode(part)
            .map_err(|_| anyhow::anyhow!("invalid base64 key"))?;
        let arr: [u8; PSK_LEN] = decoded
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid key length"))?;
        if BASE64.encode(arr) != part {
            anyhow::bail!("non-canonical base64 key");
        }
        arr
    } else {
        anyhow::bail!("unsupported key encoding");
    };
    if bytes == [0u8; PSK_LEN] {
        anyhow::bail!("all-zero key is not allowed");
    }
    Ok(bytes)
}

/// Enrollment configuration and the delay before denied peers release addresses.
#[derive(Clone, Debug)]
pub struct Config {
    pub pool: Option<Pool>,
    pub psk_keys: Option<PskRing>,
    pub release_grace: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            pool: None,
            psk_keys: None,
            release_grace: Duration::from_secs(5 * 60),
        }
    }
}

impl Config {
    /// Parse the `WIREGUARD_POOL_*`, release-grace and `WIREGUARD_PSK_KEYS` environment values.
    pub fn parse(
        v4: Option<&str>,
        v6: Option<&str>,
        reserved: Option<&str>,
        grace: Option<&str>,
        psk_keys: Option<&str>,
    ) -> anyhow::Result<Self> {
        fn nonempty(raw: Option<&str>) -> Option<&str> {
            raw.filter(|value| !value.trim().is_empty())
        }
        let v4 = nonempty(v4)
            .map(|value| value.trim().parse::<Ipv4Net>())
            .transpose()
            .context("WIREGUARD_POOL_V4 must be an IPv4 CIDR")?;
        let v6 = nonempty(v6)
            .map(|value| value.trim().parse::<Ipv6Net>())
            .transpose()
            .context("WIREGUARD_POOL_V6 must be an IPv6 CIDR")?;
        let reserved = nonempty(reserved)
            .map(|value| {
                value
                    .split(',')
                    .map(|address| address.trim().parse::<IpAddr>())
                    .collect::<std::result::Result<BTreeSet<_>, _>>()
            })
            .transpose()
            .context("WIREGUARD_POOL_RESERVED must contain comma-separated IP addresses")?
            .unwrap_or_default();
        if v4.is_none() && (v6.is_some() || !reserved.is_empty()) {
            anyhow::bail!("WIREGUARD_POOL_V4 is required when WIREGUARD_POOL_V6 or WIREGUARD_POOL_RESERVED is set");
        }
        let psk_keys = nonempty(psk_keys).map(PskRing::parse).transpose()?;
        if v4.is_some() && psk_keys.is_none() {
            anyhow::bail!("WIREGUARD_PSK_KEYS is required when WIREGUARD_POOL_V4 is set");
        }
        let minutes: u64 = nonempty(grace)
            .unwrap_or("5")
            .trim()
            .parse()
            .context("WIREGUARD_RELEASE_GRACE_MINUTES must be a whole number of minutes")?;
        let seconds = minutes
            .checked_mul(60)
            .filter(|seconds| *seconds <= crate::sweeper::MAX_RETENTION.as_secs())
            .context("WIREGUARD_RELEASE_GRACE_MINUTES is out of range")?;
        Ok(Self {
            pool: v4.map(|v4| Pool { v4, v6, reserved }),
            psk_keys,
            release_grace: Duration::from_secs(seconds),
        })
    }
}

impl Pool {
    fn allocate(&self, occupied: &[(String, Option<String>)]) -> Result<(String, Option<String>)> {
        let mut used_v4 = BTreeSet::new();
        let mut used_v6 = BTreeSet::new();
        for address in &self.reserved {
            match address {
                IpAddr::V4(address) => {
                    used_v4.insert(u128::from(u32::from(*address)));
                }
                IpAddr::V6(address) => {
                    used_v6.insert(u128::from(*address));
                }
            }
        }
        for (v4, v6) in occupied {
            used_v4.insert(u128::from(u32::from(
                v4.parse::<Ipv4Addr>()
                    .map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
            )));
            if let Some(v6) = v6 {
                used_v6.insert(u128::from(
                    v6.parse::<Ipv6Addr>()
                        .map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
                ));
            }
        }
        let exhausted = || Error::Conflict("wireguard pool exhausted");
        let start = u128::from(u32::from(self.v4.network())) + 2;
        let end = u128::from(u32::from(self.v4.broadcast()))
            .checked_sub(1)
            .ok_or_else(exhausted)?;
        let v4 = lowest_available(start, end, &used_v4).ok_or_else(exhausted)?;
        let v4 = Ipv4Addr::from(u32::try_from(v4).map_err(|_| exhausted())?).to_string();
        let v6 = self
            .v6
            .map(|network| {
                let start = u128::from(network.network())
                    .checked_add(2)
                    .ok_or_else(exhausted)?;
                let address = lowest_available(start, u128::from(network.broadcast()), &used_v6)
                    .ok_or_else(exhausted)?;
                Ok::<_, Error>(Ipv6Addr::from(address).to_string())
            })
            .transpose()?;
        Ok((v4, v6))
    }
}

fn lowest_available(start: u128, end: u128, used: &BTreeSet<u128>) -> Option<u128> {
    if start > end {
        return None;
    }
    let mut candidate = start;
    for occupied in used.range(start..=end) {
        if *occupied > candidate {
            break;
        }
        candidate = candidate.checked_add(1)?;
    }
    (candidate <= end).then_some(candidate)
}

/// One lock for every allocation, replacement and release: keys and addresses
/// are unique across the gateway, whatever host an enrollment names.
const POOL_LOCK: &str = "SELECT pg_advisory_xact_lock(hashtext('wireguard_pool'))";

#[derive(Deserialize)]
pub(crate) struct EnrollRequest {
    token_id: Uuid,
    public_key: String,
    /// Selects nothing: a peer belongs to no host. An identity one release
    /// behind names its ingress host here and requires it in the answer, so a
    /// present value is checked as a label and echoed.
    #[serde(default)]
    host: Option<String>,
    /// When true, replace an existing peer row bound to `token_id` in place
    /// (keeping its allocated addresses) instead of failing the `token_id`
    /// unique constraint. Used for explicit devserver key rotation under the
    /// same tunnel PAT without breaking devserver grants.
    #[serde(default)]
    replace: bool,
}

#[derive(FromRow)]
struct PeerRow {
    id: Uuid,
    user_id: Uuid,
    token_id: Uuid,
    public_key: String,
    address_v4: String,
    address_v6: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

const PEER_COLUMNS: &str =
    "id, user_id, token_id, public_key, address_v4, address_v6, created_at, updated_at";

fn addresses(v4: String, v6: Option<String>) -> Vec<String> {
    let mut addresses = vec![format!("{v4}/32")];
    if let Some(v6) = v6 {
        addresses.push(format!("{v6}/128"));
    }
    addresses
}

fn enrolled(row: PeerRow, host: Option<String>, preshared_key: String) -> EnrolledPeer {
    EnrolledPeer {
        id: row.id,
        user_id: row.user_id,
        token_id: row.token_id,
        host,
        public_key: row.public_key,
        addresses: addresses(row.address_v4, row.address_v6),
        preshared_key: Some(preshared_key),
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

pub(crate) async fn enroll(
    State(state): State<AppState>,
    Path(user_id): Path<Uuid>,
    Json(body): Json<EnrollRequest>,
) -> Result<(StatusCode, Json<EnrolledPeer>)> {
    let key = canonical_public_key(&body.public_key)
        .ok_or_else(|| Error::BadRequest("invalid wireguard_public_key".into()))?;
    if body.host.as_deref().is_some_and(|host| !valid_host(host)) {
        return Err(Error::BadRequest("invalid wireguard host".into()));
    }
    let pool = state
        .wireguard
        .pool
        .as_ref()
        .ok_or(Error::Unavailable("wireguard pool not configured"))?;
    let psk_ring = state
        .wireguard
        .psk_keys
        .as_ref()
        .ok_or(Error::Unavailable("wireguard psk keys not configured"))?;
    let mut tx = state.pool.begin().await?;
    // User-first locking matches block and token minting; the pool lock then
    // serializes allocation across every user of the gateway's one pool.
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound)?;
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM api_tokens WHERE id = $1 AND user_id = $2 FOR SHARE",
    )
    .bind(body.token_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::NotFound)?;
    sqlx::query(POOL_LOCK).execute(&mut *tx).await?;
    let existing = sqlx::query_as::<_, PeerRow>(&format!(
        "SELECT {PEER_COLUMNS} FROM wireguard_peers WHERE public_key = $1 FOR UPDATE"
    ))
    .bind(&key)
    .fetch_optional(&mut *tx)
    .await?;
    let (status, row, psk_b64) = if let Some(existing) = existing {
        if existing.user_id != user_id {
            return Err(Error::Conflict("wireguard key in use"));
        }
        if existing.token_id != body.token_id && body.replace {
            let displaced = sqlx::query_scalar::<_, Uuid>(
                "DELETE FROM wireguard_peers WHERE token_id = $1 AND user_id = $2 AND id <> $3 RETURNING token_id",
            )
            .bind(body.token_id)
            .bind(user_id)
            .bind(existing.id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(displaced_token_id) = displaced {
                sqlx::query(
                    "INSERT INTO api_token_audit (token_id, action) VALUES ($1, 'wireguard_released')",
                )
                .bind(displaced_token_id)
                .execute(&mut *tx)
                .await?;
            }
        }
        let (sealed, psk_b64) = psk_ring.mint_and_seal(existing.id, &key)?;
        let row = sqlx::query_as::<_, PeerRow>(&format!(
            "UPDATE wireguard_peers SET token_id = $1, preshared_key_ciphertext = $2, updated_at = now() WHERE id = $3 RETURNING {PEER_COLUMNS}"
        ))
        .bind(body.token_id)
        .bind(sealed)
        .bind(existing.id)
        .fetch_one(&mut *tx)
        .await?;
        (StatusCode::OK, row, psk_b64)
    } else if body.replace {
        let existing_for_token = sqlx::query_as::<_, PeerRow>(&format!(
            "SELECT {PEER_COLUMNS} FROM wireguard_peers WHERE token_id = $1 AND user_id = $2 FOR UPDATE"
        ))
        .bind(body.token_id)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(existing_for_token) = existing_for_token {
            let (sealed, psk_b64) = psk_ring.mint_and_seal(existing_for_token.id, &key)?;
            let row = sqlx::query_as::<_, PeerRow>(&format!(
                "UPDATE wireguard_peers SET public_key = $1, preshared_key_ciphertext = $2, updated_at = now() WHERE id = $3 RETURNING {PEER_COLUMNS}"
            ))
            .bind(&key)
            .bind(sealed)
            .bind(existing_for_token.id)
            .fetch_one(&mut *tx)
            .await?;
            (StatusCode::OK, row, psk_b64)
        } else {
            let occupied = sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT address_v4, address_v6 FROM wireguard_peers",
            )
            .fetch_all(&mut *tx)
            .await?;
            let (v4, v6) = pool.allocate(&occupied)?;
            let peer_id = Uuid::new_v4();
            let (sealed, psk_b64) = psk_ring.mint_and_seal(peer_id, &key)?;
            let row = sqlx::query_as::<_, PeerRow>(&format!(
                "INSERT INTO wireguard_peers (id, user_id, token_id, public_key, address_v4, address_v6, preshared_key_ciphertext) VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {PEER_COLUMNS}"
            ))
            .bind(peer_id)
            .bind(user_id)
            .bind(body.token_id)
            .bind(&key)
            .bind(v4)
            .bind(v6)
            .bind(sealed)
            .fetch_one(&mut *tx)
            .await?;
            (StatusCode::CREATED, row, psk_b64)
        }
    } else {
        let occupied = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT address_v4, address_v6 FROM wireguard_peers",
        )
        .fetch_all(&mut *tx)
        .await?;
        let (v4, v6) = pool.allocate(&occupied)?;
        let peer_id = Uuid::new_v4();
        let (sealed, psk_b64) = psk_ring.mint_and_seal(peer_id, &key)?;
        let row = sqlx::query_as::<_, PeerRow>(&format!(
            "INSERT INTO wireguard_peers (id, user_id, token_id, public_key, address_v4, address_v6, preshared_key_ciphertext) VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {PEER_COLUMNS}"
        ))
        .bind(peer_id)
        .bind(user_id)
        .bind(body.token_id)
        .bind(&key)
        .bind(v4)
        .bind(v6)
        .bind(sealed)
        .fetch_one(&mut *tx)
        .await?;
        (StatusCode::CREATED, row, psk_b64)
    };
    sqlx::query("INSERT INTO api_token_audit (token_id, action) VALUES ($1, 'wireguard_enrolled')")
        .bind(body.token_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((status, Json(enrolled(row, body.host, psk_b64))))
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    /// The reader's ingress host id. It filters nothing and is echoed in the
    /// body, where an agent checks it against its own id.
    host: String,
}

pub(crate) async fn list(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
    headers: HeaderMap,
) -> Result<Response> {
    if !valid_host(&query.host) {
        return Err(Error::BadRequest("invalid wireguard host".into()));
    }
    let rows = sqlx::query_as::<_, (Uuid, String, String, Option<String>, Option<Vec<u8>>)>(
        "SELECT p.id, p.public_key, p.address_v4, p.address_v6, p.preshared_key_ciphertext FROM wireguard_peers p \
         JOIN api_tokens t ON t.id = p.token_id JOIN users u ON u.id = p.user_id \
         WHERE t.revoked_at IS NULL \
           AND (t.expires_at IS NULL OR t.expires_at > now()) AND u.blocked_at IS NULL \
         ORDER BY p.public_key COLLATE \"C\"",
    )
    .fetch_all(&state.pool)
    .await?;
    let mut peers = Vec::with_capacity(rows.len());
    for (id, public_key, v4, v6, ciphertext) in rows {
        let preshared_key = match ciphertext {
            None => None,
            Some(ct) => {
                let ring = state.wireguard.psk_keys.as_ref().ok_or_else(|| {
                    tracing::error!(
                        peer_id = %id,
                        "wireguard_peers holds an encrypted preshared key but WIREGUARD_PSK_KEYS is unset"
                    );
                    Error::Db(sqlx::Error::Decode(
                        "WIREGUARD_PSK_KEYS is required to decrypt wireguard_peers".into(),
                    ))
                })?;
                Some(ring.open(id, &public_key, &ct)?)
            }
        };
        peers.push(ActivePeer {
            public_key,
            allowed_ips: addresses(v4, v6),
            preshared_key,
        });
    }
    let body = serde_json::to_vec(&PeerList {
        host: query.host,
        peers,
    })
    .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    // The digest covers the echoed host with the peers, so a validator one host
    // id holds never matches the body another would get. PostgreSQL supplies
    // SHA-256 without a separate digest dependency in profile.
    let digest: String = sqlx::query_scalar("SELECT encode(sha256($1::bytea), 'hex')")
        .bind(&body)
        .fetch_one(&state.pool)
        .await?;
    let etag = format!("\"{digest}\"");
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        == Some(&etag)
    {
        Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response())
    } else {
        Ok((
            [
                (header::ETAG, etag),
                (header::CONTENT_TYPE, "application/json".to_string()),
            ],
            body,
        )
            .into_response())
    }
}

/// Release denied peers after their grace, auditing every deletion atomically.
pub async fn release_once(pool: &PgPool, grace: Duration) -> sqlx::Result<u64> {
    let mut tx = pool.begin().await?;
    // Release takes the pool lock so a sweep and an enrollment never interleave:
    // a sweep commits before an enrollment reads the peers, or deletes after
    // that enrollment commits. The delete does not rest on the lock. It joins
    // each peer to its token in one statement, and PostgreSQL rechecks that
    // join on a row that changed while the delete waited for it (READ
    // COMMITTED), so a peer an enrollment moved to a new token is skipped.
    sqlx::query(POOL_LOCK).execute(&mut *tx).await?;
    let released = sqlx::query(
        "WITH released AS (DELETE FROM wireguard_peers p USING api_tokens t, users u \
         WHERE p.token_id = t.id AND p.user_id = u.id \
           AND (t.revoked_at IS NOT NULL OR t.expires_at <= now() OR u.blocked_at IS NOT NULL) \
           AND GREATEST(p.updated_at, LEAST(t.revoked_at, \
               CASE WHEN t.expires_at <= now() THEN t.expires_at END, u.blocked_at)) \
               < now() - make_interval(secs => $1) \
         RETURNING p.token_id) \
         INSERT INTO api_token_audit (token_id, action) SELECT token_id, 'wireguard_released' FROM released",
    )
    .bind(grace.as_secs_f64())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(released)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PSK_KEY: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";

    #[test]
    fn configuration_defaults_and_rejects_malformed_values() {
        let default = Config::parse(None, None, None, None, None).unwrap();
        assert!(default.pool.is_none());
        assert!(default.psk_keys.is_none());
        assert_eq!(default.release_grace, Duration::from_secs(300));
        assert_eq!(
            Config::parse(None, None, None, Some("0"), None)
                .unwrap()
                .release_grace,
            Duration::ZERO
        );
        for (v4, v6, reserved, grace, psk_keys, variable) in [
            (
                Some("garbage"),
                None,
                None,
                None,
                Some(TEST_PSK_KEY),
                "WIREGUARD_POOL_V4",
            ),
            (
                Some("::/64"),
                None,
                None,
                None,
                Some(TEST_PSK_KEY),
                "WIREGUARD_POOL_V4",
            ),
            (
                Some("10.7.0.0/24"),
                Some("10.8.0.0/24"),
                None,
                None,
                Some(TEST_PSK_KEY),
                "WIREGUARD_POOL_V6",
            ),
            (
                None,
                Some("fd00::/64"),
                None,
                None,
                None,
                "WIREGUARD_POOL_V4",
            ),
            (
                Some("10.7.0.0/24"),
                None,
                Some("10.7.0.2,no"),
                None,
                Some(TEST_PSK_KEY),
                "WIREGUARD_POOL_RESERVED",
            ),
            (
                Some("10.7.0.0/24"),
                None,
                Some("10.7.0.2/32"),
                None,
                Some(TEST_PSK_KEY),
                "WIREGUARD_POOL_RESERVED",
            ),
            (
                Some("10.7.0.0/24"),
                None,
                None,
                None,
                None,
                "WIREGUARD_PSK_KEYS",
            ),
            (
                Some("10.7.0.0/24"),
                None,
                None,
                None,
                Some("short"),
                "WIREGUARD_PSK_KEYS",
            ),
            (
                None,
                None,
                None,
                Some("-1"),
                None,
                "WIREGUARD_RELEASE_GRACE_MINUTES",
            ),
            (
                None,
                None,
                None,
                Some("18446744073709551615"),
                None,
                "WIREGUARD_RELEASE_GRACE_MINUTES",
            ),
        ] {
            assert!(Config::parse(v4, v6, reserved, grace, psk_keys)
                .unwrap_err()
                .to_string()
                .contains(variable));
        }
    }

    #[test]
    fn psk_ring_seals_rotates_and_rejects_tampering_or_row_swaps() {
        let key_old = BASE64.encode([0x11u8; 32]);
        let key_new_hex = "22".repeat(32);
        let ring_old = PskRing::parse(&key_old).unwrap();
        let ring_overlap = PskRing::parse(&format!("{key_new_hex};{key_old}")).unwrap();
        let ring_new_only = PskRing::parse(&key_new_hex).unwrap();

        let peer_a = Uuid::from_u128(1);
        let peer_b = Uuid::from_u128(2);
        let pub_a = BASE64.encode([0xaa; 32]);
        let pub_b = BASE64.encode([0xbb; 32]);

        let (sealed_old, psk_a) = ring_old.mint_and_seal(peer_a, &pub_a).unwrap();
        assert_eq!(sealed_old.len(), PSK_ENVELOPE_LEN);
        let raw_psk = BASE64.decode(&psk_a).unwrap();
        assert_eq!(raw_psk.len(), 32);
        assert!(
            !sealed_old.windows(32).any(|w| w == raw_psk.as_slice()),
            "ciphertext must not contain raw PSK bytes"
        );

        // Overlap ring opens ciphertext sealed under old key, while new-only ring refuses it.
        assert_eq!(
            ring_overlap.open(peer_a, &pub_a, &sealed_old).unwrap(),
            psk_a
        );
        assert!(ring_new_only.open(peer_a, &pub_a, &sealed_old).is_err());

        // Overlap ring seals new ciphertexts under the first (new) key.
        let (sealed_new, psk_new) = ring_overlap.mint_and_seal(peer_a, &pub_a).unwrap();
        assert_eq!(
            ring_new_only.open(peer_a, &pub_a, &sealed_new).unwrap(),
            psk_new
        );
        assert!(ring_old.open(peer_a, &pub_a, &sealed_new).is_err());

        // Row swap (different peer_id or public_key) must fail AAD check.
        assert!(ring_overlap.open(peer_b, &pub_a, &sealed_new).is_err());
        assert!(ring_overlap.open(peer_a, &pub_b, &sealed_new).is_err());

        // Bit flip in nonce or tag must fail AEAD check.
        let mut tampered = sealed_new.clone();
        tampered[20] ^= 0x01;
        assert!(ring_overlap.open(peer_a, &pub_a, &tampered).is_err());

        // Duplicate keys, >2 keys, empty ring segments, and all-zero keys are rejected.
        for bad in [
            "",
            ";",
            &format!("{key_old};"),
            &format!("{key_old};{key_old}"),
            &format!("{key_old};{key_new_hex};{}", BASE64.encode([0x33; 32])),
            &"00".repeat(32),
            &BASE64.encode([0u8; 32]),
        ] {
            assert!(PskRing::parse(bad).is_err(), "accepted {bad:?}");
        }
        assert!(!format!("{ring_overlap:?}").contains(&key_old));
        assert!(!format!("{ring_overlap:?}").contains(&key_new_hex));
    }

    #[test]
    fn allocation_handles_small_pools_and_address_boundaries() {
        for network in ["0.0.0.0/32", "10.7.0.0/31", "255.255.255.255/32"] {
            let pool = Config::parse(Some(network), None, None, None, Some(TEST_PSK_KEY))
                .unwrap()
                .pool
                .unwrap();
            assert!(matches!(
                pool.allocate(&[]),
                Err(Error::Conflict("wireguard pool exhausted"))
            ));
        }
        for network in [
            "::/128",
            "fd00::/127",
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff/128",
        ] {
            let pool = Config::parse(
                Some("10.7.0.0/24"),
                Some(network),
                None,
                None,
                Some(TEST_PSK_KEY),
            )
            .unwrap()
            .pool
            .unwrap();
            assert!(matches!(
                pool.allocate(&[]),
                Err(Error::Conflict("wireguard pool exhausted"))
            ));
        }
        let pool = Config::parse(
            Some("255.255.255.252/30"),
            Some("ffff:ffff:ffff:ffff:ffff:ffff:ffff:fffc/126"),
            None,
            None,
            Some(TEST_PSK_KEY),
        )
        .unwrap()
        .pool
        .unwrap();
        assert_eq!(
            pool.allocate(&[]).unwrap(),
            (
                "255.255.255.254".into(),
                Some("ffff:ffff:ffff:ffff:ffff:ffff:ffff:fffe".into())
            )
        );
        assert_eq!(
            lowest_available(u128::MAX, u128::MAX, &BTreeSet::new()),
            Some(u128::MAX)
        );
        assert_eq!(
            lowest_available(u128::MAX, u128::MAX, &BTreeSet::from([u128::MAX])),
            None
        );
    }
}
