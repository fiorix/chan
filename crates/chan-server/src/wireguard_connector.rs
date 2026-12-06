//! The gateway dial carried by an in-process WireGuard tunnel.
//!
//! Two shapes ride this boundary:
//!
//! - [`WireguardConnector`]: one static tunnel read from a hand-written
//!   wg-quick file (`--tunnel-wireguard FILE`). Hostnames resolve via the OS
//!   resolver and the tunnel refuses any IP outside `AllowedIPs`.
//! - [`EnrolledWireguardConnector`]: a gateway-enrolled peer
//!   (`--tunnel-gateway URL` / `chan devserver enroll`) backed by one client
//!   key, an assigned address set, shared ingress tunnel addresses, and an
//!   ordered list of proxy ingresses. Hostnames in `tunnel_url` (such as
//!   `proxy.example.com`) map directly to the ingress's tunnel IP inside
//!   WireGuard without a host DNS lookup while preserving the hostname for
//!   TLS SNI and HTTP/2 `:authority`. Failed dials rotate across the ingress
//!   list and periodically refresh `/.well-known/chan-gateway` so added,
//!   rekeyed, or retired proxy nodes are followed automatically.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chan_tunnel_client::{ConnectFuture, Connector, DialStream};
use chan_wireguard::config::{encode_public_key, parse_public_key, Cidr, Endpoint};
use chan_wireguard::x25519::PublicKey;
use chan_wireguard::Tunnel;

use crate::devserver_gateway::{
    fetch_discovery, validate_gateway_origin, EnrolledIngress, EnrolledWireguard,
    PersistedGatewayEnrollment,
};

const DISCOVERY_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const DISCOVERY_REFRESH_TIMEOUT: Duration = Duration::from_secs(5);

/// A [`Connector`] that opens the tunnel URL's host and port as a TCP
/// connection through one static WireGuard tunnel.
pub(crate) struct WireguardConnector {
    tunnel: Tunnel,
}

impl WireguardConnector {
    pub(crate) fn new(tunnel: Tunnel) -> Self {
        Self { tunnel }
    }
}

impl Connector for WireguardConnector {
    fn connect<'a>(&'a self, host: &'a str, port: u16) -> ConnectFuture<'a> {
        Box::pin(async move {
            // The tunnel URL names an address inside the tunnel. A name is
            // resolved on the host; the tunnel refuses whatever resolves
            // outside the peer's AllowedIPs before a byte leaves, so a name
            // that points elsewhere fails here rather than dialing plain TCP.
            let ip = match host.parse::<IpAddr>() {
                Ok(ip) => ip,
                Err(_) => tokio::net::lookup_host((host, port))
                    .await?
                    .next()
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("{host} resolved to no address"),
                        )
                    })?
                    .ip(),
            };
            let stream = self.tunnel.connect(SocketAddr::new(ip, port)).await?;
            Ok(Box::new(stream) as Box<dyn DialStream>)
        })
    }

    fn is_protected(&self) -> bool {
        true
    }
}

/// A [`Connector`] for a gateway-enrolled devserver: maps `tunnel_url`'s
/// hostname to the ingress's tunnel IP, fails over across configured proxy
/// ingresses, and reconciles gateway discovery on reconnect failures.
pub(crate) struct EnrolledWireguardConnector {
    rotate_next: AtomicBool,
    refresh_interval: Duration,
    state: tokio::sync::Mutex<EnrolledConnectorState>,
}

struct EnrolledConnectorState {
    enrolled: EnrolledWireguard,
    active_index: usize,
    active_ingress: EnrolledIngress,
    active_tunnel: Tunnel,
    last_refresh: Option<Instant>,
}

impl EnrolledWireguardConnector {
    pub(crate) fn new(enrolled: EnrolledWireguard) -> io::Result<Self> {
        Self::with_refresh_interval(enrolled, DISCOVERY_REFRESH_INTERVAL)
    }

    fn with_refresh_interval(
        enrolled: EnrolledWireguard,
        refresh_interval: Duration,
    ) -> io::Result<Self> {
        let first = enrolled.ingresses.first().cloned().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "WireGuard enrollment has no ingresses",
            )
        })?;
        let config = enrolled.config_for(&first);
        let tunnel = Tunnel::start(config)?;
        Ok(Self {
            rotate_next: AtomicBool::new(false),
            refresh_interval,
            state: tokio::sync::Mutex::new(EnrolledConnectorState {
                enrolled,
                active_index: 0,
                active_ingress: first,
                active_tunnel: tunnel,
                last_refresh: None,
            }),
        })
    }

    /// Record that a dial attempt failed after TCP connect (for example TLS,
    /// HTTP/2, or proxy admission refusal) so the next attempt refreshes
    /// discovery and fails over to the next ingress when multiple exist.
    pub(crate) fn notify_dial_failed(&self) {
        self.rotate_next.store(true, Ordering::Release);
    }

    /// Record that the tunnel completed registration on the active ingress.
    pub(crate) fn notify_connected(&self) {
        self.rotate_next.store(false, Ordering::Release);
    }

    /// Human-readable startup summary naming the active ingress id, endpoint,
    /// and the devserver's own public key (never a secret).
    pub(crate) async fn startup_summary(&self) -> String {
        let guard = self.state.lock().await;
        let public_key = encode_public_key(&PublicKey::from(&guard.enrolled.private_key));
        format!(
            "ingress {} ({}) via {}, public key {public_key} ({} ingress{})",
            guard.active_ingress.id,
            guard.active_ingress.endpoint,
            guard.enrolled.key_path.display(),
            guard.enrolled.ingresses.len(),
            if guard.enrolled.ingresses.len() == 1 {
                ""
            } else {
                "es"
            },
        )
    }

    async fn maybe_refresh_discovery(&self) {
        let (client, gateway_origin) = {
            let mut guard = self.state.lock().await;
            let Some(client) = guard.enrolled.discovery_client.clone() else {
                return;
            };
            if guard
                .last_refresh
                .is_some_and(|at| at.elapsed() < self.refresh_interval)
            {
                return;
            }
            guard.last_refresh = Some(Instant::now());
            (client, guard.enrolled.gateway_origin.clone())
        };

        let Ok(origin_url) = validate_gateway_origin(&gateway_origin) else {
            return;
        };
        let discovered = match tokio::time::timeout(
            DISCOVERY_REFRESH_TIMEOUT,
            fetch_discovery(&client, &origin_url),
        )
        .await
        {
            Ok(Ok(discovered)) => discovered,
            Ok(Err(error)) => {
                tracing::warn!(%error, gateway = %gateway_origin, "WireGuard discovery refresh failed; keeping persisted ingresses");
                return;
            }
            Err(_) => {
                tracing::warn!(gateway = %gateway_origin, "WireGuard discovery refresh timed out; keeping persisted ingresses");
                return;
            }
        };
        let Some(wireguard) = discovered.wireguard else {
            tracing::warn!(gateway = %gateway_origin, "gateway discovery omitted wireguard; keeping enrolled ingresses");
            return;
        };
        let Ok(parsed_allowed) = wireguard
            .allowed_ips
            .iter()
            .map(|c| Cidr::parse(c))
            .collect::<Result<Vec<_>, _>>()
        else {
            return;
        };
        let Ok(parsed_ingresses) = wireguard
            .ingresses
            .iter()
            .map(
                |entry| -> Result<EnrolledIngress, chan_wireguard::config::ConfigError> {
                    Ok(EnrolledIngress {
                        id: entry.id.clone(),
                        endpoint: Endpoint::parse(&entry.endpoint)?,
                        public_key: parse_public_key(&entry.public_key)?,
                    })
                },
            )
            .collect::<Result<Vec<_>, _>>()
        else {
            return;
        };
        if parsed_ingresses.is_empty() || wireguard.ingress_addresses.is_empty() {
            return;
        }

        let mut guard = self.state.lock().await;
        let policy_changed = guard.enrolled.allowed_ips != parsed_allowed
            || guard.enrolled.ingress_addresses != wireguard.ingress_addresses
            || guard.enrolled.persistent_keepalive != wireguard.persistent_keepalive;
        let ingresses_changed = guard.enrolled.ingresses != parsed_ingresses;
        if !policy_changed && !ingresses_changed {
            return;
        }

        guard.enrolled.allowed_ips = parsed_allowed;
        guard.enrolled.ingress_addresses = wireguard.ingress_addresses.clone();
        guard.enrolled.persistent_keepalive = wireguard.persistent_keepalive;
        guard.enrolled.ingresses = parsed_ingresses;

        // Persist updated public parameters best-effort; never touch the key file.
        if let Some(state_path) = guard.enrolled.state_path.clone() {
            match PersistedGatewayEnrollment::load(&state_path) {
                Ok(Some(mut persisted)) => {
                    match persisted.reconcile_discovery(&discovered.tunnel_url, &wireguard) {
                        Ok(true) => {
                            if let Err(error) = persisted.save(&state_path) {
                                tracing::warn!(%error, path = %state_path.display(), "saving refreshed WireGuard gateway state failed");
                            }
                        }
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(%error, "reconciling refreshed WireGuard discovery failed");
                        }
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, path = %state_path.display(), "loading persisted gateway state for refresh failed");
                }
            }
        }

        // If the currently active ingress changed or vanished (or shared policy
        // changed), rebuild the active tunnel against the refreshed list.
        let active_unchanged = !policy_changed
            && guard
                .enrolled
                .ingresses
                .iter()
                .position(|i| i == &guard.active_ingress)
                .map(|idx| {
                    guard.active_index = idx;
                })
                .is_some();
        if !active_unchanged {
            let next = guard.enrolled.ingresses[0].clone();
            match Tunnel::start(guard.enrolled.config_for(&next)) {
                Ok(tunnel) => {
                    tracing::info!(
                        ingress = %next.id,
                        endpoint = %next.endpoint,
                        "reconciled WireGuard ingress from gateway discovery"
                    );
                    guard.active_index = 0;
                    guard.active_ingress = next;
                    guard.active_tunnel = tunnel;
                }
                Err(error) => {
                    tracing::warn!(%error, ingress = %next.id, "starting reconciled WireGuard ingress failed");
                }
            }
        }
    }

    async fn prepare_tunnel_and_target(&self, host: &str) -> io::Result<(Tunnel, IpAddr)> {
        let should_rotate = self.rotate_next.swap(false, Ordering::AcqRel);
        if should_rotate {
            self.maybe_refresh_discovery().await;
        }

        let mut guard = self.state.lock().await;
        if should_rotate && guard.enrolled.ingresses.len() > 1 {
            let next_index = (guard.active_index + 1) % guard.enrolled.ingresses.len();
            let next = guard.enrolled.ingresses[next_index].clone();
            let config = guard.enrolled.config_for(&next);
            let tunnel = Tunnel::start(config)?;
            tracing::info!(
                from_ingress = %guard.active_ingress.id,
                to_ingress = %next.id,
                endpoint = %next.endpoint,
                "switching WireGuard ingress after failed tunnel dial"
            );
            guard.active_index = next_index;
            guard.active_ingress = next;
            guard.active_tunnel = tunnel;
        }

        let ip = resolve_enrolled_target(
            host,
            &guard.enrolled.addresses,
            &guard.enrolled.allowed_ips,
            &guard.enrolled.ingress_addresses,
        )?;
        Ok((guard.active_tunnel.clone(), ip))
    }
}

/// Resolve the destination IP inside an enrolled WireGuard tunnel:
/// - IP literals pass straight through (e.g. direct `http://10.7.0.1:7100/v1/tunnel`).
/// - DNS names (e.g. `proxy.example.com`) map directly to the first shared
///   ingress tunnel IP whose address family matches this peer's tunnel
///   addresses and is covered by `allowed_ips`, avoiding OS DNS lookups while
///   preserving the hostname for TLS SNI and HTTP/2 `:authority`.
fn resolve_enrolled_target(
    host: &str,
    peer_addresses: &[Cidr],
    allowed_ips: &[Cidr],
    ingress_addresses: &[IpAddr],
) -> io::Result<IpAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ip);
    }
    let has_v4 = peer_addresses.iter().any(|c| c.addr.is_ipv4());
    let has_v6 = peer_addresses.iter().any(|c| c.addr.is_ipv6());
    for &addr in ingress_addresses {
        let family_ok = (addr.is_ipv4() && has_v4) || (addr.is_ipv6() && has_v6);
        if family_ok && allowed_ips.iter().any(|cidr| cidr.contains(addr)) {
            return Ok(addr);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NetworkUnreachable,
        format!(
            "no WireGuard ingress tunnel address matches this peer's address family for {host}"
        ),
    ))
}

impl Connector for EnrolledWireguardConnector {
    fn connect<'a>(&'a self, host: &'a str, port: u16) -> ConnectFuture<'a> {
        Box::pin(async move {
            let (tunnel, ip) = self.prepare_tunnel_and_target(host).await?;
            // Arm rotation before awaiting TCP connect so a timeout/cancel
            // inside chan-tunnel-client also triggers failover on retry.
            self.rotate_next.store(true, Ordering::Release);
            let stream = tunnel.connect(SocketAddr::new(ip, port)).await?;
            self.rotate_next.store(false, Ordering::Release);
            Ok(Box::new(stream) as Box<dyn DialStream>)
        })
    }

    fn is_protected(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use chan_wireguard::config::{encode_public_key, generate_keypair, parse_private_key, Config};
    use tokio::net::UdpSocket;
    use tokio::time::timeout;

    const KEY_A: &str = "yAnz5TF+lXXJte14tji3zlMNq+hd2rYUIgJBgB3fBmk=";
    const KEY_B: &str = "xTIBA5rboUvnH4htodjb6e697QjLERt1NAB4mZqp8Dg=";
    const WAIT: Duration = Duration::from_secs(10);

    /// A tunnel at 10.7.0.2 whose peer, reachable at 10.7.0.1, is a UDP
    /// socket the test holds and never answers from.
    async fn tunnel_towards(probe_at: SocketAddr) -> Tunnel {
        let text = format!(
            "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.7.0.2/32\n\
             [Peer]\nPublicKey = {KEY_B}\nEndpoint = {probe_at}\nAllowedIPs = 10.7.0.1/32\n"
        );
        let config = Config::parse(&text).unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        Tunnel::start_on(config, udp, probe_at).unwrap()
    }

    /// A handshake initiation is the first datagram a tunnel sends for a
    /// connection to an allowed address.
    fn is_handshake_initiation(datagram: &[u8]) -> bool {
        datagram.len() == 148 && datagram[..4] == [1, 0, 0, 0]
    }

    #[tokio::test]
    async fn refuses_a_host_outside_the_tunnel_without_sending() {
        let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let probe_at = probe.local_addr().unwrap();
        let connector = WireguardConnector::new(tunnel_towards(probe_at).await);
        assert!(connector.is_protected());

        let err = match timeout(WAIT, connector.connect("10.9.9.9", 80))
            .await
            .unwrap()
        {
            Ok(_) => panic!("outside the peer's allowed IPs"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::NetworkUnreachable);
        tokio::time::sleep(Duration::from_millis(600)).await;
        let mut buf = [0u8; 256];
        assert!(
            probe.try_recv_from(&mut buf).is_err(),
            "a refused connect must send nothing"
        );

        // The control: an address inside the tunnel starts the handshake.
        let pending =
            tokio::spawn(async move { connector.connect("10.7.0.1", 80).await.map(|_| ()) });
        let (len, _) = timeout(WAIT, probe.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(is_handshake_initiation(&buf[..len]), "{len} bytes");
        pending.abort();
    }

    /// A tunnel URL on a WireGuard address is cleartext h2 to a non-loopback
    /// host, which the client refuses over plain TCP and admits over this
    /// connector: the dial then reaches the peer through the tunnel.
    #[tokio::test]
    async fn a_tunnel_address_passes_the_client_validation_with_the_connector() {
        let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let probe_at = probe.local_addr().unwrap();
        let connector = Arc::new(WireguardConnector::new(tunnel_towards(probe_at).await));
        let cfg = chan_tunnel_client::ClientConfig {
            tunnel_url: url::Url::parse("http://10.7.0.1:4443/v1/tunnel").unwrap(),
            token: "chan_pat_x".into(),
            workspace: "devserver".into(),
            dial_timeout: Duration::from_secs(2),
            connector: Some(connector),
            ..chan_tunnel_client::ClientConfig::default()
        };

        let plain = chan_tunnel_client::ClientConfig {
            connector: None,
            ..cfg.clone()
        };
        let err = chan_tunnel_client::run(plain, axum::Router::new())
            .await
            .expect_err("plain TCP cannot carry cleartext h2 to 10.7.0.1");
        assert!(
            matches!(err, chan_tunnel_client::ClientError::InvalidUrl(ref m) if m.contains("https://")),
            "{err}"
        );

        let running = tokio::spawn(chan_tunnel_client::run(cfg, axum::Router::new()));
        let mut buf = [0u8; 256];
        let (len, _) = timeout(WAIT, probe.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(is_handshake_initiation(&buf[..len]), "{len} bytes");
        running.abort();
    }

    #[tokio::test]
    async fn enrolled_connector_maps_dns_hostname_to_ingress_ip_and_rotates_on_failure() {
        let probe_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let probe_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr_a = probe_a.local_addr().unwrap();
        let addr_b = probe_b.local_addr().unwrap();
        let (_, pub_a) = generate_keypair();
        let (_, pub_b) = generate_keypair();

        let enrolled = EnrolledWireguard {
            gateway_origin: "https://gw.example.invalid".into(),
            key_path: PathBuf::from("/tmp/test-wireguard.key"),
            state_path: None,
            private_key: parse_private_key(KEY_A).unwrap(),
            preshared_key: None,
            addresses: vec![Cidr::parse("10.7.0.2/32").unwrap()],
            allowed_ips: vec![Cidr::parse("10.7.0.1/32").unwrap()],
            ingress_addresses: vec!["10.7.0.1".parse().unwrap()],
            persistent_keepalive: Some(25),
            ingresses: vec![
                EnrolledIngress {
                    id: "p1".into(),
                    endpoint: Endpoint::parse(&addr_a.to_string()).unwrap(),
                    public_key: pub_a,
                },
                EnrolledIngress {
                    id: "p2".into(),
                    endpoint: Endpoint::parse(&addr_b.to_string()).unwrap(),
                    public_key: pub_b,
                },
            ],
            discovery_client: None,
        };
        let connector = Arc::new(EnrolledWireguardConnector::new(enrolled).unwrap());
        assert!(connector.is_protected());

        // Attempt 1 dials an unresolvable `.invalid` hostname: must map directly
        // to 10.7.0.1 without OS DNS and send its WireGuard handshake to probe_a.
        let c1 = Arc::clone(&connector);
        let first = tokio::spawn(async move { c1.connect("proxy.example.invalid", 443).await });
        let mut buf = [0u8; 256];
        let (len, _) = timeout(WAIT, probe_a.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(is_handshake_initiation(&buf[..len]), "{len} bytes");
        // Cancelling the first attempt leaves rotate_next armed for failover.
        first.abort();
        let _ = first.await;

        // Attempt 2 rotates to ingress p2 and sends its handshake to probe_b.
        let c2 = Arc::clone(&connector);
        let second = tokio::spawn(async move { c2.connect("proxy.example.invalid", 443).await });
        let (len, _) = timeout(WAIT, probe_b.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(is_handshake_initiation(&buf[..len]), "{len} bytes");
        second.abort();
        let _ = second.await;
    }

    #[tokio::test]
    async fn enrolled_connector_refreshes_ingresses_from_discovery_after_failure() {
        use axum::{routing::get, Json, Router};

        let probe_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let probe_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr_a = probe_a.local_addr().unwrap();
        let addr_b = probe_b.local_addr().unwrap();
        let (_, pub_a) = generate_keypair();
        let (_, pub_b) = generate_keypair();
        let pub_b_b64 = encode_public_key(&pub_b);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = listener.local_addr().unwrap();
        let gw_origin = format!("http://{gw_addr}");
        let gw_origin_for_route = gw_origin.clone();
        let pub_b_for_route = pub_b_b64.clone();
        let endpoint_b = addr_b.to_string();
        let app = Router::new().route(
            "/.well-known/chan-gateway",
            get(move || {
                let origin = gw_origin_for_route.clone();
                let key = pub_b_for_route.clone();
                let ep = endpoint_b.clone();
                async move {
                    Json(serde_json::json!({
                        "kind": "chan-gateway",
                        "api_version": 1,
                        "identity_origin": origin,
                        "tunnel_url": "https://proxy.example.invalid/v1/tunnel",
                        "wireguard": {
                            "devserver_enrollment": true,
                            "devserver_enroll_url": format!("{origin}/devserver/v1/wireguard/enroll"),
                            "endpoint": ep,
                            "public_key": key,
                            "ingress_addresses": ["10.7.0.1"],
                            "allowed_ips": ["10.7.0.1/32"],
                            "persistent_keepalive": 25,
                            "ingresses": [
                                {"id": "p2", "endpoint": ep, "public_key": key}
                            ]
                        }
                    }))
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("gateway.json");
        let secret = parse_private_key(KEY_A).unwrap();
        let pub_client = encode_public_key(&PublicKey::from(&secret));
        let initial = PersistedGatewayEnrollment {
            version: 1,
            gateway_origin: gw_origin.clone(),
            devserver_id: crate::devserver_gateway::devserver_id_from_token("chan_pat_test"),
            tunnel_url: "https://proxy.example.invalid/v1/tunnel".into(),
            public_key: pub_client,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            ingress_addresses: vec!["10.7.0.1".parse().unwrap()],
            persistent_keepalive: Some(25),
            ingresses: vec![crate::devserver_gateway::PersistedIngress {
                id: "p1".into(),
                endpoint: addr_a.to_string(),
                public_key: encode_public_key(&pub_a),
            }],
        };
        initial.save(&state_path).unwrap();

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let enrolled = initial
            .into_enrolled_wireguard(
                dir.path().join("wireguard.key"),
                secret,
                Some(state_path.clone()),
                Some(client),
            )
            .unwrap();
        let connector = Arc::new(
            EnrolledWireguardConnector::with_refresh_interval(enrolled, Duration::ZERO).unwrap(),
        );

        // Signal a dial failure so the next connect refreshes discovery and
        // replaces the sole ingress p1 with p2.
        connector.notify_dial_failed();
        let c = Arc::clone(&connector);
        let dial = tokio::spawn(async move { c.connect("proxy.example.invalid", 443).await });
        let mut buf = [0u8; 256];
        let (len, _) = timeout(WAIT, probe_b.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(is_handshake_initiation(&buf[..len]), "{len} bytes");
        dial.abort();
        let _ = dial.await;
        server.abort();

        // Persisted gateway.json was updated atomically with p2.
        let reloaded = PersistedGatewayEnrollment::load(&state_path)
            .unwrap()
            .unwrap();
        assert_eq!(reloaded.ingresses.len(), 1);
        assert_eq!(reloaded.ingresses[0].id, "p2");
        assert_eq!(reloaded.ingresses[0].public_key, pub_b_b64);
    }

    #[test]
    fn resolve_enrolled_target_matches_peer_address_family() {
        let v4_peer = vec![Cidr::parse("10.7.0.2/32").unwrap()];
        let v6_peer = vec![Cidr::parse("fd00:7::2/128").unwrap()];
        let allowed = vec![
            Cidr::parse("10.7.0.1/32").unwrap(),
            Cidr::parse("fd00:7::1/128").unwrap(),
        ];
        let ingresses: Vec<IpAddr> =
            vec!["10.7.0.1".parse().unwrap(), "fd00:7::1".parse().unwrap()];

        assert_eq!(
            resolve_enrolled_target("proxy.example.com", &v4_peer, &allowed, &ingresses).unwrap(),
            "10.7.0.1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            resolve_enrolled_target("proxy.example.com", &v6_peer, &allowed, &ingresses).unwrap(),
            "fd00:7::1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            resolve_enrolled_target("10.7.0.1", &v4_peer, &allowed, &ingresses).unwrap(),
            "10.7.0.1".parse::<IpAddr>().unwrap()
        );
        // Family mismatch fails closed with NetworkUnreachable.
        let v4_only: Vec<IpAddr> = vec!["10.7.0.1".parse().unwrap()];
        let err =
            resolve_enrolled_target("proxy.example.com", &v6_peer, &allowed, &v4_only).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NetworkUnreachable);
    }

    #[tokio::test]
    async fn enrolled_connector_completes_preshared_key_handshake_and_refuses_mismatch() {
        use chan_wireguard::config::encode_private_key;
        use chan_wireguard::x25519::StaticSecret;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (server_secret, server_pub) = generate_keypair();
        let (client_secret, client_pub) = generate_keypair();
        let psk_good = [0x5au8; 32];
        let psk_wrong = [0x5bu8; 32];
        let psk_b64 = encode_private_key(&StaticSecret::from(psk_good));

        let server_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_udp.local_addr().unwrap();
        // Bind a dummy initiator address of the same family for Tunnel::start_on;
        // WireGuard roaming updates the responder's peer endpoint upon authenticating
        // the client's Noise_IKpsk2 initiation.
        let dummy_peer: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let server_cfg_text = format!(
            "[Interface]\nPrivateKey = {}\nAddress = 10.7.0.1/32\n\
             [Peer]\nPublicKey = {}\nPresharedKey = {}\nEndpoint = {}\nAllowedIPs = 10.7.0.2/32\n",
            encode_private_key(&server_secret),
            encode_public_key(&client_pub),
            psk_b64,
            dummy_peer,
        );
        let responder = Tunnel::start_on(
            Config::parse(&server_cfg_text).unwrap(),
            server_udp,
            dummy_peer,
        )
        .unwrap();
        let mut listener = responder.listen(443).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("wireguard.key");
        let persisted = PersistedGatewayEnrollment {
            version: 1,
            gateway_origin: "https://gw.example.invalid".into(),
            devserver_id: "ds-psk".into(),
            tunnel_url: "https://proxy.example.invalid/v1/tunnel".into(),
            public_key: encode_public_key(&client_pub),
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            ingress_addresses: vec!["10.7.0.1".parse().unwrap()],
            persistent_keepalive: Some(25),
            ingresses: vec![crate::devserver_gateway::PersistedIngress {
                id: "p1".into(),
                endpoint: server_addr.to_string(),
                public_key: encode_public_key(&server_pub),
            }],
        };

        // 1. Red case A: missing PSK on client fails handshake against PSK-protected responder.
        crate::devserver_gateway::write_preshared_key_file(
            &crate::devserver_gateway::psk_path_for_key(&key_path),
            None,
        )
        .unwrap();
        let no_psk_enrolled = persisted
            .clone()
            .into_enrolled_wireguard(
                key_path.clone(),
                StaticSecret::from(client_secret.to_bytes()),
                None,
                None,
            )
            .unwrap();
        let no_psk_connector = EnrolledWireguardConnector::new(no_psk_enrolled).unwrap();
        assert!(
            timeout(
                Duration::from_millis(600),
                no_psk_connector.connect("proxy.example.invalid", 443)
            )
            .await
            .is_err(),
            "handshake without PSK must not complete against a PSK-configured responder"
        );
        drop(no_psk_connector);

        // 2. Red case B: wrong 256-bit PSK on client fails handshake.
        crate::devserver_gateway::write_preshared_key_file(
            &crate::devserver_gateway::psk_path_for_key(&key_path),
            Some(&psk_wrong),
        )
        .unwrap();
        let wrong_psk_enrolled = persisted
            .clone()
            .into_enrolled_wireguard(
                key_path.clone(),
                StaticSecret::from(client_secret.to_bytes()),
                None,
                None,
            )
            .unwrap();
        let wrong_psk_connector = EnrolledWireguardConnector::new(wrong_psk_enrolled).unwrap();
        assert!(
            timeout(
                Duration::from_millis(600),
                wrong_psk_connector.connect("proxy.example.invalid", 443)
            )
            .await
            .is_err(),
            "handshake with mismatched PSK must not complete"
        );
        drop(wrong_psk_connector);

        // 3. Green case: matching 256-bit PSK loaded from sibling .psk completes Noise_IKpsk2
        // and carries bidirectional TCP stream bytes over the WireGuard tunnel.
        crate::devserver_gateway::write_preshared_key_file(
            &crate::devserver_gateway::psk_path_for_key(&key_path),
            Some(&psk_good),
        )
        .unwrap();
        let good_enrolled = persisted
            .into_enrolled_wireguard(key_path, client_secret, None, None)
            .unwrap();
        let good_connector = EnrolledWireguardConnector::new(good_enrolled).unwrap();
        let accept_task = tokio::spawn(async move {
            let mut server_stream = listener.accept().await.unwrap();
            let mut req = [0u8; 11];
            server_stream.read_exact(&mut req).await.unwrap();
            assert_eq!(&req, b"pq-wg-hello");
            server_stream.write_all(b"pq-wg-world").await.unwrap();
            server_stream.shutdown().await.unwrap();
        });

        let mut client_stream = timeout(WAIT, good_connector.connect("proxy.example.invalid", 443))
            .await
            .expect("matching PSK handshake completes within timeout")
            .unwrap();
        client_stream.write_all(b"pq-wg-hello").await.unwrap();
        let mut resp = Vec::new();
        timeout(WAIT, client_stream.read_to_end(&mut resp))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resp, b"pq-wg-world");
        timeout(WAIT, accept_task).await.unwrap().unwrap();
    }
}
