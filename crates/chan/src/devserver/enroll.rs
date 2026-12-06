use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chan_server::devserver_gateway::{
    devserver_id_from_token, enroll_devserver, fetch_discovery, gateway_state_path,
    validate_gateway_origin, wireguard_key_path, write_preshared_key_file,
    PersistedGatewayEnrollment, PersistedIngress,
};
use chan_wireguard::config::{
    encode_public_key, generate_keypair, read_private_key_file, write_private_key_file,
};
use chan_wireguard::x25519::{PublicKey, StaticSecret};
use serde::Serialize;

const GATEWAY_HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Result of resolving a `--tunnel-gateway` (or matching persisted `gateway.json`)
/// into a concrete tunnel URL plus optional enrolled WireGuard connector config.
pub(super) struct ResolvedGatewayTunnel {
    pub tunnel_url: String,
    pub wireguard: Option<chan_server::DevserverWireguard>,
}

/// JSON summary emitted by `chan devserver enroll --json`. Carries public
/// enrollment metadata only; never includes the private key or tunnel PAT.
#[derive(Debug, Serialize)]
struct EnrollSummary<'a> {
    gateway_origin: &'a str,
    tunnel_url: &'a str,
    public_key: &'a str,
    addresses: &'a [String],
    allowed_ips: &'a [String],
    ingress_addresses: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    persistent_keepalive: Option<u16>,
    ingresses: &'a [PersistedIngress],
    key_path: PathBuf,
    state_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    written_config: Option<PathBuf>,
}

/// `chan devserver enroll --gateway URL [--rotate-key] [--write-config FILE] [--json]`.
pub(super) async fn cmd_devserver_enroll(
    gateway: String,
    tunnel_token: Option<String>,
    rotate_key: bool,
    write_config: Option<PathBuf>,
    json: bool,
) -> Result<()> {
    let token = tunnel_token.filter(|t| !t.trim().is_empty()).context(
        "chan devserver enroll: requires a tunnel PAT (--tunnel-token or CHAN_TUNNEL_TOKEN)",
    )?;
    if std::env::var("CHAN_TUNNEL_TOKEN").ok().as_deref() != Some(token.as_str()) {
        eprintln!(
            "WARNING: --tunnel-token is visible in `ps` output. \
             Prefer CHAN_TUNNEL_TOKEN env var instead."
        );
    }
    let client = crate::http_client::explicit_url(GATEWAY_HTTP_TIMEOUT)
        .context("building HTTP client for gateway enrollment")?;
    let key_path = wireguard_key_path();
    let state_path = gateway_state_path();
    let persisted = enroll_with_client(
        &client,
        &gateway,
        &token,
        rotate_key,
        write_config.as_deref(),
        &key_path,
        &state_path,
    )
    .await?;

    if json {
        let summary = EnrollSummary {
            gateway_origin: &persisted.gateway_origin,
            tunnel_url: &persisted.tunnel_url,
            public_key: &persisted.public_key,
            addresses: &persisted.addresses,
            allowed_ips: &persisted.allowed_ips,
            ingress_addresses: persisted
                .ingress_addresses
                .iter()
                .map(ToString::to_string)
                .collect(),
            persistent_keepalive: persisted.persistent_keepalive,
            ingresses: &persisted.ingresses,
            key_path,
            state_path,
            written_config: write_config,
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&summary).context("serializing enrollment summary")?
        );
    } else {
        let ingresses = persisted
            .ingresses
            .iter()
            .map(|entry| format!("{} ({})", entry.id, entry.endpoint))
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "chan devserver: enrolled WireGuard key with {}",
            persisted.gateway_origin
        );
        println!("  public key:  {}", persisted.public_key);
        println!("  addresses:   {}", persisted.addresses.join(", "));
        println!("  tunnel url:  {}", persisted.tunnel_url);
        println!("  ingresses:   {ingresses}");
        println!("  key file:    {}", key_path.display());
        println!("  state file:  {}", state_path.display());
        if let Some(path) = &write_config {
            println!("  wg config:   {}", path.display());
        }
    }
    Ok(())
}

async fn enroll_with_client(
    client: &reqwest::Client,
    gateway: &str,
    token: &str,
    rotate_key: bool,
    write_config: Option<&Path>,
    key_path: &Path,
    state_path: &Path,
) -> Result<PersistedGatewayEnrollment> {
    let origin = validate_gateway_origin(gateway)
        .map_err(|e| anyhow::anyhow!("chan devserver enroll: --gateway {e}"))?;
    let origin_str = origin.origin().ascii_serialization();
    let discovered = fetch_discovery(client, &origin).await?;
    let Some(wg) = discovered.wireguard else {
        bail!(
            "chan devserver enroll: gateway {origin_str} does not advertise WireGuard enrollment"
        );
    };
    let enroll_url = match (wg.devserver_enrollment, wg.devserver_enroll_url.as_ref()) {
        (true, Some(url)) => url,
        _ => bail!(
            "chan devserver enroll: gateway {origin_str} does not advertise devserver WireGuard enrollment"
        ),
    };

    // Never overwrite an existing key until the gateway has accepted the new
    // one: a failed --rotate-key must leave a working key intact on disk.
    let (secret, public_key, write_key) = load_or_generate_keypair(key_path, rotate_key)?;
    let public_b64 = encode_public_key(&public_key);
    let answer = enroll_devserver(client, enroll_url, token, &public_b64, rotate_key).await?;

    if write_key {
        write_private_key_file(key_path, &secret)
            .with_context(|| format!("writing WireGuard private key {}", key_path.display()))?;
    }
    write_preshared_key_file(key_path, answer.preshared_key.as_ref())?;
    let persisted = PersistedGatewayEnrollment::new(
        &origin_str,
        devserver_id_from_token(token),
        public_b64,
        &answer,
    );
    persisted.save(state_path)?;

    if let Some(config_path) = write_config {
        if let Some(parent) = config_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let wg_config = persisted.to_wg_quick_config(&secret, answer.preshared_key)?;
        chan_wireguard::config::write_file(config_path, &wg_config)
            .with_context(|| format!("writing WireGuard config {}", config_path.display()))?;
    }

    Ok(persisted)
}

/// If `<CHAN_HOME>/devserver/gateway.json` exists and belongs to `token`,
/// return its canonical gateway origin. Used when a user ran
/// `chan devserver enroll --gateway URL` and then starts the devserver with
/// only `CHAN_TUNNEL_TOKEN` (no `--tunnel-url` or `--gateway`).
pub(super) fn matching_persisted_gateway_origin(token: &str) -> Option<String> {
    matching_persisted_gateway_origin_at(&gateway_state_path(), token)
}

fn matching_persisted_gateway_origin_at(state_path: &Path, token: &str) -> Option<String> {
    let persisted = PersistedGatewayEnrollment::load(state_path)
        .ok()
        .flatten()?;
    (persisted.devserver_id == devserver_id_from_token(token)).then_some(persisted.gateway_origin)
}

/// Discover/enroll or reconcile a gateway-backed tunnel for `run` / `start` /
/// `restart` / `join`. Survives a temporary discovery outage when a matching
/// persisted enrollment + key already exist on disk.
pub(super) async fn resolve_gateway_tunnel(
    gateway: &str,
    token: &str,
    explicit_tunnel_url: Option<String>,
) -> Result<ResolvedGatewayTunnel> {
    let client = crate::http_client::explicit_url(GATEWAY_HTTP_TIMEOUT)
        .context("building HTTP client for gateway discovery")?;
    resolve_gateway_tunnel_with(
        &client,
        gateway,
        token,
        explicit_tunnel_url,
        &wireguard_key_path(),
        &gateway_state_path(),
        Some(client.clone()),
    )
    .await
}

/// Used by the detached `--service=chan` daemon child: its parent already
/// enrolled/reconciled the gateway before spawning, so load the matching
/// persisted enrollment directly without paying a second startup round-trip,
/// falling back to [`resolve_gateway_tunnel`] if the state file is missing.
pub(super) async fn load_or_resolve_gateway_tunnel(
    gateway: &str,
    token: &str,
    explicit_tunnel_url: Option<String>,
) -> Result<ResolvedGatewayTunnel> {
    let origin = validate_gateway_origin(gateway)
        .map_err(|e| anyhow::anyhow!("chan devserver: --tunnel-gateway {e}"))?;
    let origin_str = origin.origin().ascii_serialization();
    let client = crate::http_client::explicit_url(GATEWAY_HTTP_TIMEOUT)
        .context("building HTTP client for gateway discovery")?;
    let key_path = wireguard_key_path();
    let state_path = gateway_state_path();
    if let Some((persisted, secret)) =
        load_matching_local(&origin_str, token, &key_path, &state_path)?
    {
        let tunnel_url = explicit_tunnel_url.unwrap_or_else(|| persisted.tunnel_url.clone());
        let enrolled =
            persisted.into_enrolled_wireguard(key_path, secret, Some(state_path), Some(client))?;
        return Ok(ResolvedGatewayTunnel {
            tunnel_url,
            wireguard: Some(chan_server::DevserverWireguard::Enrolled(Box::new(
                enrolled,
            ))),
        });
    }
    resolve_gateway_tunnel_with(
        &client,
        gateway,
        token,
        explicit_tunnel_url,
        &key_path,
        &state_path,
        Some(client.clone()),
    )
    .await
}

async fn resolve_gateway_tunnel_with(
    client: &reqwest::Client,
    gateway: &str,
    token: &str,
    explicit_tunnel_url: Option<String>,
    key_path: &Path,
    state_path: &Path,
    discovery_client_for_connector: Option<reqwest::Client>,
) -> Result<ResolvedGatewayTunnel> {
    let origin = validate_gateway_origin(gateway)
        .map_err(|e| anyhow::anyhow!("chan devserver: --tunnel-gateway {e}"))?;
    let origin_str = origin.origin().ascii_serialization();
    let local_match = load_matching_local(&origin_str, token, key_path, state_path)?;

    match fetch_discovery(client, &origin).await {
        Ok(discovered) => match discovered.wireguard {
            Some(wg) => {
                if let Some((mut persisted, secret)) = local_match {
                    if persisted.reconcile_discovery(&discovered.tunnel_url, &wg)? {
                        persisted.save(state_path)?;
                    }
                    let tunnel_url =
                        explicit_tunnel_url.unwrap_or_else(|| persisted.tunnel_url.clone());
                    let enrolled = persisted.into_enrolled_wireguard(
                        key_path.to_path_buf(),
                        secret,
                        Some(state_path.to_path_buf()),
                        discovery_client_for_connector,
                    )?;
                    return Ok(ResolvedGatewayTunnel {
                        tunnel_url,
                        wireguard: Some(chan_server::DevserverWireguard::Enrolled(Box::new(
                            enrolled,
                        ))),
                    });
                }

                let enroll_url = match (wg.devserver_enrollment, wg.devserver_enroll_url.as_ref()) {
                    (true, Some(url)) => url,
                    _ => bail!(
                        "chan devserver: gateway {origin_str} advertises WireGuard but does not \
                         support devserver enrollment; pass --tunnel-url and --tunnel-wireguard"
                    ),
                };

                let (secret, public_key, write_key) = load_or_generate_keypair(key_path, false)?;
                let public_b64 = encode_public_key(&public_key);
                let answer =
                    enroll_devserver(client, enroll_url, token, &public_b64, false).await?;
                if write_key {
                    write_private_key_file(key_path, &secret).with_context(|| {
                        format!("writing WireGuard private key {}", key_path.display())
                    })?;
                }
                write_preshared_key_file(key_path, answer.preshared_key.as_ref())?;
                let persisted = PersistedGatewayEnrollment::new(
                    &origin_str,
                    devserver_id_from_token(token),
                    public_b64,
                    &answer,
                );
                persisted.save(state_path)?;

                let tunnel_url =
                    explicit_tunnel_url.unwrap_or_else(|| persisted.tunnel_url.clone());
                let enrolled = persisted.into_enrolled_wireguard(
                    key_path.to_path_buf(),
                    secret,
                    Some(state_path.to_path_buf()),
                    discovery_client_for_connector,
                )?;
                Ok(ResolvedGatewayTunnel {
                    tunnel_url,
                    wireguard: Some(chan_server::DevserverWireguard::Enrolled(Box::new(
                        enrolled,
                    ))),
                })
            }
            None => {
                if let Some((persisted, secret)) = local_match {
                    eprintln!(
                        "chan devserver: WARNING: gateway {origin_str} discovery omitted \
                         WireGuard; keeping persisted WireGuard enrollment at {}",
                        state_path.display()
                    );
                    let tunnel_url =
                        explicit_tunnel_url.unwrap_or_else(|| persisted.tunnel_url.clone());
                    let enrolled = persisted.into_enrolled_wireguard(
                        key_path.to_path_buf(),
                        secret,
                        Some(state_path.to_path_buf()),
                        discovery_client_for_connector,
                    )?;
                    return Ok(ResolvedGatewayTunnel {
                        tunnel_url,
                        wireguard: Some(chan_server::DevserverWireguard::Enrolled(Box::new(
                            enrolled,
                        ))),
                    });
                }
                let tunnel_url = explicit_tunnel_url.unwrap_or(discovered.tunnel_url);
                eprintln!(
                    "chan devserver: gateway {origin_str} does not advertise WireGuard; \
                     connecting directly to {tunnel_url}"
                );
                Ok(ResolvedGatewayTunnel {
                    tunnel_url,
                    wireguard: None,
                })
            }
        },
        Err(err) => {
            if let Some((persisted, secret)) = local_match {
                eprintln!(
                    "chan devserver: WARNING: gateway discovery failed ({err:#}); \
                     using persisted enrollment at {}",
                    state_path.display()
                );
                let tunnel_url =
                    explicit_tunnel_url.unwrap_or_else(|| persisted.tunnel_url.clone());
                let enrolled = persisted.into_enrolled_wireguard(
                    key_path.to_path_buf(),
                    secret,
                    Some(state_path.to_path_buf()),
                    discovery_client_for_connector,
                )?;
                return Ok(ResolvedGatewayTunnel {
                    tunnel_url,
                    wireguard: Some(chan_server::DevserverWireguard::Enrolled(Box::new(
                        enrolled,
                    ))),
                });
            }
            Err(err)
        }
    }
}

/// Load a persisted enrollment matching `(origin_str, devserver_id(token))`
/// together with its matching private key. Returns `Ok(None)` when no state
/// file exists, when it belongs to another gateway/PAT, or when the private
/// key is missing or differs (so a fresh enrollment can run or surface 409).
/// Propagates errors for corrupt `gateway.json` or an unreadable/shared key
/// file so misconfigurations fail loudly.
fn load_matching_local(
    origin_str: &str,
    token: &str,
    key_path: &Path,
    state_path: &Path,
) -> Result<Option<(PersistedGatewayEnrollment, StaticSecret)>> {
    let Some(persisted) = PersistedGatewayEnrollment::load(state_path)? else {
        return Ok(None);
    };
    if persisted.gateway_origin != origin_str
        || persisted.devserver_id != devserver_id_from_token(token)
    {
        return Ok(None);
    }
    match std::fs::symlink_metadata(key_path) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("inspecting {}", key_path.display()));
        }
    }
    let secret = read_private_key_file(key_path)
        .map_err(|e| anyhow::anyhow!("chan devserver: reading {}: {e}", key_path.display()))?;
    if encode_public_key(&PublicKey::from(&secret)) != persisted.public_key {
        return Ok(None);
    }
    Ok(Some((persisted, secret)))
}

/// Reuse `key_path` when it exists and `rotate_key` is false; otherwise
/// generate a fresh X25519 keypair in memory and return `write_key = true` so
/// the caller writes it only after enrollment succeeds.
fn load_or_generate_keypair(
    key_path: &Path,
    rotate_key: bool,
) -> Result<(StaticSecret, PublicKey, bool)> {
    if !rotate_key {
        match std::fs::symlink_metadata(key_path) {
            Ok(_) => {
                let secret = read_private_key_file(key_path).map_err(|e| {
                    anyhow::anyhow!("chan devserver: reading {}: {e}", key_path.display())
                })?;
                let public = PublicKey::from(&secret);
                return Ok((secret, public, false));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("inspecting {}", key_path.display()));
            }
        }
    }
    let (secret, public) = generate_keypair();
    Ok((secret, public, true))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[derive(Clone, Debug)]
    struct RecordedEnroll {
        auth: Option<String>,
        public_key: String,
        replace: bool,
    }

    struct MockGatewayState {
        tunnel_url: String,
        advertise_wireguard: bool,
        devserver_enrollment: bool,
        ingresses: Vec<(String, String, String)>,
        next_enroll_status: Option<(u16, String)>,
        enrolled: Vec<RecordedEnroll>,
    }

    struct MockGateway {
        origin: String,
        state: Arc<Mutex<MockGatewayState>>,
        shutdown: tokio::sync::oneshot::Sender<()>,
    }

    impl MockGateway {
        async fn start(state: MockGatewayState) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let origin = format!("http://{addr}");
            let state = Arc::new(Mutex::new(state));
            let state_bg = Arc::clone(&state);
            let origin_bg = origin.clone();
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = &mut rx => break,
                        accept = listener.accept() => {
                            let Ok((mut stream, _)) = accept else { break };
                            let state = Arc::clone(&state_bg);
                            let origin = origin_bg.clone();
                            tokio::spawn(async move {
                                let mut buf = Vec::new();
                                let mut tmp = [0u8; 4096];
                                let header_end = loop {
                                    let n = match stream.read(&mut tmp).await {
                                        Ok(0) | Err(_) => return,
                                        Ok(n) => n,
                                    };
                                    buf.extend_from_slice(&tmp[..n]);
                                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                        break pos + 4;
                                    }
                                };
                                let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                                let mut lines = headers.lines();
                                let req_line = lines.next().unwrap_or_default();
                                let mut parts = req_line.split_whitespace();
                                let method = parts.next().unwrap_or_default();
                                let path = parts.next().unwrap_or_default();
                                let mut content_len = 0usize;
                                let mut auth = None;
                                for line in lines {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        } else if k.eq_ignore_ascii_case("authorization") {
                                            auth = Some(v.trim().to_owned());
                                        }
                                    }
                                }
                                while buf.len() < header_end + content_len {
                                    let n = match stream.read(&mut tmp).await {
                                        Ok(0) | Err(_) => return,
                                        Ok(n) => n,
                                    };
                                    buf.extend_from_slice(&tmp[..n]);
                                }
                                let body_bytes = &buf[header_end..header_end + content_len];

                                let (status, body) = match (method, path) {
                                    ("GET", "/.well-known/chan-gateway") => {
                                        let st = state.lock().unwrap();
                                        let wg = if st.advertise_wireguard {
                                            let first = &st.ingresses[0];
                                            let ingresses: Vec<_> = st
                                                .ingresses
                                                .iter()
                                                .map(|(id, ep, pk)| {
                                                    serde_json::json!({
                                                        "id": id,
                                                        "endpoint": ep,
                                                        "public_key": pk,
                                                        "hosts": [{
                                                            "name": format!("{id}.proxy.example.com"),
                                                            "addresses": ["10.7.0.1"],
                                                        }],
                                                    })
                                                })
                                                .collect();
                                            Some(serde_json::json!({
                                                "mobile_enrollment": true,
                                                "devserver_enrollment": st.devserver_enrollment,
                                                "devserver_enroll_url": st.devserver_enrollment.then(|| {
                                                    format!("{origin}/devserver/v1/wireguard/enroll")
                                                }),
                                                "endpoint": first.1,
                                                "public_key": first.2,
                                                "ingress_addresses": ["10.7.0.1"],
                                                "allowed_ips": ["10.7.0.0/16"],
                                                "persistent_keepalive": 25,
                                                "ingresses": ingresses,
                                            }))
                                        } else {
                                            None
                                        };
                                        let doc = serde_json::json!({
                                            "kind": "chan-gateway",
                                            "api_version": 1,
                                            "identity_origin": origin,
                                            "tunnel_url": st.tunnel_url,
                                            "wireguard": wg,
                                        });
                                        (200u16, doc.to_string())
                                    }
                                    ("POST", "/devserver/v1/wireguard/enroll") => {
                                        let parsed: serde_json::Value =
                                            serde_json::from_slice(body_bytes).unwrap();
                                        let mut st = state.lock().unwrap();
                                        if let Some((code, msg)) = st.next_enroll_status.take() {
                                            (code, serde_json::json!({ "error": msg }).to_string())
                                        } else {
                                            let pk = parsed["wireguard_public_key"]
                                                .as_str()
                                                .unwrap()
                                                .to_owned();
                                            let replace =
                                                parsed.get("replace").and_then(|v| v.as_bool()).unwrap_or(false);
                                            st.enrolled.push(RecordedEnroll {
                                                auth,
                                                public_key: pk,
                                                replace,
                                            });
                                            let psk_byte = (st.enrolled.len() as u8).max(1);
                                            let psk_b64 = chan_wireguard::config::encode_private_key(
                                                &StaticSecret::from([psk_byte; 32]),
                                            );
                                            let first = &st.ingresses[0];
                                            let ingresses: Vec<_> = st
                                                .ingresses
                                                .iter()
                                                .map(|(id, ep, key)| {
                                                    serde_json::json!({
                                                        "id": id,
                                                        "endpoint": ep,
                                                        "server_public_key": key,
                                                        "hosts": [{
                                                            "name": format!("{id}.proxy.example.com"),
                                                            "addresses": ["10.7.0.1"],
                                                        }],
                                                    })
                                                })
                                                .collect();
                                            let resp = serde_json::json!({
                                                "tunnel_url": st.tunnel_url,
                                                "ingress_addresses": ["10.7.0.1"],
                                                "wireguard": {
                                                    "server_public_key": first.2,
                                                    "endpoint": first.1,
                                                    "addresses": ["10.7.0.2/32"],
                                                    "allowed_ips": ["10.7.0.0/16"],
                                                    "persistent_keepalive": 25,
                                                    "preshared_key": psk_b64,
                                                    "hosts": [{
                                                        "name": format!("{}.proxy.example.com", first.0),
                                                        "addresses": ["10.7.0.1"],
                                                    }],
                                                    "ingresses": ingresses,
                                                }
                                            });
                                            (200u16, resp.to_string())
                                        }
                                    }
                                    _ => (404u16, r#"{"error":"not_found"}"#.to_owned()),
                                };
                                let reason = match status {
                                    200 => "OK",
                                    401 => "Unauthorized",
                                    409 => "Conflict",
                                    500 => "Internal Server Error",
                                    _ => "Not Found",
                                };
                                let reply = format!(
                                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = stream.write_all(reply.as_bytes()).await;
                            });
                        }
                    }
                }
            });
            Self {
                origin,
                state,
                shutdown: tx,
            }
        }

        fn stop(self) {
            let _ = self.shutdown.send(());
        }
    }

    fn test_client() -> reqwest::Client {
        crate::http_client::local_devserver(Duration::from_secs(5)).unwrap()
    }

    fn default_gateway_state() -> MockGatewayState {
        let (_, pk1) = generate_keypair();
        MockGatewayState {
            tunnel_url: "https://p1.proxy.example.com/v1/tunnel".into(),
            advertise_wireguard: true,
            devserver_enrollment: true,
            ingresses: vec![(
                "p1".into(),
                "192.0.2.10:51820".into(),
                encode_public_key(&pk1),
            )],
            next_enroll_status: None,
            enrolled: Vec::new(),
        }
    }

    #[tokio::test]
    async fn enroll_creates_owner_only_key_persists_state_and_writes_wg_quick_config() {
        let gw = MockGateway::start(default_gateway_state()).await;
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("devserver/wireguard.key");
        let state_path = dir.path().join("devserver/gateway.json");
        let wg_conf = dir.path().join("exported/wg0.conf");
        let client = test_client();

        let first = enroll_with_client(
            &client,
            &gw.origin,
            "chan_pat_dev_1",
            false,
            Some(&wg_conf),
            &key_path,
            &state_path,
        )
        .await
        .unwrap();
        assert_eq!(first.gateway_origin, gw.origin);
        assert_eq!(
            first.devserver_id,
            devserver_id_from_token("chan_pat_dev_1")
        );
        assert_eq!(first.addresses, vec!["10.7.0.2/32"]);
        assert_eq!(first.ingresses.len(), 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let psk_path = chan_server::devserver_gateway::psk_path_for_key(&key_path);
            assert_eq!(
                std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&psk_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&wg_conf).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // Exported wg-quick file parses cleanly with the enrolled key, PSK, and first ingress.
        let exported = chan_wireguard::config::read_file(&wg_conf).unwrap();
        assert_eq!(encode_public_key(&exported.public_key()), first.public_key);
        assert_eq!(exported.peer.endpoint.to_string(), "192.0.2.10:51820");
        assert_eq!(exported.peer.preshared_key, Some([1u8; 32]));
        assert_eq!(
            chan_server::devserver_gateway::read_preshared_key_file(&key_path).unwrap(),
            Some([1u8; 32])
        );

        // Matching persisted gateway lookup matches only the enrolled PAT.
        assert_eq!(
            matching_persisted_gateway_origin_at(&state_path, "chan_pat_dev_1").as_deref(),
            Some(gw.origin.as_str())
        );
        assert_eq!(
            matching_persisted_gateway_origin_at(&state_path, "chan_pat_other"),
            None
        );

        // Re-running without --rotate-key reuses the exact same keypair, rotates PSK, and sends replace=false.
        let second = enroll_with_client(
            &client,
            &gw.origin,
            "chan_pat_dev_1",
            false,
            None,
            &key_path,
            &state_path,
        )
        .await
        .unwrap();
        assert_eq!(second.public_key, first.public_key);
        assert_eq!(
            chan_server::devserver_gateway::read_preshared_key_file(&key_path).unwrap(),
            Some([2u8; 32])
        );

        // Failed --rotate-key must NOT clobber the working key, PSK, or gateway.json on disk.
        gw.state.lock().unwrap().next_enroll_status = Some((500, "boom".into()));
        let err = enroll_with_client(
            &client,
            &gw.origin,
            "chan_pat_dev_1",
            true,
            None,
            &key_path,
            &state_path,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("500"), "{err}");
        let intact_key = read_private_key_file(&key_path).unwrap();
        assert_eq!(
            encode_public_key(&PublicKey::from(&intact_key)),
            first.public_key
        );
        assert_eq!(
            chan_server::devserver_gateway::read_preshared_key_file(&key_path).unwrap(),
            Some([2u8; 32])
        );

        // Successful --rotate-key sends replace=true and updates wireguard.key + gateway.json.
        let rotated = enroll_with_client(
            &client,
            &gw.origin,
            "chan_pat_dev_1",
            true,
            None,
            &key_path,
            &state_path,
        )
        .await
        .unwrap();
        assert_ne!(rotated.public_key, first.public_key);
        let new_key = read_private_key_file(&key_path).unwrap();
        assert_eq!(
            encode_public_key(&PublicKey::from(&new_key)),
            rotated.public_key
        );

        let recorded = gw.state.lock().unwrap().enrolled.clone();
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[0].auth.as_deref(), Some("Bearer chan_pat_dev_1"));
        assert!(!recorded[0].replace);
        assert!(!recorded[1].replace);
        assert_eq!(recorded[1].public_key, recorded[0].public_key);
        assert!(recorded[2].replace);
        assert_eq!(recorded[2].public_key, rotated.public_key);
        gw.stop();
    }

    #[tokio::test]
    async fn enroll_surfaces_conflict_unauthorized_and_missing_capability() {
        let gw = MockGateway::start(default_gateway_state()).await;
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("wireguard.key");
        let state_path = dir.path().join("gateway.json");
        let client = test_client();

        gw.state.lock().unwrap().next_enroll_status = Some((401, "unauthorized".into()));
        let err = enroll_with_client(
            &client,
            &gw.origin,
            "chan_pat_secret_never_echo",
            false,
            None,
            &key_path,
            &state_path,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("tunnel token"), "{err}");
        assert!(!err.contains("chan_pat_secret_never_echo"), "{err}");
        assert!(!key_path.exists(), "failed first enroll must not leave key");

        gw.state.lock().unwrap().next_enroll_status = Some((409, "conflict".into()));
        let err = enroll_with_client(
            &client,
            &gw.origin,
            "chan_pat_dev_1",
            false,
            None,
            &key_path,
            &state_path,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("--rotate-key"), "{err}");

        gw.state.lock().unwrap().advertise_wireguard = false;
        let err = enroll_with_client(
            &client,
            &gw.origin,
            "chan_pat_dev_1",
            false,
            None,
            &key_path,
            &state_path,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("does not advertise WireGuard"), "{err}");
        gw.stop();
    }

    #[tokio::test]
    async fn resolve_gateway_tunnel_enrolls_reconciles_and_survives_offline_restart() {
        let gw = MockGateway::start(default_gateway_state()).await;
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("wireguard.key");
        let state_path = dir.path().join("gateway.json");
        let client = test_client();

        // 1. First run enrolls automatically.
        let first = resolve_gateway_tunnel_with(
            &client,
            &gw.origin,
            "chan_pat_auto",
            None,
            &key_path,
            &state_path,
            None,
        )
        .await
        .unwrap();
        assert_eq!(first.tunnel_url, "https://p1.proxy.example.com/v1/tunnel");
        assert_eq!(gw.state.lock().unwrap().enrolled.len(), 1);
        match first.wireguard {
            Some(chan_server::DevserverWireguard::Enrolled(e)) => {
                assert_eq!(e.ingresses.len(), 1);
            }
            other => panic!("expected Enrolled, got {other:?}"),
        }

        // 2. Gateway adds a second ingress + updates tunnel_url -> reconciled without re-enrolling.
        let (_, pk2) = generate_keypair();
        {
            let mut st = gw.state.lock().unwrap();
            st.tunnel_url = "https://p2.proxy.example.com/v1/tunnel".into();
            st.ingresses.push((
                "p2".into(),
                "192.0.2.11:51820".into(),
                encode_public_key(&pk2),
            ));
        }
        let second = resolve_gateway_tunnel_with(
            &client,
            &gw.origin,
            "chan_pat_auto",
            None,
            &key_path,
            &state_path,
            None,
        )
        .await
        .unwrap();
        assert_eq!(second.tunnel_url, "https://p2.proxy.example.com/v1/tunnel");
        assert_eq!(
            gw.state.lock().unwrap().enrolled.len(),
            1,
            "reconcile must not re-enroll"
        );
        match second.wireguard {
            Some(chan_server::DevserverWireguard::Enrolled(e)) => {
                assert_eq!(e.ingresses.len(), 2);
            }
            other => panic!("expected Enrolled, got {other:?}"),
        }

        // 3. Explicit --tunnel-url override wins while keeping enrolled WireGuard.
        let overridden = resolve_gateway_tunnel_with(
            &client,
            &gw.origin,
            "chan_pat_auto",
            Some("http://10.7.0.1:7100/v1/tunnel".into()),
            &key_path,
            &state_path,
            None,
        )
        .await
        .unwrap();
        assert_eq!(overridden.tunnel_url, "http://10.7.0.1:7100/v1/tunnel");
        assert!(matches!(
            overridden.wireguard,
            Some(chan_server::DevserverWireguard::Enrolled(_))
        ));

        // 4. Discovery omitting WireGuard never downgrades an already-enrolled devserver.
        gw.state.lock().unwrap().advertise_wireguard = false;
        let kept = resolve_gateway_tunnel_with(
            &client,
            &gw.origin,
            "chan_pat_auto",
            None,
            &key_path,
            &state_path,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(
            kept.wireguard,
            Some(chan_server::DevserverWireguard::Enrolled(_))
        ));

        // 5. Gateway completely offline -> falls back to persisted gateway.json + wireguard.key.
        let origin = gw.origin.clone();
        gw.stop();
        let offline = resolve_gateway_tunnel_with(
            &client,
            &origin,
            "chan_pat_auto",
            None,
            &key_path,
            &state_path,
            None,
        )
        .await
        .unwrap();
        assert_eq!(offline.tunnel_url, "https://p2.proxy.example.com/v1/tunnel");
        match offline.wireguard {
            Some(chan_server::DevserverWireguard::Enrolled(e)) => {
                assert_eq!(e.ingresses.len(), 2);
            }
            other => panic!("expected Enrolled from persisted state, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn resolve_gateway_tunnel_connects_directly_when_gateway_has_no_wireguard() {
        let mut st = default_gateway_state();
        st.advertise_wireguard = false;
        let gw = MockGateway::start(st).await;
        let dir = tempfile::tempdir().unwrap();
        let resolved = resolve_gateway_tunnel_with(
            &test_client(),
            &gw.origin,
            "chan_pat_direct",
            None,
            &dir.path().join("wireguard.key"),
            &dir.path().join("gateway.json"),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            resolved.tunnel_url,
            "https://p1.proxy.example.com/v1/tunnel"
        );
        assert!(resolved.wireguard.is_none());
        gw.stop();
    }
}
