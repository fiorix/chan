//! Gateway discovery, devserver WireGuard enrollment, and persisted state.
//!
//! A headless devserver enrolls its own X25519 key with a gateway using its
//! existing `tunnel`-scoped PAT (`POST /devserver/v1/wireguard/enroll`). The
//! private key lives in an owner-only key file (`wireguard.key`, mode 0600)
//! while public enrollment metadata (gateway origin, token devserver id,
//! assigned addresses, routing policy, and ordered proxy ingresses) lives in
//! `gateway.json` (written atomically at mode 0600).

use std::collections::HashSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chan_wireguard::config::{
    encode_public_key, parse_public_key, Cidr, Config as WireguardConfig, Endpoint, Peer,
};
use chan_wireguard::x25519::{PublicKey, StaticSecret};
use serde::{Deserialize, Serialize};
use url::Url;
use zeroize::Zeroize;

const PERSISTED_VERSION: u32 = 1;
const DISCOVERY_PATH: &str = "/.well-known/chan-gateway";
const MAX_ERROR_BODY_BYTES: usize = 4096;

/// Stable devserver identifier derived from a tunnel PAT (lowercase hex
/// SHA-256). Single-sourced from `chan-tunnel-proto` so the CLI never
/// reimplements the digest.
pub fn devserver_id_from_token(token: &str) -> String {
    chan_tunnel_proto::gateway_assertion::devserver_id_from_token(token)
}

/// Default path for the devserver's WireGuard private key (`<chan_home>/devserver/wireguard.key`).
pub fn wireguard_key_path() -> PathBuf {
    chan_workspace::paths::config_dir()
        .join("devserver")
        .join("wireguard.key")
}

/// Default path for the devserver's WireGuard preshared key (`<chan_home>/devserver/wireguard.psk`).
pub fn wireguard_psk_path() -> PathBuf {
    psk_path_for_key(&wireguard_key_path())
}

/// Sibling `.psk` file path corresponding to a `wireguard.key` path.
pub fn psk_path_for_key(key_path: &Path) -> PathBuf {
    key_path.with_extension("psk")
}

/// Persist (or clear) the owner-only `.psk` file beside `key_path`.
pub fn write_preshared_key_file(key_path: &Path, preshared_key: Option<&[u8; 32]>) -> Result<()> {
    use base64::Engine as _;

    let psk_path = psk_path_for_key(key_path);
    match preshared_key {
        Some(psk) => {
            if *psk == [0u8; 32] {
                bail!("WireGuard preshared key must not be all zeros");
            }
            let mut text = base64::engine::general_purpose::STANDARD.encode(psk);
            text.push('\n');
            let res = crate::atomic_file::write(&psk_path, text.as_bytes(), Some(0o600))
                .with_context(|| format!("writing {}", psk_path.display()));
            text.zeroize();
            res
        }
        None => match std::fs::remove_file(&psk_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).with_context(|| format!("removing {}", psk_path.display())),
        },
    }
}

/// Read the optional owner-only `.psk` file beside `key_path`. An absent file
/// returns `Ok(None)` for pre-upgrade enrollments.
pub fn read_preshared_key_file(key_path: &Path) -> Result<Option<[u8; 32]>> {
    let psk_path = psk_path_for_key(key_path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::metadata(&psk_path) {
            Ok(meta) => {
                if meta.permissions().mode() & 0o077 != 0 {
                    bail!(
                        "{} is readable by the group or others (mode {:o}); narrow it first: chmod 600 {}",
                        psk_path.display(),
                        meta.permissions().mode() & 0o777,
                        psk_path.display()
                    );
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("reading {}", psk_path.display())),
        }
    }
    let mut text = match std::fs::read_to_string(&psk_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("reading {}", psk_path.display())),
    };
    let parsed = parse_canonical_preshared_key(text.trim_end_matches(['\r', '\n']))
        .with_context(|| format!("invalid WireGuard preshared key in {}", psk_path.display()));
    text.zeroize();
    parsed.map(Some)
}

/// Default path for the persisted gateway enrollment metadata (`<chan_home>/devserver/gateway.json`).
pub fn gateway_state_path() -> PathBuf {
    chan_workspace::paths::config_dir()
        .join("devserver")
        .join("gateway.json")
}

/// Canonicalize and validate a user-supplied gateway origin (e.g.
/// `https://gw.example.com`). Requires HTTPS outside loopback, no userinfo,
/// and no query or fragment.
pub fn validate_gateway_origin(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("gateway URL must not be empty");
    }
    let parsed = Url::parse(trimmed).with_context(|| format!("invalid gateway URL {trimmed:?}"))?;
    validate_origin_url(&parsed, "gateway URL")?;
    if !matches!(parsed.path(), "" | "/") {
        bail!("gateway URL must be an origin without a path: {trimmed:?}");
    }
    let origin = parsed.origin().ascii_serialization();
    Url::parse(&origin).context("canonicalizing gateway origin")
}

fn validate_origin_url(url: &Url, label: &str) -> Result<()> {
    if !url.username().is_empty() || url.password().is_some() {
        bail!("{label} must not contain userinfo");
    }
    if url.query().is_some() || url.fragment().is_some() {
        bail!("{label} must not contain a query or fragment");
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("{label} is missing a host"))?;
    match url.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_host(host) => Ok(()),
        "http" => bail!("{label} must use https:// outside loopback"),
        scheme => bail!("{label} has unsupported scheme {scheme:?}"),
    }
}

fn is_loopback_host(host: &str) -> bool {
    let host = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Validated view of `GET /.well-known/chan-gateway` for a devserver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredGateway {
    pub identity_origin: String,
    pub tunnel_url: String,
    pub wireguard: Option<DiscoveredWireguard>,
}

/// Validated `wireguard` section of gateway discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredWireguard {
    pub devserver_enrollment: bool,
    pub devserver_enroll_url: Option<Url>,
    pub ingress_addresses: Vec<IpAddr>,
    pub allowed_ips: Vec<String>,
    pub persistent_keepalive: Option<u16>,
    pub ingresses: Vec<PersistedIngress>,
}

/// One proxy node's WireGuard ingress persisted in `gateway.json` and passed
/// across the discovery/enrollment boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedIngress {
    pub id: String,
    pub endpoint: String,
    pub public_key: String,
}

/// Validated result of `POST /devserver/v1/wireguard/enroll`.
#[derive(Clone, PartialEq, Eq)]
pub struct EnrolledAnswer {
    pub tunnel_url: String,
    pub addresses: Vec<String>,
    pub allowed_ips: Vec<String>,
    pub ingress_addresses: Vec<IpAddr>,
    pub persistent_keepalive: Option<u16>,
    pub preshared_key: Option<[u8; 32]>,
    pub ingresses: Vec<PersistedIngress>,
}

impl std::fmt::Debug for EnrolledAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnrolledAnswer")
            .field("tunnel_url", &self.tunnel_url)
            .field("addresses", &self.addresses)
            .field("allowed_ips", &self.allowed_ips)
            .field("ingress_addresses", &self.ingress_addresses)
            .field("persistent_keepalive", &self.persistent_keepalive)
            .field(
                "preshared_key",
                &self.preshared_key.as_ref().map(|_| "<redacted>"),
            )
            .field("ingresses", &self.ingresses)
            .finish()
    }
}

impl Drop for EnrolledAnswer {
    fn drop(&mut self) {
        if let Some(psk) = self.preshared_key.as_mut() {
            psk.zeroize();
        }
    }
}

/// Public gateway enrollment state stored at `<chan_home>/devserver/gateway.json`.
/// Holds no secrets: the PAT stays in the caller's environment or 0600 unit,
/// and the WireGuard private key stays in `wireguard.key` (mode 0600).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedGatewayEnrollment {
    pub version: u32,
    pub gateway_origin: String,
    /// Lowercase hex SHA-256 of the PAT this enrollment belongs to.
    pub devserver_id: String,
    pub tunnel_url: String,
    /// Canonical base64 public half of `wireguard.key`.
    pub public_key: String,
    pub addresses: Vec<String>,
    pub allowed_ips: Vec<String>,
    pub ingress_addresses: Vec<IpAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistent_keepalive: Option<u16>,
    pub ingresses: Vec<PersistedIngress>,
}

/// One proxy node's parsed WireGuard ingress ready for `chan-wireguard`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrolledIngress {
    pub id: String,
    pub endpoint: Endpoint,
    pub public_key: PublicKey,
}

/// Runtime WireGuard enrollment handed from the CLI to `chan-server`.
/// `Debug` redacts `private_key` and `preshared_key` and never prints secret material.
pub struct EnrolledWireguard {
    pub gateway_origin: String,
    pub key_path: PathBuf,
    pub state_path: Option<PathBuf>,
    pub private_key: StaticSecret,
    pub preshared_key: Option<[u8; 32]>,
    pub addresses: Vec<Cidr>,
    pub allowed_ips: Vec<Cidr>,
    pub ingress_addresses: Vec<IpAddr>,
    pub persistent_keepalive: Option<u16>,
    pub ingresses: Vec<EnrolledIngress>,
    pub discovery_client: Option<reqwest::Client>,
}

impl Drop for EnrolledWireguard {
    fn drop(&mut self) {
        if let Some(psk) = self.preshared_key.as_mut() {
            psk.zeroize();
        }
    }
}

impl std::fmt::Debug for EnrolledWireguard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnrolledWireguard")
            .field("gateway_origin", &self.gateway_origin)
            .field("key_path", &self.key_path)
            .field("state_path", &self.state_path)
            .field("private_key", &"<redacted>")
            .field(
                "preshared_key",
                &self.preshared_key.as_ref().map(|_| "<redacted>"),
            )
            .field("addresses", &self.addresses)
            .field("allowed_ips", &self.allowed_ips)
            .field("ingress_addresses", &self.ingress_addresses)
            .field("persistent_keepalive", &self.persistent_keepalive)
            .field("ingresses", &self.ingresses)
            .finish()
    }
}

impl EnrolledWireguard {
    /// Build a `chan_wireguard::config::Config` for `ingress` using this
    /// enrollment's shared client key, preshared key, addresses, and routing policy.
    pub fn config_for(&self, ingress: &EnrolledIngress) -> WireguardConfig {
        WireguardConfig {
            private_key: StaticSecret::from(self.private_key.to_bytes()),
            addresses: self.addresses.clone(),
            mtu: None,
            peer: Peer {
                public_key: ingress.public_key,
                preshared_key: self.preshared_key,
                endpoint: ingress.endpoint.clone(),
                allowed_ips: self.allowed_ips.clone(),
                persistent_keepalive: self.persistent_keepalive,
            },
        }
    }
}

impl PersistedGatewayEnrollment {
    pub fn new(
        gateway_origin: &str,
        devserver_id: String,
        public_key: String,
        answer: &EnrolledAnswer,
    ) -> Self {
        Self {
            version: PERSISTED_VERSION,
            gateway_origin: gateway_origin.to_owned(),
            devserver_id,
            tunnel_url: answer.tunnel_url.clone(),
            public_key,
            addresses: answer.addresses.clone(),
            allowed_ips: answer.allowed_ips.clone(),
            ingress_addresses: answer.ingress_addresses.clone(),
            persistent_keepalive: answer.persistent_keepalive,
            ingresses: answer.ingresses.clone(),
        }
    }

    pub fn load(path: &Path) -> Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).with_context(|| format!("reading {}", path.display()));
            }
        };
        let parsed: Self =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        parsed
            .validate()
            .with_context(|| format!("validating {}", path.display()))?;
        Ok(Some(parsed))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let bytes =
            serde_json::to_vec_pretty(self).context("serializing devserver gateway enrollment")?;
        crate::atomic_file::write(path, &bytes, Some(0o600))
            .with_context(|| format!("writing {}", path.display()))
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != PERSISTED_VERSION {
            bail!("unsupported gateway enrollment version {}", self.version);
        }
        validate_gateway_origin(&self.gateway_origin)?;
        validate_tunnel_url(&self.tunnel_url)?;
        if !is_canonical_base64_key(&self.public_key) {
            bail!("invalid enrolled public_key");
        }
        validate_addresses(&self.addresses)?;
        let allowed = validate_allowed_ips(&self.allowed_ips)?;
        validate_ingress_addresses(&self.ingress_addresses, &allowed)?;
        if self.persistent_keepalive == Some(0) {
            bail!("persistent_keepalive must be positive when set");
        }
        validate_ingresses(&self.ingresses)?;
        Ok(())
    }

    /// Update the public ingress list and routing policy from fresh gateway
    /// discovery without touching the client's key or assigned addresses.
    /// Returns `true` if anything changed.
    pub fn reconcile_discovery(
        &mut self,
        tunnel_url: &str,
        wireguard: &DiscoveredWireguard,
    ) -> Result<bool> {
        validate_tunnel_url(tunnel_url)?;
        let allowed = validate_allowed_ips(&wireguard.allowed_ips)?;
        validate_ingress_addresses(&wireguard.ingress_addresses, &allowed)?;
        validate_ingresses(&wireguard.ingresses)?;
        let changed = self.tunnel_url != tunnel_url
            || self.allowed_ips != wireguard.allowed_ips
            || self.ingress_addresses != wireguard.ingress_addresses
            || self.persistent_keepalive != wireguard.persistent_keepalive
            || self.ingresses != wireguard.ingresses;
        if changed {
            self.tunnel_url = tunnel_url.to_owned();
            self.allowed_ips = wireguard.allowed_ips.clone();
            self.ingress_addresses = wireguard.ingress_addresses.clone();
            self.persistent_keepalive = wireguard.persistent_keepalive;
            self.ingresses = wireguard.ingresses.clone();
        }
        Ok(changed)
    }

    /// Convert persisted metadata + the owner-only private key into a runtime
    /// [`EnrolledWireguard`], verifying that the private key matches the
    /// enrolled public key.
    pub fn into_enrolled_wireguard(
        &self,
        key_path: PathBuf,
        private_key: StaticSecret,
        state_path: Option<PathBuf>,
        discovery_client: Option<reqwest::Client>,
    ) -> Result<EnrolledWireguard> {
        self.validate()?;
        let actual_public = encode_public_key(&PublicKey::from(&private_key));
        if actual_public != self.public_key {
            bail!(
                "WireGuard key {} does not match enrolled public key; re-run `chan devserver enroll --gateway {}`",
                key_path.display(),
                self.gateway_origin
            );
        }
        let preshared_key = read_preshared_key_file(&key_path)?;
        let addresses = validate_addresses(&self.addresses)?;
        let allowed_ips = validate_allowed_ips(&self.allowed_ips)?;
        let ingresses = parse_ingresses(&self.ingresses)?;
        Ok(EnrolledWireguard {
            gateway_origin: self.gateway_origin.clone(),
            key_path,
            state_path,
            private_key,
            preshared_key,
            addresses,
            allowed_ips,
            ingress_addresses: self.ingress_addresses.clone(),
            persistent_keepalive: self.persistent_keepalive,
            ingresses,
            discovery_client,
        })
    }

    /// Build a single-peer wg-quick [`WireguardConfig`] for the first ingress
    /// (for `--write-config FILE`).
    pub fn to_wg_quick_config(
        &self,
        private_key: &StaticSecret,
        preshared_key: Option<[u8; 32]>,
    ) -> Result<WireguardConfig> {
        self.validate()?;
        let actual_public = encode_public_key(&PublicKey::from(private_key));
        if actual_public != self.public_key {
            bail!("WireGuard private key does not match enrolled public key");
        }
        let addresses = validate_addresses(&self.addresses)?;
        let allowed_ips = validate_allowed_ips(&self.allowed_ips)?;
        let ingresses = parse_ingresses(&self.ingresses)?;
        let first = ingresses
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("enrollment has no WireGuard ingresses"))?;
        Ok(WireguardConfig {
            private_key: StaticSecret::from(private_key.to_bytes()),
            addresses,
            mtu: None,
            peer: Peer {
                public_key: first.public_key,
                preshared_key,
                endpoint: first.endpoint,
                allowed_ips,
                persistent_keepalive: self.persistent_keepalive,
            },
        })
    }
}

/// Fetch and validate `GET {gateway_origin}/.well-known/chan-gateway`.
pub async fn fetch_discovery(
    client: &reqwest::Client,
    gateway_origin: &Url,
) -> Result<DiscoveredGateway> {
    let url = gateway_origin
        .join(DISCOVERY_PATH)
        .context("building discovery URL")?;
    let response = client
        .get(url.clone())
        .send()
        .await
        .with_context(|| format!("fetching {url}"))?;
    let status = response.status();
    if !status.is_success() {
        let detail = read_error_detail(response).await;
        bail!("gateway discovery {url} failed with HTTP {status}{detail}");
    }
    let raw: RawGatewayDiscovery = response
        .json()
        .await
        .with_context(|| format!("decoding gateway discovery from {url}"))?;
    validate_discovery(raw, gateway_origin)
}

/// Call `POST {enroll_url}` with a `tunnel`-scoped PAT and X25519 public key.
pub async fn enroll_devserver(
    client: &reqwest::Client,
    enroll_url: &Url,
    token: &str,
    public_key: &str,
    replace: bool,
) -> Result<EnrolledAnswer> {
    if !is_canonical_base64_key(public_key) {
        bail!("invalid WireGuard public key");
    }
    let mut body = serde_json::json!({
        "wireguard_public_key": public_key,
    });
    if replace {
        body["replace"] = serde_json::json!(true);
    }
    let response = client
        .post(enroll_url.clone())
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("calling {enroll_url}"))?;
    let status = response.status();
    if !status.is_success() {
        let message = read_error_message(response).await;
        return Err(enroll_http_error(status, message.as_deref()));
    }
    let raw: RawDevserverEnrollResponse = response
        .json()
        .await
        .with_context(|| format!("decoding enrollment response from {enroll_url}"))?;
    validate_enroll_response(raw)
}

fn enroll_http_error(status: reqwest::StatusCode, message: Option<&str>) -> anyhow::Error {
    match status {
        reqwest::StatusCode::UNAUTHORIZED => anyhow::anyhow!(
            "gateway rejected the tunnel token (expired, revoked, blocked, or missing `tunnel` scope)"
        ),
        reqwest::StatusCode::CONFLICT => match message {
            Some("conflict") => anyhow::anyhow!(
                "gateway refused enrollment: this tunnel token already has another WireGuard key enrolled \
                 (pass --rotate-key to replace it, or mint a separate token for this machine)"
            ),
            Some(msg) => anyhow::anyhow!("gateway refused WireGuard enrollment (HTTP 409): {msg}"),
            None => anyhow::anyhow!("gateway refused WireGuard enrollment (HTTP 409)"),
        },
        reqwest::StatusCode::BAD_REQUEST => match message {
            Some(msg) => anyhow::anyhow!("gateway rejected WireGuard enrollment: {msg}"),
            None => anyhow::anyhow!("gateway rejected WireGuard enrollment (HTTP 400)"),
        },
        other => match message {
            Some(msg) => anyhow::anyhow!("gateway WireGuard enrollment failed (HTTP {other}): {msg}"),
            None => anyhow::anyhow!("gateway WireGuard enrollment failed (HTTP {other})"),
        },
    }
}

async fn read_error_message(response: reqwest::Response) -> Option<String> {
    let bytes = response.bytes().await.ok()?;
    let slice = &bytes[..bytes.len().min(MAX_ERROR_BODY_BYTES)];
    let json: serde_json::Value = serde_json::from_slice(slice).ok()?;
    let raw = json.get("error")?.as_str()?;
    let clean: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned();
    (!clean.is_empty()).then_some(clean)
}

async fn read_error_detail(response: reqwest::Response) -> String {
    match read_error_message(response).await {
        Some(msg) => format!(": {msg}"),
        None => String::new(),
    }
}

#[derive(Deserialize)]
struct RawGatewayDiscovery {
    kind: String,
    api_version: u32,
    identity_origin: String,
    tunnel_url: String,
    #[serde(default)]
    wireguard: Option<RawWireguardDiscovery>,
}

#[derive(Deserialize)]
struct RawWireguardDiscovery {
    #[serde(default)]
    devserver_enrollment: bool,
    #[serde(default)]
    devserver_enroll_url: Option<String>,
    endpoint: String,
    public_key: String,
    #[serde(default)]
    ingress_addresses: Option<Vec<IpAddr>>,
    #[serde(default)]
    allowed_ips: Option<Vec<String>>,
    #[serde(default)]
    persistent_keepalive: Option<u16>,
    #[serde(default)]
    ingresses: Option<Vec<RawDiscoveryIngress>>,
}

#[derive(Deserialize)]
struct RawDiscoveryIngress {
    id: String,
    endpoint: String,
    public_key: String,
    #[serde(default)]
    hosts: Vec<RawHostRoute>,
}

#[derive(Deserialize)]
struct RawHostRoute {
    #[serde(default)]
    addresses: Vec<IpAddr>,
}

#[derive(Deserialize)]
struct RawDevserverEnrollResponse {
    tunnel_url: String,
    #[serde(default)]
    ingress_addresses: Option<Vec<IpAddr>>,
    wireguard: RawWireguardParameters,
}

#[derive(Deserialize)]
struct RawWireguardParameters {
    server_public_key: String,
    endpoint: String,
    addresses: Vec<String>,
    allowed_ips: Vec<String>,
    #[serde(default)]
    persistent_keepalive: Option<u16>,
    #[serde(default)]
    preshared_key: Option<String>,
    #[serde(default)]
    hosts: Vec<RawHostRoute>,
    #[serde(default)]
    ingresses: Option<Vec<RawParameterIngress>>,
}

impl Drop for RawWireguardParameters {
    fn drop(&mut self) {
        if let Some(psk) = self.preshared_key.as_mut() {
            psk.zeroize();
        }
    }
}

#[derive(Deserialize)]
struct RawParameterIngress {
    id: String,
    endpoint: String,
    server_public_key: String,
    #[serde(default)]
    hosts: Vec<RawHostRoute>,
}

fn validate_discovery(
    raw: RawGatewayDiscovery,
    expected_origin: &Url,
) -> Result<DiscoveredGateway> {
    if raw.kind != "chan-gateway" {
        bail!(
            "discovery document is not a chan-gateway (kind={:?})",
            raw.kind
        );
    }
    if raw.api_version != 1 {
        bail!(
            "unsupported chan-gateway discovery api_version {}",
            raw.api_version
        );
    }
    let expected = expected_origin.origin().ascii_serialization();
    if raw.identity_origin != expected {
        bail!(
            "gateway discovery identity_origin {:?} does not match {:?}",
            raw.identity_origin,
            expected
        );
    }
    validate_tunnel_url(&raw.tunnel_url)?;
    let wireguard = raw
        .wireguard
        .map(|wg| validate_wireguard_discovery(wg, expected_origin))
        .transpose()?;
    Ok(DiscoveredGateway {
        identity_origin: raw.identity_origin,
        tunnel_url: raw.tunnel_url,
        wireguard,
    })
}

fn validate_wireguard_discovery(
    raw: RawWireguardDiscovery,
    expected_origin: &Url,
) -> Result<DiscoveredWireguard> {
    if raw.persistent_keepalive == Some(0) {
        bail!("gateway discovery wireguard.persistent_keepalive must be positive");
    }
    if !is_canonical_base64_key(&raw.public_key) {
        bail!("gateway discovery wireguard.public_key is invalid");
    }
    Endpoint::parse(&raw.endpoint)
        .map_err(|e| anyhow::anyhow!("gateway discovery wireguard.endpoint: {e}"))?;

    let devserver_enroll_url = raw
        .devserver_enroll_url
        .as_deref()
        .map(|raw_url| {
            let parsed = Url::parse(raw_url).context("invalid devserver_enroll_url")?;
            validate_origin_url(&parsed, "devserver_enroll_url")?;
            if parsed.origin() != expected_origin.origin() {
                bail!("gateway discovery devserver_enroll_url is not same-origin with gateway");
            }
            Ok(parsed)
        })
        .transpose()?;

    let allowed_raw = raw
        .allowed_ips
        .ok_or_else(|| anyhow::anyhow!("gateway discovery wireguard is missing allowed_ips"))?;
    let allowed = validate_allowed_ips(&allowed_raw)?;

    let mut fallback_addresses: Vec<IpAddr> = Vec::new();
    let ingresses = match raw.ingresses {
        Some(list) if !list.is_empty() => {
            if let Some(first_host) = list[0].hosts.first() {
                fallback_addresses = first_host.addresses.clone();
            }
            list.into_iter()
                .map(|entry| PersistedIngress {
                    id: entry.id,
                    endpoint: entry.endpoint,
                    public_key: entry.public_key,
                })
                .collect()
        }
        Some(_) => bail!("gateway discovery wireguard.ingresses is empty"),
        None => vec![PersistedIngress {
            id: "default".to_owned(),
            endpoint: raw.endpoint,
            public_key: raw.public_key,
        }],
    };
    validate_ingresses(&ingresses)?;

    let ingress_addresses = raw.ingress_addresses.unwrap_or(fallback_addresses);
    validate_ingress_addresses(&ingress_addresses, &allowed)?;

    Ok(DiscoveredWireguard {
        devserver_enrollment: raw.devserver_enrollment,
        devserver_enroll_url,
        ingress_addresses,
        allowed_ips: allowed_raw,
        persistent_keepalive: raw.persistent_keepalive,
        ingresses,
    })
}

fn validate_enroll_response(raw: RawDevserverEnrollResponse) -> Result<EnrolledAnswer> {
    validate_tunnel_url(&raw.tunnel_url)?;
    let wg = raw.wireguard;
    if wg.persistent_keepalive == Some(0) {
        bail!("enrollment wireguard.persistent_keepalive must be positive");
    }
    let preshared_key = wg
        .preshared_key
        .as_deref()
        .map(parse_canonical_preshared_key)
        .transpose()
        .context("enrollment wireguard.preshared_key")?;
    validate_addresses(&wg.addresses)?;
    let allowed = validate_allowed_ips(&wg.allowed_ips)?;

    let mut fallback_addresses: Vec<IpAddr> = wg
        .hosts
        .first()
        .map(|h| h.addresses.clone())
        .unwrap_or_default();
    let ingresses = match &wg.ingresses {
        Some(list) if !list.is_empty() => {
            if fallback_addresses.is_empty() {
                if let Some(first_host) = list[0].hosts.first() {
                    fallback_addresses = first_host.addresses.clone();
                }
            }
            list.iter()
                .map(|entry| PersistedIngress {
                    id: entry.id.clone(),
                    endpoint: entry.endpoint.clone(),
                    public_key: entry.server_public_key.clone(),
                })
                .collect()
        }
        Some(_) => bail!("enrollment wireguard.ingresses is empty"),
        None => vec![PersistedIngress {
            id: "default".to_owned(),
            endpoint: wg.endpoint.clone(),
            public_key: wg.server_public_key.clone(),
        }],
    };
    validate_ingresses(&ingresses)?;

    let ingress_addresses = raw.ingress_addresses.unwrap_or(fallback_addresses);
    validate_ingress_addresses(&ingress_addresses, &allowed)?;

    Ok(EnrolledAnswer {
        tunnel_url: raw.tunnel_url,
        addresses: wg.addresses.clone(),
        allowed_ips: wg.allowed_ips.clone(),
        ingress_addresses,
        persistent_keepalive: wg.persistent_keepalive,
        preshared_key,
        ingresses,
    })
}

fn validate_tunnel_url(raw: &str) -> Result<()> {
    let url = Url::parse(raw).with_context(|| format!("invalid tunnel_url {raw:?}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("tunnel_url must not contain userinfo");
    }
    if url.host_str().is_none() {
        bail!("tunnel_url is missing a host");
    }
    match url.scheme() {
        "https" | "http" => Ok(()),
        scheme => bail!("tunnel_url has unsupported scheme {scheme:?}"),
    }
}

fn validate_addresses(raw: &[String]) -> Result<Vec<Cidr>> {
    if raw.is_empty() {
        bail!("WireGuard enrollment has no assigned addresses");
    }
    raw.iter()
        .map(|item| {
            Cidr::parse(item).map_err(|e| anyhow::anyhow!("invalid WireGuard address: {e}"))
        })
        .collect()
}

fn validate_allowed_ips(raw: &[String]) -> Result<Vec<Cidr>> {
    if raw.is_empty() {
        bail!("WireGuard enrollment has no allowed_ips");
    }
    raw.iter()
        .map(|item| {
            Cidr::parse(item).map_err(|e| anyhow::anyhow!("invalid WireGuard allowed_ips: {e}"))
        })
        .collect()
}

fn validate_ingress_addresses(addresses: &[IpAddr], allowed: &[Cidr]) -> Result<()> {
    if addresses.is_empty() {
        bail!("WireGuard enrollment has no ingress_addresses");
    }
    for addr in addresses {
        if !allowed.iter().any(|cidr| cidr.contains(*addr)) {
            bail!("WireGuard ingress address {addr} is outside allowed_ips");
        }
    }
    Ok(())
}

fn validate_ingresses(ingresses: &[PersistedIngress]) -> Result<()> {
    parse_ingresses(ingresses).map(|_| ())
}

fn parse_ingresses(ingresses: &[PersistedIngress]) -> Result<Vec<EnrolledIngress>> {
    if ingresses.is_empty() {
        bail!("WireGuard enrollment has no ingresses");
    }
    let mut seen = HashSet::with_capacity(ingresses.len());
    let mut parsed = Vec::with_capacity(ingresses.len());
    for entry in ingresses {
        if !valid_ingress_id(&entry.id) {
            bail!("invalid WireGuard ingress id {:?}", entry.id);
        }
        if !seen.insert(entry.id.as_str()) {
            bail!("duplicate WireGuard ingress id {:?}", entry.id);
        }
        if !is_canonical_base64_key(&entry.public_key) {
            bail!("WireGuard ingress {:?} has invalid public_key", entry.id);
        }
        let public_key = parse_public_key(&entry.public_key)
            .map_err(|e| anyhow::anyhow!("WireGuard ingress {:?} public_key: {e}", entry.id))?;
        let endpoint = Endpoint::parse(&entry.endpoint)
            .map_err(|e| anyhow::anyhow!("WireGuard ingress {:?} endpoint: {e}", entry.id))?;
        parsed.push(EnrolledIngress {
            id: entry.id.clone(),
            endpoint,
            public_key,
        });
    }
    Ok(parsed)
}

fn valid_ingress_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 63
        && !id.starts_with('-')
        && !id.ends_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_canonical_base64_key(value: &str) -> bool {
    use base64::Engine as _;
    value.len() == 44
        && base64::engine::general_purpose::STANDARD
            .decode(value)
            .ok()
            .is_some_and(|bytes| {
                bytes.len() == 32
                    && base64::engine::general_purpose::STANDARD.encode(&bytes) == value
            })
}

fn parse_canonical_preshared_key(value: &str) -> Result<[u8; 32]> {
    use base64::Engine as _;
    if value.len() != 44 {
        bail!("must be 44-character standard base64");
    }
    let mut decoded = base64::engine::general_purpose::STANDARD
        .decode(value)
        .map_err(|_| anyhow::anyhow!("invalid base64"))?;
    if decoded.len() != 32 || base64::engine::general_purpose::STANDARD.encode(&decoded) != value {
        decoded.zeroize();
        bail!("must be canonical standard base64 for 32 bytes");
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&decoded);
    decoded.zeroize();
    if out == [0u8; 32] {
        bail!("must not be all zeros");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chan_wireguard::config::generate_keypair;

    fn sample_key(byte: u8) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode([byte; 32])
    }

    #[test]
    fn validate_gateway_origin_enforces_https_outside_loopback() {
        assert_eq!(
            validate_gateway_origin("https://gw.example.com/")
                .unwrap()
                .as_str(),
            "https://gw.example.com/"
        );
        assert_eq!(
            validate_gateway_origin("http://127.0.0.1:7000")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:7000/"
        );
        assert_eq!(
            validate_gateway_origin("http://localhost:7000")
                .unwrap()
                .as_str(),
            "http://localhost:7000/"
        );
        for bad in [
            "",
            "http://gw.example.com",
            "https://user:pass@gw.example.com",
            "https://gw.example.com/path",
            "https://gw.example.com?a=1",
            "ftp://gw.example.com",
        ] {
            assert!(validate_gateway_origin(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn persisted_enrollment_round_trips_validates_and_builds_wg_quick_config() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("gateway.json");
        let key_path = dir.path().join("wireguard.key");
        let (secret, public) = generate_keypair();
        let pub_b64 = encode_public_key(&public);

        let answer = EnrolledAnswer {
            tunnel_url: "https://proxy.example.com/v1/tunnel".into(),
            addresses: vec!["10.7.0.23/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            ingress_addresses: vec!["10.7.0.1".parse().unwrap()],
            persistent_keepalive: Some(25),
            preshared_key: Some([0x42; 32]),
            ingresses: vec![
                PersistedIngress {
                    id: "p1".into(),
                    endpoint: "p1.proxy.example.com:51820".into(),
                    public_key: sample_key(1),
                },
                PersistedIngress {
                    id: "p2".into(),
                    endpoint: "p2.proxy.example.com:51820".into(),
                    public_key: sample_key(2),
                },
            ],
        };
        let persisted = PersistedGatewayEnrollment::new(
            "https://gw.example.com",
            devserver_id_from_token("chan_pat_example"),
            pub_b64.clone(),
            &answer,
        );
        persisted.save(&state_path).unwrap();
        write_preshared_key_file(&key_path, answer.preshared_key.as_ref()).unwrap();
        let loaded = PersistedGatewayEnrollment::load(&state_path)
            .unwrap()
            .unwrap();
        assert_eq!(loaded, persisted);
        assert!(!std::fs::read_to_string(&state_path)
            .unwrap()
            .contains(&sample_key(0x42)));

        let wg = loaded
            .to_wg_quick_config(&secret, answer.preshared_key)
            .unwrap();
        assert_eq!(encode_public_key(&wg.public_key()), pub_b64);
        assert_eq!(wg.peer.endpoint.to_string(), "p1.proxy.example.com:51820");
        assert_eq!(wg.peer.preshared_key, Some([0x42; 32]));

        let enrolled = loaded
            .into_enrolled_wireguard(key_path, secret, Some(state_path), None)
            .unwrap();
        assert_eq!(enrolled.ingresses.len(), 2);
        assert_eq!(enrolled.preshared_key, Some([0x42; 32]));
        let debug = format!("{enrolled:?}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(!debug.contains(&sample_key(0x42)));

        // Wrong private key is refused loudly.
        let (other_secret, _) = generate_keypair();
        assert!(loaded.to_wg_quick_config(&other_secret, None).is_err());
    }

    #[test]
    fn discovery_rejects_cross_origin_enroll_url_and_out_of_range_ingress_ip() {
        let origin = Url::parse("https://gw.example.com").unwrap();
        let cross_origin: RawGatewayDiscovery = serde_json::from_value(serde_json::json!({
            "kind": "chan-gateway",
            "api_version": 1,
            "identity_origin": "https://gw.example.com",
            "tunnel_url": "https://proxy.example.com/v1/tunnel",
            "wireguard": {
                "devserver_enrollment": true,
                "devserver_enroll_url": "https://evil.example.com/devserver/v1/wireguard/enroll",
                "endpoint": "p1.proxy.example.com:51820",
                "public_key": sample_key(1),
                "ingress_addresses": ["10.7.0.1"],
                "allowed_ips": ["10.7.0.1/32"],
                "ingresses": [
                    {"id": "p1", "endpoint": "p1.proxy.example.com:51820", "public_key": sample_key(1)}
                ]
            }
        }))
        .unwrap();
        assert!(validate_discovery(cross_origin, &origin).is_err());

        let out_of_range: RawGatewayDiscovery = serde_json::from_value(serde_json::json!({
            "kind": "chan-gateway",
            "api_version": 1,
            "identity_origin": "https://gw.example.com",
            "tunnel_url": "https://proxy.example.com/v1/tunnel",
            "wireguard": {
                "devserver_enrollment": true,
                "devserver_enroll_url": "https://gw.example.com/devserver/v1/wireguard/enroll",
                "endpoint": "p1.proxy.example.com:51820",
                "public_key": sample_key(1),
                "ingress_addresses": ["10.9.9.9"],
                "allowed_ips": ["10.7.0.1/32"],
                "ingresses": [
                    {"id": "p1", "endpoint": "p1.proxy.example.com:51820", "public_key": sample_key(1)}
                ]
            }
        }))
        .unwrap();
        assert!(validate_discovery(out_of_range, &origin).is_err());
    }
}
