//! The mobile process's stable CONNECT proxy and retained WireGuard policy.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use base64::Engine;
use chan_wireguard::{ConnectProxy, HostRoute, ProtectedDestinations, ProxyRoute, Tunnel};
use futures::future::{BoxFuture, FutureExt, Shared};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_util::sync::CancellationToken;

use crate::config::{Gateway, WireguardProtection};

const RETIRE_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_HEAD: usize = 16 * 1024;
/// The launcher's words for a tunnel whose driver has stopped.
const STOPPED: &str = "stopped; connect the gateway again";
static NATIVE_PROXY: OnceLock<url::Url> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WsRoute {
    pub proxy: SocketAddr,
    pub host: String,
    pub port: u16,
}

fn is_direct_host(host: &str) -> bool {
    match host.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => host.eq_ignore_ascii_case("localhost"),
    }
}

fn proxy_socket_addr(proxy: &url::Url) -> Result<SocketAddr, String> {
    let host = proxy
        .host_str()
        .ok_or_else(|| "WireGuard: proxy URL has no host".to_string())?
        .trim_matches(|c| c == '[' || c == ']');
    let ip: IpAddr = host
        .parse()
        .map_err(|e| format!("WireGuard: invalid proxy host {host:?}: {e}"))?;
    let port = proxy
        .port_or_known_default()
        .ok_or_else(|| "WireGuard: proxy URL has no port".to_string())?;
    Ok(SocketAddr::new(ip, port))
}

/// Resolve the WireGuard CONNECT route for a WebSocket upgrade URI, mirroring
/// [`client_builder`]: loopback dials directly, and every non-loopback target
/// routes through `override_proxy` (tests) or `NATIVE_PROXY` (fail-closed on mobile).
pub(crate) fn ws_route(
    uri: &Uri,
    override_proxy: Option<&url::Url>,
) -> Result<Option<WsRoute>, String> {
    let Some(raw_host) = uri.host() else {
        return Ok(None);
    };
    let host = raw_host.trim_matches(|c| c == '[' || c == ']').to_string();
    if is_direct_host(&host) {
        return Ok(None);
    }
    let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
        Some("wss") | Some("https") => 443,
        _ => 80,
    });
    match override_proxy.or_else(|| NATIVE_PROXY.get()) {
        Some(proxy_url) => Ok(Some(WsRoute {
            proxy: proxy_socket_addr(proxy_url)?,
            host,
            port,
        })),
        None => {
            #[cfg(any(not(test), target_os = "ios", target_os = "android"))]
            return Err("WireGuard: native proxy has not been initialized".into());
            #[cfg(all(test, not(target_os = "ios"), not(target_os = "android")))]
            Ok(None)
        }
    }
}

pub(crate) async fn connect_through(
    proxy: SocketAddr,
    host: &str,
    port: u16,
) -> std::io::Result<TcpStream> {
    tokio::time::timeout(
        CONNECT_TIMEOUT,
        connect_through_unbounded(proxy, host, port),
    )
    .await
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("CONNECT {host}:{port} through the WireGuard proxy timed out"),
        )
    })?
}

async fn connect_through_unbounded(
    proxy: SocketAddr,
    host: &str,
    port: u16,
) -> std::io::Result<TcpStream> {
    let mut stream = TcpStream::connect(proxy).await?;
    stream.set_nodelay(true)?;
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut head = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        if stream.read(&mut byte).await? == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("the WireGuard proxy closed during CONNECT {authority}"),
            ));
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
        if head.len() >= MAX_RESPONSE_HEAD {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("the WireGuard proxy's CONNECT {authority} response head never ended"),
            ));
        }
    }
    let status = connect_status(&head).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("the WireGuard proxy answered CONNECT {authority} with no HTTP status line"),
        )
    })?;
    if status != 200 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("the WireGuard proxy answered {status} to CONNECT {authority}"),
        ));
    }
    Ok(stream)
}

fn connect_status(head: &[u8]) -> Option<u16> {
    let line_end = head.windows(2).position(|pair| pair == b"\r\n")?;
    let line = std::str::from_utf8(&head[..line_end]).ok()?;
    let mut parts = line.splitn(3, ' ');
    let version = parts.next()?;
    if !version.starts_with("HTTP/1.") {
        return None;
    }
    parts.next()?.parse().ok()
}

pub(crate) fn client_builder(
    builder: reqwest::ClientBuilder,
) -> Result<reqwest::ClientBuilder, String> {
    let builder = builder.no_proxy();
    match NATIVE_PROXY.get() {
        Some(proxy) => {
            let proxy = proxy.clone();
            Ok(
                builder.proxy(reqwest::Proxy::custom(move |url| match url.host_str() {
                    Some("localhost" | "127.0.0.1" | "::1" | "[::1]") => None,
                    _ => Some(proxy.clone()),
                })),
            )
        }
        None => {
            #[cfg(any(not(test), target_os = "ios", target_os = "android"))]
            return Err("WireGuard: native proxy has not been initialized".into());
            #[cfg(all(test, not(target_os = "ios"), not(target_os = "android")))]
            Ok(builder)
        }
    }
}

pub(crate) fn configured(gateway: &Gateway) -> bool {
    gateway.wireguard.is_some()
        || gateway.wireguard_enrollment.is_some()
        || gateway.wireguard_public_key.is_some()
}

pub(crate) struct Prepared {
    pub(crate) protection: WireguardProtection,
    configs: Result<Vec<IngressConfig>, String>,
}

impl Prepared {
    pub(crate) fn validate(&self) -> Result<(), String> {
        validate_protection(&self.protection)?;
        if let Ok(configs) = &self.configs {
            let mut ids = std::collections::HashSet::new();
            for config in configs {
                if !ids.insert(&config.id) {
                    return Err("WireGuard: duplicate ingress id".into());
                }
                for host in &config.hosts {
                    if host.addresses.iter().any(|address| {
                        !config
                            .config
                            .peer
                            .allowed_ips
                            .iter()
                            .any(|network| network.contains(*address))
                    }) {
                        return Err("WireGuard: a host address is outside AllowedIPs".into());
                    }
                }
            }
        }
        Ok(())
    }
}

fn validate_protection(protection: &WireguardProtection) -> Result<(), String> {
    let networks = crate::wireguard_keys::cidrs(&protection.networks)
        .ok_or("WireGuard: invalid protected networks")?;
    ProtectedDestinations {
        hosts: protection.hosts.clone(),
        networks,
    }
    .validate()
    .map_err(|error| format!("WireGuard: {error}"))
}

struct IngressConfig {
    id: String,
    fingerprint: [u8; 32],
    config: chan_wireguard::config::Config,
    hosts: Vec<HostRoute>,
    manual_file: Option<std::path::PathBuf>,
}

impl IngressConfig {
    fn new(
        id: String,
        config: chan_wireguard::config::Config,
        hosts: Vec<HostRoute>,
        manual_file: Option<std::path::PathBuf>,
    ) -> Self {
        let mut digest = Sha256::new();
        digest.update(format!("{config:?}{hosts:?}"));
        digest.update(config.private_key.to_bytes());
        if let Some(key) = config.peer.preshared_key {
            digest.update(key);
        }
        Self {
            id,
            fingerprint: digest.finalize().into(),
            config,
            hosts,
            manual_file,
        }
    }
}

/// Learn policy even when the private key cannot be loaded. Never derive a
/// wildcard from discovery's gateway-wide namespace: other nodes stay public.
pub(crate) fn prepare(gateway: &Gateway) -> Prepared {
    let mut protection = gateway.wireguard_protection.clone();
    let configs = (|| {
        if gateway.wireguard.is_some() && gateway.wireguard_enrollment.is_some() {
            return Err(
                "WireGuard: both a manual file and enrolled parameters are configured".into(),
            );
        }
        if let Some(enrollment) = &gateway.wireguard_enrollment {
            let allowed = crate::wireguard_keys::cidrs(&enrollment.allowed_ips)
                .filter(|nets| !nets.is_empty())
                .ok_or("WireGuard: invalid enrolled AllowedIPs")?;
            crate::wireguard_keys::validate_ingresses(&enrollment.ingresses, &allowed)
                .map_err(|()| "WireGuard: invalid enrolled ingresses")?;
            protection.retain(&WireguardProtection {
                hosts: enrollment
                    .ingresses
                    .iter()
                    .flat_map(|ingress| ingress.hosts.iter().map(|host| host.name.clone()))
                    .collect(),
                networks: allowed.iter().map(ToString::to_string).collect(),
            });
            if gateway.wireguard_pending_enrollment.is_some() {
                return Err(crate::wireguard_keys::FRESH_KEY_REQUIRED.into());
            }
            let key = gateway
                .wireguard_enrolled_key
                .as_deref()
                .ok_or("WireGuard: enrollment has no enrolled key")?;
            if gateway.wireguard_public_key.as_deref() != Some(key) {
                return Err(
                    "WireGuard: the selected key is not enrolled; connect again to enroll it"
                        .into(),
                );
            }
            enrollment
                .configs(key)?
                .into_iter()
                .zip(&enrollment.ingresses)
                .map(|(config, ingress)| {
                    Ok(IngressConfig::new(
                        format!("{}/{}", gateway.id, ingress.id),
                        config,
                        host_routes(&ingress.hosts),
                        None,
                    ))
                })
                .collect()
        } else if let Some(path) = &gateway.wireguard {
            let config =
                chan_wireguard::config::read_file(path).map_err(|e| format!("WireGuard: {e}"))?;
            protection.retain(&WireguardProtection {
                hosts: gateway
                    .wireguard_hosts
                    .iter()
                    .map(|host| host.name.clone())
                    .collect(),
                networks: config
                    .peer
                    .allowed_ips
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            });
            Ok(vec![IngressConfig::new(
                gateway.id.clone(),
                config,
                host_routes(&gateway.wireguard_hosts),
                Some(path.clone()),
            )])
        } else if gateway.wireguard_public_key.is_some() {
            Err("WireGuard: the selected key has not been enrolled".into())
        } else {
            Ok(Vec::new())
        }
    })();
    protection.hosts = protection
        .hosts
        .into_iter()
        .map(|host| host.to_ascii_lowercase())
        .collect();
    protection.retain(&WireguardProtection::default());
    Prepared {
        protection,
        configs,
    }
}

/// Reconcile only public enrolled parameters. Manual files retain their policy.
pub(crate) fn reconcile_discovery(
    gateway: &mut Gateway,
    discovery: &crate::devserver::GatewayDiscovery,
) -> Result<bool, String> {
    if !gateway.enabled || gateway.wireguard.is_some() {
        return Ok(false);
    }
    let (Some(enrollment), Some(entry)) = (&gateway.wireguard_enrollment, &discovery.wireguard)
    else {
        return Ok(false);
    };
    let Some(ingresses) = &entry.ingresses else {
        return Ok(false);
    };
    entry.validate()?;
    let mut next = enrollment.clone();
    next.ingresses = ingresses.clone();
    next.allowed_ips = entry
        .allowed_ips
        .clone()
        .ok_or("WireGuard: discovery has no AllowedIPs")?;
    next.persistent_keepalive = entry.persistent_keepalive;
    if &next == enrollment {
        return Ok(false);
    }
    gateway.wireguard_enrollment = Some(next);
    Ok(true)
}

fn host_routes(hosts: &[crate::config::WireguardHost]) -> Vec<HostRoute> {
    hosts
        .iter()
        .map(|host| HostRoute {
            name: host.name.clone(),
            addresses: host.addresses.clone(),
        })
        .collect()
}

#[cfg(test)]
fn next_ingress_instance() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

type RefreshResult = Shared<BoxFuture<'static, Result<(), String>>>;

/// Why a gateway's tunnel refresh did not end ready.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RefreshError {
    /// The wait ended with no ingress answered; the refreshes keep running.
    TimedOut,
    Failed(String),
}

impl std::fmt::Display for RefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut => f.write_str("WireGuard: authenticated tunnel refresh timed out"),
            Self::Failed(error) => f.write_str(error),
        }
    }
}

impl From<RefreshError> for String {
    fn from(error: RefreshError) -> Self {
        error.to_string()
    }
}

/// A tunnel refresh of this foreground period, shared by every recovery
/// that waits on it. A waiter that gives up leaves it running, so the next
/// waiter joins it instead of restarting the tunnel's handshake; an answer
/// is kept until its gateway's refresh succeeds, and a background aborts
/// it.
#[derive(Clone)]
struct InflightRefresh {
    result: RefreshResult,
    task: tokio::task::AbortHandle,
    /// Still running when its gateway's refresh succeeded without it. A
    /// later answer then belongs to no recovery and is not reused; a
    /// recovery that joins it while it runs claims it again.
    superseded: bool,
}

impl InflightRefresh {
    /// The refresh's answer once it has ended, whether or not a waiter has
    /// seen it yet.
    fn answer(&self) -> Option<Result<(), String>> {
        self.result.clone().now_or_never()
    }
}

#[derive(Clone)]
struct Ingress {
    id: String,
    fingerprint: [u8; 32],
    route: ProxyRoute,
    refresh: Option<InflightRefresh>,
    #[cfg(test)]
    instance: u64,
    #[cfg(test)]
    test_closed: bool,
}

impl Ingress {
    fn is_closed(&self) -> bool {
        #[cfg(test)]
        if self.test_closed {
            return true;
        }
        self.route.tunnel.is_closed()
    }
}

#[derive(Clone, Default)]
struct Row {
    routes: Vec<Ingress>,
    protection: WireguardProtection,
    refusal: Option<String>,
    configured: bool,
    suspended: bool,
    order: u64,
    ingress_refusals: Vec<(String, String)>,
}

#[derive(Clone, Default)]
struct Policy {
    rows: BTreeMap<String, Row>,
    retained: WireguardProtection,
    retiring: Vec<(String, CancellationToken)>,
    next_order: u64,
}

pub(crate) struct Fabric {
    proxy: Arc<ConnectProxy>,
    runtime: tokio::runtime::Handle,
    capability: OnceLock<Result<(), String>>,
    policy: Mutex<Policy>,
    lifecycle: AtomicU64,
    #[cfg(test)]
    pub(crate) refresh_attempts: AtomicU64,
    #[cfg(test)]
    pub(crate) fail_refresh: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(crate) probe_unavailable: std::sync::atomic::AtomicBool,
    /// Tunnel refreshes started, each one call to a tunnel.
    #[cfg(test)]
    pub(crate) refresh_calls: AtomicU64,
    /// Run the tunnel's own refresh instead of the stand-in.
    #[cfg(test)]
    pub(crate) real_refresh: std::sync::atomic::AtomicBool,
    /// The stand-in refresh answers once this gate opens or closes.
    #[cfg(test)]
    pub(crate) refresh_gate: Mutex<Arc<tokio::sync::Semaphore>>,
    /// The stand-in refresh answers `Err` instead of `Ok`.
    #[cfg(test)]
    pub(crate) refresh_fails: std::sync::atomic::AtomicBool,
    /// A gateway recovery's first backoff, in place of the production one.
    #[cfg(test)]
    pub(crate) first_recovery_backoff: Mutex<Option<Duration>>,
    #[cfg(test)]
    pub(crate) on_suspend: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    proxy_probe_answers: Mutex<std::collections::VecDeque<Result<bool, std::io::ErrorKind>>>,
}

impl Fabric {
    async fn bind_open() -> Result<Arc<Self>, String> {
        let proxy = ConnectProxy::bind_routed_with_loopback_bypass(
            Vec::new(),
            "127.0.0.1:0".parse().expect("loopback socket"),
        )
        .await
        .map_err(|error| format!("WireGuard: binding local proxy: {error}"))?;
        Ok(Arc::new(Self {
            proxy: Arc::new(proxy),
            runtime: tokio::runtime::Handle::current(),
            capability: OnceLock::new(),
            policy: Mutex::new(Policy::default()),
            lifecycle: AtomicU64::new(0),
            #[cfg(test)]
            refresh_attempts: AtomicU64::new(0),
            #[cfg(test)]
            fail_refresh: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            probe_unavailable: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            refresh_calls: AtomicU64::new(0),
            #[cfg(test)]
            real_refresh: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            refresh_gate: Mutex::new({
                let open = tokio::sync::Semaphore::new(0);
                open.close();
                Arc::new(open)
            }),
            #[cfg(test)]
            refresh_fails: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            first_recovery_backoff: Mutex::new(None),
            #[cfg(test)]
            on_suspend: Mutex::new(None),
            #[cfg(test)]
            proxy_probe_answers: Mutex::new(std::collections::VecDeque::new()),
        }))
    }

    #[cfg(test)]
    pub(crate) async fn bind() -> Result<Arc<Self>, String> {
        Self::bind_open().await
    }

    /// Keep loopback proxy requests closed until the phone proves its listener.
    pub(crate) async fn bind_for_mobile() -> Result<Arc<Self>, String> {
        let fabric = Self::bind_open().await?;
        fabric.set_proxy_loopback_allowed(false);
        Ok(fabric)
    }

    pub(crate) fn address(&self) -> SocketAddr {
        self.proxy.local_addr()
    }

    pub(crate) fn can_probe_proxy_listener(&self) -> bool {
        #[cfg(test)]
        return !self.probe_unavailable.load(Ordering::Relaxed);
        #[cfg(not(test))]
        true
    }

    /// The proxy owner authenticates a fresh listener answer without a
    /// launcher credential or a forwarded CONNECT.
    pub(crate) async fn probe_proxy_listener(&self) -> std::io::Result<bool> {
        #[cfg(test)]
        let answer = { self.proxy_probe_answers.lock().unwrap().pop_front() };
        #[cfg(test)]
        if let Some(answer) = answer {
            return answer.map_err(std::io::Error::from);
        }
        tokio::time::timeout(Duration::from_millis(500), self.proxy.probe_listener())
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "proxy probe timed out")
            })?
    }

    #[cfg(test)]
    pub(crate) fn queue_proxy_probe_for_test(&self, answer: Result<bool, std::io::ErrorKind>) {
        self.proxy_probe_answers.lock().unwrap().push_back(answer);
    }

    pub(crate) fn set_proxy_loopback_allowed(&self, allowed: bool) {
        self.proxy.set_loopback_allowed(allowed);
    }

    /// Proxy listener seam. The transport supplies the same-port replacement;
    /// foreground recovery proves the listener before starting gateway work.
    pub(crate) async fn restart_proxy_listener(&self) -> Result<(), String> {
        tracing::info!(
            port = self.address().port(),
            "proxy listener restart requested"
        );
        let proxy = Arc::clone(&self.proxy);
        // Close/rebind must finish even if a foreground command is cancelled.
        let addr = tokio::spawn(async move { proxy.restart_listener().await })
            .await
            .map_err(|error| format!("WireGuard: proxy listener restart task failed: {error}"))?
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::AddrInUse {
                    format!(
                        "WireGuard: local proxy port {} is taken: {error}",
                        self.address().port()
                    )
                } else {
                    format!("WireGuard: restarting local proxy listener: {error}")
                }
            })?;
        if addr != self.address() {
            return Err(format!(
                "WireGuard: proxy listener moved from {} to {addr}",
                self.address()
            ));
        }
        tracing::info!(port = addr.port(), "proxy listener restarted");
        Ok(())
    }

    pub(crate) fn install_native_proxy(&self) -> Result<(), String> {
        let url = url::Url::parse(&format!("http://{}", self.address()))
            .map_err(|error| error.to_string())?;
        NATIVE_PROXY
            .set(url)
            .map_err(|_| "WireGuard: native proxy already initialized".into())
    }

    pub(crate) fn set_capability(&self, capability: Result<(), String>) {
        let _ = self.capability.set(capability);
    }

    pub(crate) fn capability(&self) -> Result<(), String> {
        self.capability
            .get()
            .cloned()
            .unwrap_or_else(|| Err("WireGuard: WebView routing is not initialized".into()))
    }

    fn publish(&self, policy: &mut Policy, gateway: &str) -> Result<(), String> {
        let networks = crate::wireguard_keys::cidrs(&policy.retained.networks)
            .ok_or("WireGuard: invalid saved protected networks")?;
        let mut rows = policy.rows.values().collect::<Vec<_>>();
        rows.sort_by_key(|row| row.order);
        let routes = rows
            .into_iter()
            .flat_map(|row| {
                row.routes
                    .iter()
                    .map(|ingress| (ingress.id.clone(), ingress.route.clone()))
            })
            .collect();
        let retirement = self
            .proxy
            .replace_protected_routes(
                routes,
                ProtectedDestinations {
                    hosts: policy.retained.hosts.clone(),
                    networks,
                },
            )
            .map_err(|error| format!("WireGuard: publishing routes: {error}"))?;
        policy.retiring.retain(|(_, fence)| !fence.is_cancelled());
        let fence = CancellationToken::new();
        policy.retiring.push((gateway.to_string(), fence.clone()));
        // The task retains the original wait through any caller's timeout.
        self.runtime.spawn(async move {
            retirement.wait().await;
            fence.cancel();
        });
        Ok(())
    }

    pub(crate) fn protect(&self, protection: &WireguardProtection) -> Result<(), String> {
        validate_protection(protection)?;
        let mut current = self.policy.lock().unwrap();
        let mut policy = current.clone();
        policy.retained.retain(protection);
        self.publish(&mut policy, "")?;
        *current = policy;
        Ok(())
    }

    pub(crate) fn reconcile(&self, gateway: &Gateway, prepared: Prepared) -> Result<(), String> {
        prepared.validate()?;
        let mut current = self.policy.lock().unwrap();
        let mut policy = current.clone();
        policy.retained.retain(&prepared.protection);
        let globally_suspended = self.lifecycle.load(Ordering::Acquire) & 1 != 0;
        let previous = policy.rows.remove(&gateway.id).unwrap_or_else(|| {
            let order = policy.next_order;
            policy.next_order += 1;
            Row {
                order,
                suspended: globally_suspended,
                ..Row::default()
            }
        });
        let mut row = Row {
            protection: prepared.protection,
            configured: configured(gateway),
            order: previous.order,
            suspended: previous.suspended,
            ..Row::default()
        };
        let admissible = if !gateway.enabled {
            Err("WireGuard: disconnected".into())
        } else {
            self.capability()
        };
        match prepared.configs.and_then(|configs| {
            if row.configured {
                admissible.map(|()| configs)
            } else {
                Ok(configs)
            }
        }) {
            Err(reason) => row.refusal = Some(reason),
            Ok(configs) => {
                let _runtime = self.runtime.enter();
                for next in configs {
                    if let Some(ingress) = previous.routes.iter().find(|old| {
                        old.id == next.id && old.fingerprint == next.fingerprint && !old.is_closed()
                    }) {
                        row.routes.push(ingress.clone());
                        continue;
                    }
                    if let Some(file) = &next.manual_file {
                        if next.config.peer.preshared_key.is_none() {
                            tracing::warn!(
                                gateway = %gateway.id,
                                file = %file.display(),
                                "manual WireGuard file has no PresharedKey; traffic lacks post-quantum protection"
                            );
                        }
                    }
                    match Tunnel::start(next.config) {
                        Ok(tunnel) => row.routes.push(Ingress {
                            id: next.id,
                            fingerprint: next.fingerprint,
                            route: ProxyRoute {
                                tunnel,
                                hosts: next.hosts,
                            },
                            refresh: None,
                            #[cfg(test)]
                            instance: next_ingress_instance(),
                            #[cfg(test)]
                            test_closed: false,
                        }),
                        Err(error) => {
                            let reason = format!("WireGuard: {}: {error}", next.id);
                            row.refusal = Some(reason.clone());
                            row.ingress_refusals.push((next.id, reason));
                        }
                    }
                }
            }
        }
        // Unpark once the fabric is back in the foreground and this gateway reconciles cleanly.
        if !globally_suspended && gateway.enabled && row.refusal.is_none() {
            row.suspended = false;
        }
        policy.rows.insert(gateway.id.clone(), row);
        self.publish(&mut policy, &gateway.id)?;
        *current = policy;
        Ok(())
    }

    /// Synchronously deny before asynchronous connection/session cleanup.
    pub(crate) fn deny(&self, id: &str) -> Result<(), String> {
        let mut current = self.policy.lock().unwrap();
        let mut policy = current.clone();
        let globally_suspended = self.lifecycle.load(Ordering::Acquire) & 1 != 0;
        if let Some(row) = policy.rows.get_mut(id) {
            row.routes.clear();
            if !globally_suspended {
                row.suspended = false;
            }
            row.refusal = Some("WireGuard: disconnected".into());
        }
        self.publish(&mut policy, id)?;
        *current = policy;
        Ok(())
    }

    pub(crate) async fn settled(&self) -> Result<(), String> {
        let fences = self.policy.lock().unwrap().retiring.clone();
        tokio::time::timeout(RETIRE_TIMEOUT, async {
            for (_, fence) in fences {
                fence.cancelled().await;
            }
        })
        .await
        .map_err(|_| "WireGuard: previous connections are still closing; try again".into())
    }

    pub(crate) async fn settled_gateway(&self, id: &str) -> Result<(), String> {
        tokio::time::timeout(RETIRE_TIMEOUT, self.wait_retired(id))
            .await
            .map_err(|_| {
                "WireGuard: previous gateway connections are still closing; try again".into()
            })
    }

    pub(crate) async fn wait_retired(&self, id: &str) {
        let fences = self.policy.lock().unwrap().retiring.clone();
        for (gateway, fence) in fences {
            if gateway == id {
                fence.cancelled().await;
            }
        }
    }

    pub(crate) fn suspend(&self) {
        let mut policy = self.policy.lock().unwrap();
        for row in policy.rows.values_mut() {
            row.suspended = true;
            // A refresh left waiting would hold the tunnel's next one behind it.
            for ingress in &mut row.routes {
                if let Some(refresh) = ingress.refresh.take() {
                    refresh.task.abort();
                }
            }
        }
        self.lifecycle
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |epoch| {
                Some(epoch.wrapping_add(2) | 1)
            })
            .expect("infallible lifecycle update");
        drop(policy);
        #[cfg(test)]
        if let Some(hook) = self.on_suspend.lock().unwrap().as_ref() {
            hook();
        }
    }

    pub(crate) fn resume_ticket(&self) -> u64 {
        self.lifecycle.load(Ordering::Acquire)
    }

    pub(crate) fn resume(&self, ticket: u64) -> bool {
        self.lifecycle
            .compare_exchange(ticket, ticket & !1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn changes_routes(&self, id: &str, prepared: &Prepared, enabled: bool) -> bool {
        let policy = self.policy.lock().unwrap();
        let Some(row) = policy.rows.get(id) else {
            return true;
        };
        match &prepared.configs {
            Ok(configs) if enabled => {
                configs.len() != row.routes.len()
                    || configs.iter().zip(&row.routes).any(|(next, old)| {
                        next.id != old.id || next.fingerprint != old.fingerprint || old.is_closed()
                    })
            }
            _ => !row.routes.is_empty(),
        }
    }

    pub(crate) fn is_configured(&self, id: &str) -> bool {
        self.policy
            .lock()
            .unwrap()
            .rows
            .get(id)
            .is_some_and(|row| row.configured)
    }

    /// Refresh every ingress of a gateway in parallel without discarding
    /// live streams. `Ok` when every ingress's tunnel answered, through its
    /// new sockets, a handshake the refresh sent or adopted, or when `wait`
    /// ends with at least one answered and none failed; the others keep
    /// refreshing, and a later recovery joins them. A gateway without
    /// WireGuard answers `Ok` at once. Refused while the app is in the
    /// background.
    pub(crate) async fn refresh_gateway(
        &self,
        id: &str,
        wait: Duration,
    ) -> Result<(), RefreshError> {
        let failed = |error: &str| RefreshError::Failed(error.into());
        #[cfg(test)]
        {
            self.refresh_attempts.fetch_add(1, Ordering::Relaxed);
            if self.fail_refresh.load(Ordering::Relaxed) {
                return Err(failed("WireGuard: test refresh failed"));
            }
        }
        let refreshes = {
            let mut policy = self.policy.lock().unwrap();
            // `suspend` moves the lifecycle under this lock.
            if self.lifecycle.load(Ordering::Acquire) & 1 != 0 {
                return Err(failed(
                    "WireGuard: no tunnel refresh while the app is in the background",
                ));
            }
            let row = policy
                .rows
                .get_mut(id)
                .ok_or_else(|| failed("WireGuard: gateway route is missing"))?;
            if !row.configured {
                return Ok(());
            }
            if row.routes.is_empty() {
                return Err(failed("WireGuard: no active ingress to refresh"));
            }
            row.routes
                .iter_mut()
                .map(|ingress| self.join_refresh(ingress))
                .collect::<Vec<_>>()
        };
        let total = refreshes.len();
        let mut answers = refreshes
            .into_iter()
            .collect::<futures::stream::FuturesUnordered<_>>();
        let deadline = tokio::time::sleep(wait);
        tokio::pin!(deadline);
        let mut answered = 0;
        loop {
            // Answers first: an answer ready at the deadline counts.
            tokio::select! {
                biased;
                answer = futures::StreamExt::next(&mut answers) => match answer {
                    Some(Ok(())) => answered += 1,
                    Some(Err(error)) => return Err(RefreshError::Failed(error)),
                    None => break,
                },
                () = &mut deadline => {
                    if answered == 0 {
                        return Err(RefreshError::TimedOut);
                    }
                    tracing::warn!(gateway = %id, answered, total, "gateway refresh answered by some ingresses; the rest keep refreshing");
                    break;
                }
            }
        }
        self.release_refreshes(id);
        tracing::info!(gateway = %id, answered, total, "gateway ingress refresh authenticated");
        Ok(())
    }

    /// Resolves once the gateway has a refresh answered for the next
    /// attempt to join and none failed; at once when one already is. A
    /// failed refresh leaves it pending, so a retry keeps its backoff. A
    /// superseded refresh is no recovery's, and does not count.
    pub(crate) async fn refresh_answered(&self, id: &str) {
        loop {
            let refreshes = self
                .policy
                .lock()
                .unwrap()
                .rows
                .get(id)
                .map(|row| {
                    row.routes
                        .iter()
                        .filter_map(|ingress| ingress.refresh.clone())
                        .filter(|refresh| !refresh.superseded)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let answers = refreshes
                .iter()
                .map(InflightRefresh::answer)
                .collect::<Vec<_>>();
            if answers.iter().any(|answer| matches!(answer, Some(Err(_)))) {
                return futures::future::pending().await;
            }
            if answers.iter().any(Option::is_some) {
                return;
            }
            if refreshes.is_empty() {
                return futures::future::pending().await;
            }
            let _ =
                futures::future::select_all(refreshes.into_iter().map(|refresh| refresh.result))
                    .await;
        }
    }

    /// The ingress's refresh: the one running, or the one answered for a
    /// recovery of this foreground period; a new one when there is none, it
    /// failed, or its answer came after it was superseded.
    fn join_refresh(&self, ingress: &mut Ingress) -> RefreshResult {
        if let Some(current) = &mut ingress.refresh {
            match current.answer() {
                None => {
                    current.superseded = false;
                    return current.result.clone();
                }
                Some(Ok(())) if !current.superseded => return current.result.clone(),
                Some(_) => {}
            }
        }
        let task = self
            .runtime
            .spawn(self.start_refresh(ingress.route.tunnel.clone()));
        let abort = task.abort_handle();
        let result = async move {
            task.await
                .unwrap_or_else(|error| Err(format!("WireGuard: tunnel refresh stopped: {error}")))
        }
        .boxed()
        .shared();
        ingress.refresh = Some(InflightRefresh {
            result: result.clone(),
            task: abort,
            superseded: false,
        });
        result
    }

    /// Once the gateway's refresh succeeded, forget its answered refreshes,
    /// so the next recovery refreshes again, and mark the running ones
    /// superseded: a later recovery joins them, but their answers are not
    /// kept for it.
    fn release_refreshes(&self, id: &str) {
        if let Some(row) = self.policy.lock().unwrap().rows.get_mut(id) {
            for ingress in &mut row.routes {
                let Some(refresh) = &mut ingress.refresh else {
                    continue;
                };
                if refresh.answer().is_some() {
                    ingress.refresh = None;
                } else {
                    refresh.superseded = true;
                }
            }
        }
    }

    fn start_refresh(&self, tunnel: Tunnel) -> BoxFuture<'static, Result<(), String>> {
        #[cfg(test)]
        {
            self.refresh_calls.fetch_add(1, Ordering::AcqRel);
            if !self.real_refresh.load(Ordering::Acquire) {
                let gate = Arc::clone(&self.refresh_gate.lock().unwrap());
                let fails = self.refresh_fails.load(Ordering::Acquire);
                return async move {
                    let _ = gate.acquire().await;
                    if fails {
                        return Err("WireGuard: test tunnel refresh failed".into());
                    }
                    Ok(())
                }
                .boxed();
            }
        }
        refresh_tunnel(tunnel).boxed()
    }

    pub(crate) fn require_destination(&self, id: &str, origin: &str) -> Result<(), String> {
        let policy = self.policy.lock().unwrap();
        let Some(row) = policy.rows.get(id) else {
            return Err("WireGuard: gateway transport is no longer available".into());
        };
        let url = url::Url::parse(origin).map_err(|error| error.to_string())?;
        let host = url.host_str().ok_or("WireGuard: destination has no host")?;
        let address = match url.host() {
            Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
            Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
            _ => None,
        };
        let protected = row.protection.is_empty()
            || row
                .protection
                .hosts
                .iter()
                .any(|pattern| host_matches(pattern, host))
            || address.is_some_and(|ip| {
                crate::wireguard_keys::cidrs(&row.protection.networks)
                    .is_some_and(|nets| nets.iter().any(|net| protected_address(net, ip)))
            });
        if !row.configured || !protected {
            return Ok(());
        }
        self.capability()?;
        if row.suspended {
            return Err("WireGuard: waiting for foreground recovery".into());
        }
        if policy
            .retiring
            .iter()
            .any(|(gateway, fence)| gateway == id && !fence.is_cancelled())
        {
            return Err("WireGuard: previous connections are still closing".into());
        }
        if row.routes.iter().any(|route| {
            !route.is_closed()
                && route
                    .route
                    .hosts
                    .iter()
                    .any(|mapped| host_matches(&mapped.name, host))
        }) {
            return Ok(());
        }
        if row.routes.iter().any(|route| {
            route.is_closed()
                && route
                    .route
                    .hosts
                    .iter()
                    .any(|mapped| host_matches(&mapped.name, host))
        }) {
            return Err(format!("WireGuard: {STOPPED}"));
        }
        if row
            .protection
            .hosts
            .iter()
            .any(|pattern| host_matches(pattern, host))
        {
            return Err(row
                .refusal
                .clone()
                .unwrap_or_else(|| "WireGuard: no active ingress for this destination".into()));
        }
        match &row.refusal {
            Some(reason) => Err(reason.clone()),
            None if row.routes.iter().any(|route| !route.is_closed()) => Ok(()),
            None if row.routes.iter().any(Ingress::is_closed) => {
                Err(format!("WireGuard: {STOPPED}"))
            }
            None => Err("WireGuard: no active ingress".into()),
        }
    }

    pub(crate) fn view(
        &self,
        id: &str,
    ) -> (
        Option<String>,
        Vec<chan_server::WireguardIngressStatus>,
        Option<String>,
    ) {
        let policy = self.policy.lock().unwrap();
        let Some(row) = policy.rows.get(id) else {
            return (None, Vec::new(), None);
        };
        let mut ingresses: Vec<_> = row
            .routes
            .iter()
            .map(|ingress| chan_server::WireguardIngressStatus {
                id: ingress
                    .id
                    .strip_prefix(&format!("{id}/"))
                    .unwrap_or(&ingress.id)
                    .to_string(),
                status: if ingress.is_closed() {
                    STOPPED
                } else {
                    match ingress.route.tunnel.status().handshake {
                        chan_wireguard::HandshakeState::Live(_) => "connected",
                        chan_wireguard::HandshakeState::Never => "connecting",
                        chan_wireguard::HandshakeState::Lost(_) => "disconnected",
                    }
                }
                .into(),
            })
            .collect();
        ingresses.extend(row.ingress_refusals.iter().map(|(ingress, reason)| {
            chan_server::WireguardIngressStatus {
                id: ingress
                    .strip_prefix(&format!("{id}/"))
                    .unwrap_or(ingress)
                    .to_string(),
                status: reason.clone(),
            }
        }));
        let status = ingresses
            .iter()
            .find(|ingress| ingress.status == STOPPED)
            .or_else(|| {
                ingresses
                    .iter()
                    .find(|ingress| ingress.status != "connected")
            })
            .or_else(|| ingresses.first())
            .map(|ingress| ingress.status.clone());
        (
            status,
            ingresses,
            row.refusal.clone().filter(|_| row.configured),
        )
    }

    #[cfg(test)]
    pub(crate) fn mark_closed_for_test(&self, gateway_id: &str, ingress_id: &str) {
        let mut policy = self.policy.lock().unwrap();
        let ingress = policy
            .rows
            .get_mut(gateway_id)
            .expect("test gateway row")
            .routes
            .iter_mut()
            .find(|route| route.id == ingress_id)
            .expect("test ingress");
        ingress.test_closed = true;
    }

    #[cfg(test)]
    pub(crate) fn ingress_instances(&self, gateway_id: &str) -> Vec<(String, u64)> {
        self.policy
            .lock()
            .unwrap()
            .rows
            .get(gateway_id)
            .map(|row| {
                row.routes
                    .iter()
                    .map(|route| (route.id.clone(), route.instance))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn hold_retirement_for_test(&self, gateway_id: &str) -> CancellationToken {
        let fence = CancellationToken::new();
        self.policy
            .lock()
            .unwrap()
            .retiring
            .push((gateway_id.into(), fence.clone()));
        fence
    }

    #[cfg(test)]
    pub(crate) fn ingress_tunnels_for_test(&self, gateway_id: &str) -> Vec<(String, Tunnel)> {
        self.policy
            .lock()
            .unwrap()
            .rows
            .get(gateway_id)
            .map(|row| {
                row.routes
                    .iter()
                    .map(|route| (route.id.clone(), route.route.tunnel.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) async fn shut_down_ingress_for_test(&self, gateway_id: &str, ingress_id: &str) {
        let tunnel = {
            let policy = self.policy.lock().unwrap();
            policy
                .rows
                .get(gateway_id)
                .expect("test gateway row")
                .routes
                .iter()
                .find(|route| route.id == ingress_id)
                .expect("test ingress")
                .route
                .tunnel
                .clone()
        };
        let scratch = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(
                Vec::new(),
                "127.0.0.1:0".parse().expect("loopback socket"),
            )
            .await
            .unwrap(),
        );
        let _install = scratch
            .replace_protected_routes(
                vec![(
                    "kill".into(),
                    ProxyRoute {
                        tunnel: tunnel.clone(),
                        hosts: Vec::new(),
                    },
                )],
                ProtectedDestinations::default(),
            )
            .unwrap();
        let retirement = scratch
            .replace_protected_routes(Vec::new(), ProtectedDestinations::default())
            .unwrap();
        retirement.wait().await;
        assert!(tunnel.is_closed());
    }
}

// Match the proxy's explicit mapped-IPv6 alias rule; ::/0 remains IPv6-only.
fn protected_address(network: &chan_wireguard::config::Cidr, address: IpAddr) -> bool {
    if network.contains(address) {
        return true;
    }
    let alias = match address {
        IpAddr::V4(address) => match network.addr {
            IpAddr::V6(prefix) if network.prefix >= 96 && prefix.to_ipv4_mapped().is_some() => {
                Some(IpAddr::V6(address.to_ipv6_mapped()))
            }
            _ => None,
        },
        IpAddr::V6(address) => address.to_ipv4_mapped().map(IpAddr::V4),
    };
    alias.is_some_and(|address| network.contains(address))
}

fn host_matches(pattern: &str, host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let pattern = pattern.to_ascii_lowercase();
    match pattern.strip_prefix("*.") {
        Some(suffix) => host
            .strip_suffix(suffix)
            .is_some_and(|prefix| prefix.ends_with('.') && prefix.len() > 1),
        None => pattern == host,
    }
}

/// A stale native session must not publish cookies or navigate after teardown.
#[derive(Clone)]
pub struct AccessGuard {
    state: Weak<crate::AppState>,
    id: String,
    gateway: String,
    generation: u64,
    #[cfg(any(test, feature = "test-support"))]
    test_epoch: Option<(String, Arc<AtomicU64>)>,
}

impl AccessGuard {
    /// Construct a synthetic protected origin for cookie epoch tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test_epoch(origin: &str, epoch: Arc<AtomicU64>) -> Self {
        Self {
            state: Weak::new(),
            id: String::new(),
            gateway: String::new(),
            generation: 0,
            test_epoch: Some((origin.to_string(), epoch)),
        }
    }

    pub(crate) fn new(
        state: &Arc<crate::AppState>,
        id: &str,
        gateway: &str,
        generation: u64,
    ) -> Result<Option<Self>, String> {
        let selected = state
            .store
            .lock()
            .unwrap()
            .get()
            .map_err(|error| error.to_string())?
            .gateways
            .into_iter()
            .find(|row| row.id == gateway)
            .ok_or("gateway was removed")?;
        Ok(configured(&selected).then(|| Self {
            state: Arc::downgrade(state),
            id: id.into(),
            gateway: gateway.into(),
            generation,
            #[cfg(any(test, feature = "test-support"))]
            test_epoch: None,
        }))
    }

    /// Hold the exact-origin writer until the native cookie callback completes.
    pub fn cookie_writer(&self, origin: &str) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
        self.check(origin)?;
        self.state
            .upgrade()
            .ok_or("WireGuard: connection closed")?
            .cookie_writer(origin)
    }

    /// Capture the current foreground epoch before a native write.
    pub fn epoch(&self) -> Result<u64, String> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some((_, epoch)) = &self.test_epoch {
            return Ok(epoch.load(Ordering::Acquire) & !1);
        }
        let state = self.state.upgrade().ok_or("WireGuard: connection closed")?;
        let fabric = state
            .gateway_manager
            .fabric
            .get()
            .ok_or("WireGuard: transport is unavailable")?;
        Ok(fabric.resume_ticket() & !1)
    }

    /// Reject a write that crossed a background or policy transition.
    pub fn check_epoch(&self, origin: &str, epoch: u64) -> Result<(), String> {
        if self.epoch()? != epoch {
            return Err("WireGuard: request crossed a background transition".into());
        }
        self.check(origin)
    }

    /// Verify this connection still owns the protected origin.
    pub fn check(&self, origin: &str) -> Result<(), String> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some((expected, epoch)) = &self.test_epoch {
            if origin != expected || epoch.load(Ordering::Acquire) & 1 != 0 {
                return Err("WireGuard: protected origin is unavailable".into());
            }
            return Ok(());
        }
        let state = self.state.upgrade().ok_or("WireGuard: connection closed")?;
        if state.native_policy_generation(&self.id) != self.generation {
            return Err("WireGuard: connection was superseded".into());
        }
        let fabric = state
            .gateway_manager
            .fabric
            .get()
            .ok_or("WireGuard: transport is unavailable")?;
        fabric.require_destination(&self.gateway, origin)
    }
}

impl crate::config::WireguardEnrollment {
    /// Build each node's tunnel from one key read. No file is written.
    pub fn configs(
        &self,
        enrolled_key: &str,
    ) -> Result<Vec<chan_wireguard::config::Config>, String> {
        let invalid = || "WireGuard: invalid enrolled tunnel parameters".to_string();
        let addresses = crate::wireguard_keys::cidrs(&self.addresses)
            .filter(|v| !v.is_empty())
            .ok_or_else(invalid)?;
        let allowed_ips = crate::wireguard_keys::cidrs(&self.allowed_ips)
            .filter(|v| !v.is_empty())
            .ok_or_else(invalid)?;
        if self.persistent_keepalive == Some(0) {
            return Err(invalid());
        }
        crate::wireguard_keys::validate_ingresses(&self.ingresses, &allowed_ips)
            .map_err(|_| invalid())?;
        let private_key = crate::wireguard_keys::read_key_file(&self.key_file)?;
        if base64::engine::general_purpose::STANDARD
            .encode(chan_wireguard::x25519::PublicKey::from(&private_key).as_bytes())
            != enrolled_key
        {
            return Err("WireGuard: the key file does not hold the enrolled key; connect again to enroll it".into());
        }
        let preshared_key = crate::wireguard_keys::read_psk_file(
            &crate::wireguard_keys::psk_path_for_key_file(&self.key_file),
        )?;
        self.ingresses
            .iter()
            .map(|ingress| {
                Ok(chan_wireguard::config::Config {
                    private_key: private_key.clone(),
                    addresses: addresses.clone(),
                    mtu: None,
                    peer: chan_wireguard::config::Peer {
                        public_key: parse_public_key(&ingress.public_key).map_err(|_| invalid())?,
                        preshared_key,
                        endpoint: chan_wireguard::config::Endpoint::parse(&ingress.endpoint)
                            .map_err(|_| invalid())?,
                        allowed_ips: allowed_ips.clone(),
                        persistent_keepalive: self.persistent_keepalive,
                    },
                })
            })
            .collect()
    }
}

fn parse_public_key(value: &str) -> Result<chan_wireguard::x25519::PublicKey, ()> {
    let bytes: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(value)
        .map_err(|_| ())?
        .try_into()
        .map_err(|_| ())?;
    Ok(chan_wireguard::x25519::PublicKey::from(bytes))
}

async fn refresh_tunnel(tunnel: Tunnel) -> Result<(), String> {
    tunnel
        .refresh()
        .await
        .map_err(|error| format!("WireGuard: authenticated tunnel refresh failed: {error}"))
}

/// Persist newly validated policy before admitting its destinations.
pub(crate) fn reconcile_saved(state: &crate::AppState, id: &str) -> Result<(), String> {
    let Some(fabric) = state.gateway_manager.fabric.get() else {
        return Ok(());
    };
    let mut store = state.store.lock().unwrap();
    let mut config = store.get().map_err(|error| error.to_string())?;
    if !state.gateway_manager.transport_ready(id) {
        fabric.deny(id)?;
        return Err("WireGuard: gateway teardown is still pending".into());
    }
    let gateway = config
        .gateways
        .iter_mut()
        .find(|gateway| gateway.id == id)
        .ok_or("gateway was removed")?;
    let prepared = prepare(gateway);
    prepared.validate()?;
    let changed = gateway.wireguard_protection != prepared.protection;
    gateway.wireguard_protection = prepared.protection.clone();
    let gateway = gateway.clone();
    if changed {
        store.save(&config).map_err(|error| error.to_string())?;
    }
    if fabric.changes_routes(id, &prepared, gateway.enabled) {
        if let Some(invalidate) = state.gateway_manager.transport_invalidate.get() {
            invalidate(id);
        }
    }
    fabric.reconcile(&gateway, prepared)
}

pub(crate) fn invalidate_native<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    gateway: &str,
) {
    for id in state.invalidate_gateway_native(gateway) {
        state.remove_devserver(&id);
        stop_selected(app, state, &id);
    }
    crate::refresh_launcher(app, state);
}

#[derive(Clone)]
pub(crate) struct Selected {
    pub(crate) id: String,
    origin: String,
    generation: u64,
    navigation_epoch: u64,
}

impl Selected {
    fn can_stop(&self, state: &crate::AppState) -> bool {
        state.navigation_epoch.load(Ordering::Acquire) == self.navigation_epoch
            && state.selected_wireguard.lock().unwrap().is_none()
            && state.native_policy_generation(&self.id) != self.generation
    }
}

#[cfg(test)]
pub(crate) fn select_for_test(state: &crate::AppState, id: &str, origin: &str) {
    let navigation_epoch = state.navigation_epoch.load(Ordering::Acquire);
    *state.selected_wireguard.lock().unwrap() = Some(Selected {
        id: id.to_string(),
        origin: origin.to_string(),
        generation: state.native_policy_generation(id),
        navigation_epoch,
    });
}

pub(crate) fn stop_selected<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    id: &str,
) {
    use tauri::Manager;
    let selected = {
        let mut selected = state.selected_wireguard.lock().unwrap();
        if selected.as_ref().is_some_and(|selected| selected.id == id) {
            selected.take()
        } else {
            None
        }
    };
    let Some(selected) = selected else {
        return;
    };
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let app_for_stop = app.clone();
    let (send, receive) = tokio::sync::oneshot::channel();
    if let Err(error) = app.run_on_main_thread(move || {
        let state = app_for_stop.state::<Arc<crate::AppState>>();
        // A queued return home must not replace a successor's navigation.
        if selected.can_stop(&state)
            && window
                .url()
                .is_ok_and(|url| url.origin().ascii_serialization() == selected.origin)
        {
            #[cfg(any(test, target_os = "ios", target_os = "android"))]
            if let Err(error) = state
                .platform()
                .and_then(|platform| platform.stop_webview_loading(window.label()))
            {
                tracing::warn!(%error, "stopping the WireGuard page failed");
            }
            if state.listeners_proved.load(Ordering::Acquire) {
                if let Err(error) = crate::mobile_auth::navigate_main_to_launcher(&window, &state) {
                    tracing::warn!(%error, "returning from WireGuard page failed");
                }
            } else {
                crate::show_computers_unavailable(&window, &state);
                crate::mobile_auth::schedule_listener_recovery(&app_for_stop);
            }
        }
        let _ = send.send(());
    }) {
        tracing::warn!(%error, "dispatching WireGuard page stop failed");
        return;
    }
    tauri::async_runtime::spawn(async move {
        if tokio::time::timeout(Duration::from_secs(5), receive)
            .await
            .is_err()
        {
            tracing::warn!("WireGuard page stop remains pending; transport stays denied");
        }
    });
}

pub(crate) async fn navigate<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    conn: &crate::devserver::DevserverConn,
    window: tauri::WebviewWindow<R>,
    url: url::Url,
    epoch: Option<u64>,
) -> Result<(), String> {
    navigate_guarded(
        app,
        state,
        id,
        conn,
        window,
        url,
        NavigationFence {
            operation_epoch: epoch,
            reconnect: None,
        },
    )
    .await
}

#[derive(Clone, Copy)]
pub(crate) struct NavigationFence {
    pub operation_epoch: Option<u64>,
    pub reconnect: Option<(u64, u64)>,
}

pub(crate) async fn navigate_guarded<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    conn: &crate::devserver::DevserverConn,
    window: tauri::WebviewWindow<R>,
    url: url::Url,
    fence: NavigationFence,
) -> Result<(), String> {
    let access = conn
        .gateway
        .as_ref()
        .and_then(|gateway| gateway.access.clone());
    let state = Arc::clone(state);
    let id = id.to_string();
    let (send, receive) = tokio::sync::oneshot::channel();
    let expired = CancellationToken::new();
    let queued = expired.clone();
    app.run_on_main_thread(move || {
        let navigate = || {
            if queued.is_cancelled() {
                return Err("gateway navigation expired".into());
            }
            let origin = url.origin().ascii_serialization();
            if let Some(access) = &access {
                let epoch = fence
                    .operation_epoch
                    .ok_or("WireGuard: navigation has no operation epoch")?;
                access.check_epoch(&origin, epoch)?;
            }
            let navigation_epoch = if let Some((_, expected)) = fence.reconnect {
                let next = expected.wrapping_add(1);
                state
                    .navigation_epoch
                    .compare_exchange(expected, next, Ordering::AcqRel, Ordering::Acquire)
                    .map_err(|_| "a newer navigation superseded the reconnect".to_string())?;
                next
            } else {
                state.navigation_epoch.fetch_add(1, Ordering::AcqRel) + 1
            };
            let previous_selected = {
                let mut selected = state.selected_wireguard.lock().unwrap();
                let previous = selected.clone();
                *selected = access.map(|access| Selected {
                    id: id.clone(),
                    origin: origin.clone(),
                    generation: access.generation,
                    navigation_epoch,
                });
                previous
            };
            if let Err(error) = crate::navigate_main(&window, &state, url.clone()) {
                if state.navigation_epoch.load(Ordering::Acquire) == navigation_epoch {
                    *state.selected_wireguard.lock().unwrap() = previous_selected;
                }
                return Err(error.to_string());
            }
            *state.main_url.lock().unwrap() = Some(url);
            if state.navigation_epoch.load(Ordering::Acquire) == navigation_epoch {
                crate::mobile_auth::record_last_remote_origin(&state, &origin, &id);
            }
            Ok(())
        };
        let result = if let Some((generation, _)) = fence.reconnect {
            state
                .at_native_policy_generation(&id, generation, navigate)
                .ok_or_else(|| "the devserver connection was superseded".to_string())
                .and_then(|result| result)
        } else {
            navigate()
        };
        let _ = send.send(result);
    })
    .map_err(|error| error.to_string())?;
    let result = tokio::time::timeout(Duration::from_secs(5), receive).await;
    expired.cancel();
    result
        .map_err(|_| "gateway navigation timed out".to_string())?
        .map_err(|_| "gateway navigation cancelled".to_string())?
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use chan_server::GatewayRegistry;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn gateway() -> Gateway {
        serde_json::from_value(
            serde_json::json!({"id":"gw-12345678", "url":"https://identity.example"}),
        )
        .unwrap()
    }

    fn manual(dir: &std::path::Path) -> Gateway {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("client.conf");
        std::fs::write(&path, format!("[Interface]\nPrivateKey = {}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n", base64::engine::general_purpose::STANDARD.encode([1u8;32]), base64::engine::general_purpose::STANDARD.encode([2u8;32]))).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut gateway = gateway();
        gateway.wireguard = Some(path);
        gateway.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.private.example".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gateway
    }

    pub(crate) async fn fabric() -> Arc<Fabric> {
        let fabric = Fabric::bind().await.unwrap();
        fabric.set_capability(Ok(()));
        fabric
    }

    #[tokio::test]
    async fn removal_keeps_protection_and_retires_an_existing_direct_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (closed, observed_close) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 4096];
            assert!(stream.read(&mut bytes).await.unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
            assert_eq!(stream.read(&mut bytes).await.unwrap(), 0);
            let _ = closed.send(());
            // A new dial would be a direct bypass, not a legitimate retry.
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
        });
        let fabric = fabric().await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .proxy(reqwest::Proxy::all(format!("http://{}", fabric.address())).unwrap())
            .build()
            .unwrap();
        let url = format!("http://localhost.:{}/sentinel", address.port());
        // Deliberate direct control proves the sentinel is reachable.
        assert_eq!(
            client.get(&url).send().await.unwrap().text().await.unwrap(),
            "ok"
        );
        let mut gateway = gateway();
        gateway.wireguard = Some("/missing/client.conf".into());
        gateway.wireguard_protection.networks = vec!["127.0.0.1/32".into()];
        fabric.reconcile(&gateway, prepare(&gateway)).unwrap();
        fabric.settled().await.unwrap();
        observed_close.await.unwrap();
        fabric.deny(&gateway.id).unwrap();
        fabric.settled().await.unwrap();
        let response = client.get(&url).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn unsupported_wireguard_preserves_public_non_ingress_nodes() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = manual(dir.path());
        let fabric = Fabric::bind().await.unwrap();
        fabric.set_capability(Err("WireGuard requires iOS 17".into()));
        fabric.reconcile(&gateway, prepare(&gateway)).unwrap();
        fabric.settled().await.unwrap();
        assert!(fabric
            .require_destination(&gateway.id, "https://tenant.private.example")
            .unwrap_err()
            .contains("iOS 17"));
        assert!(fabric
            .require_destination(&gateway.id, "https://tenant.public.example")
            .is_ok());
        assert!(fabric.view(&gateway.id).0.is_none());
    }

    #[tokio::test]
    async fn an_older_foreground_task_cannot_resume_after_another_background() {
        let fabric = fabric().await;
        fabric.suspend();
        let old = fabric.resume_ticket();
        fabric.suspend();
        assert!(!fabric.resume(old));
        let current = fabric.resume_ticket();
        assert_ne!(current & 1, 0);
        assert!(fabric.resume(current));
        assert_eq!(fabric.resume_ticket() & 1, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_retains_the_original_fence_through_later_publication() {
        let fabric = fabric().await;
        let original = CancellationToken::new();
        fabric
            .policy
            .lock()
            .unwrap()
            .retiring
            .push(("original".into(), original.clone()));
        assert!(fabric.settled().await.is_err());
        fabric.protect(&WireguardProtection::default()).unwrap();
        assert!(fabric.settled().await.is_err());
        original.cancel();
        fabric.settled().await.unwrap();
    }

    #[tokio::test]
    async fn native_guard_refuses_a_late_callback_after_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = manual(dir.path());
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let mut config = store.lock().unwrap().get().unwrap();
        config.gateways.push(gateway.clone());
        store.lock().unwrap().save(&config).unwrap();
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = fabric().await;
        fabric.reconcile(&gateway, prepare(&gateway)).unwrap();
        fabric.settled().await.unwrap();
        assert!(state.gateway_manager.fabric.set(fabric).is_ok());
        let id = crate::gateway::synthesized_row_id(&gateway.id, "owner", "device");
        let guard = AccessGuard::new(
            &state,
            &id,
            &gateway.id,
            state.native_policy_generation(&id),
        )
        .unwrap()
        .unwrap();
        guard.check("https://tenant.private.example").unwrap();
        let old_epoch = guard.epoch().unwrap();
        let fabric = state.gateway_manager.fabric.get().unwrap();
        fabric.suspend();
        assert!(guard.check("https://tenant.private.example").is_err());
        let ticket = fabric.resume_ticket();
        assert!(fabric.resume(ticket));
        fabric.reconcile(&gateway, prepare(&gateway)).unwrap();
        fabric.settled_gateway(&gateway.id).await.unwrap();
        let recovered_epoch = guard.epoch().unwrap();
        guard
            .check_epoch("https://tenant.private.example", recovered_epoch)
            .unwrap();
        guard
            .check_epoch("https://tenant.private.example", recovered_epoch)
            .unwrap();
        guard.check("https://tenant.private.example").unwrap();
        assert!(guard
            .check_epoch("https://tenant.private.example", old_epoch)
            .is_err());
        guard
            .check_epoch("https://tenant.private.example", guard.epoch().unwrap())
            .unwrap();
        let origin = "https://tenant.private.example";
        let writer = guard.cookie_writer(origin).unwrap();
        let cookie = Arc::new(Mutex::new(String::new()));
        let old_cookie = Arc::clone(&cookie);
        // A timed-out caller leaves its submitted callback owning the writer.
        let cancelled = CancellationToken::new();
        let late_completion = move || {
            *old_cookie.lock().unwrap() = "old".into();
            drop(writer);
        };
        cancelled.cancel();
        state.invalidate_gateway_native(&gateway.id);
        assert!(guard.check(origin).unwrap_err().contains("superseded"));
        let successor = AccessGuard::new(
            &state,
            &id,
            &gateway.id,
            state.native_policy_generation(&id),
        )
        .unwrap()
        .unwrap();
        assert!(successor.cookie_writer(origin).is_err());
        assert!(state.cookie_writer(origin).is_err());
        late_completion();
        let successor_writer = successor.cookie_writer(origin).unwrap();
        *cookie.lock().unwrap() = "successor".into();
        assert_eq!(*cookie.lock().unwrap(), "successor");
        drop(successor_writer);
        let plain_writer = state.cookie_writer(origin).unwrap();
        assert!(successor.cookie_writer(origin).is_err());
        drop(plain_writer);
        assert!(successor.cookie_writer(origin).is_ok());
    }

    #[tokio::test]
    async fn plain_navigation_supersedes_a_queued_wireguard_return_home() {
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let origin = "https://tenant.private.example";
        let selected = Selected {
            id: "old".into(),
            origin: origin.into(),
            generation: state.native_policy_generation("old"),
            navigation_epoch: state.navigation_epoch.load(Ordering::Acquire),
        };
        state.bump_native_policy_generation("old");
        assert!(selected.can_stop(&state));
        let app = tauri::test::mock_app();
        let window = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(origin.parse().unwrap()),
        )
        .build()
        .unwrap();
        let conn = crate::devserver::DevserverConn {
            https: false,
            host: "tenant.private.example".into(),
            port: 443,
            token: String::new(),
            name: "plain".into(),
            gateway: None,
        };
        navigate(
            app.handle(),
            &state,
            "plain",
            &conn,
            window,
            origin.parse().unwrap(),
            None,
        )
        .await
        .unwrap();
        assert!(state.selected_wireguard.lock().unwrap().is_none());
        assert!(!selected.can_stop(&state));
    }

    #[tokio::test]
    async fn registry_save_failure_preserves_the_live_policy_and_saved_protection() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = manual(dir.path());
        let config_dir = dir.path().join("config");
        std::fs::create_dir(&config_dir).unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            config_dir.join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());
        let registry = crate::config::GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&state.gateway_remove_hook),
            Arc::clone(&state.gateway_manager),
        );
        let row = registry
            .add(chan_server::GatewayInput {
                url: gateway.url.clone(),
                label: None,
                wireguard: Some(gateway.wireguard.unwrap().display().to_string()),
            })
            .unwrap();
        fabric.settled().await.unwrap();
        let saved = store.lock().unwrap().get().unwrap();
        assert_eq!(
            saved.gateways[0].wireguard_protection.networks,
            ["10.7.0.0/24"]
        );
        let before = fabric.view(&row.id).0;
        store.lock().unwrap().fail_save_for_test(false, 0);
        let refused = registry.remove(&row.id);
        assert!(refused.is_err());
        assert_eq!(fabric.view(&row.id).0, before);
        assert_eq!(
            store.lock().unwrap().get().unwrap().gateways,
            saved.gateways
        );
        assert!(registry.remove(&row.id).unwrap());
        assert!(fabric.view(&row.id).0.is_none());
        assert!(fabric
            .policy
            .lock()
            .unwrap()
            .retained
            .networks
            .contains(&"10.7.0.0/24".into()));
    }

    #[test]
    fn missing_key_retains_only_validated_enrolled_ingress_destinations() {
        let dir = tempfile::tempdir().unwrap();
        let mut gateway = gateway();
        gateway.wireguard_public_key = Some("key".into());
        gateway.wireguard_enrolled_key = Some("key".into());
        gateway.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: dir.path().join("missing.key"),
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.0/24".into()],
            persistent_keepalive: Some(25),
            ingresses: vec![crate::config::WireguardIngress {
                id: "private".into(),
                endpoint: "127.0.0.1:9".into(),
                public_key: base64::engine::general_purpose::STANDARD.encode([2u8; 32]),
                hosts: vec![crate::config::WireguardHost {
                    name: "*.private.example".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let prepared = prepare(&gateway);
        assert!(prepared.configs.is_err());
        assert_eq!(prepared.protection.hosts, ["*.private.example"]);
        assert_eq!(prepared.protection.networks, ["10.7.0.0/24"]);
        assert!(!host_matches(
            &prepared.protection.hosts[0],
            "tenant.public.example"
        ));
    }

    #[tokio::test]
    async fn invalid_candidate_cannot_poison_later_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let mut gateway = manual(dir.path());
        let fabric = fabric().await;
        fabric.reconcile(&gateway, prepare(&gateway)).unwrap();
        fabric.settled().await.unwrap();
        let original = fabric.policy.lock().unwrap().retained.clone();
        let original_status = fabric.view(&gateway.id).0;
        gateway.wireguard_hosts[0].name = "127.0.0.1".into();
        assert!(prepare(&gateway).validate().is_err());
        assert!(fabric.reconcile(&gateway, prepare(&gateway)).is_err());
        assert_eq!(fabric.policy.lock().unwrap().retained, original);
        assert_eq!(fabric.view(&gateway.id).0, original_status);
        fabric.deny(&gateway.id).unwrap();
        fabric.settled().await.unwrap();
        assert!(fabric.view(&gateway.id).0.is_none());
        assert!(host_matches("*.PRIVATE.Example", "tenant.private.example"));
    }

    #[tokio::test]
    async fn a_parked_gateway_does_not_block_a_healthy_cached_connection() {
        let dir = tempfile::tempdir().unwrap();
        let first = manual(dir.path());
        let mut second = first.clone();
        second.id = "gw-87654321".into();
        second.wireguard_hosts[0].name = "*.second.example".into();
        let fabric = fabric().await;
        fabric.reconcile(&first, prepare(&first)).unwrap();
        fabric.reconcile(&second, prepare(&second)).unwrap();
        fabric.settled().await.unwrap();
        fabric.suspend();
        let ticket = fabric.resume_ticket();
        let pending = CancellationToken::new();
        fabric
            .policy
            .lock()
            .unwrap()
            .retiring
            .push((first.id.clone(), pending.clone()));
        fabric.settled_gateway(&second.id).await.unwrap();
        assert!(fabric.resume(ticket));
        fabric.reconcile(&second, prepare(&second)).unwrap();
        fabric.settled_gateway(&second.id).await.unwrap();
        assert!(fabric
            .require_destination(&second.id, "https://tenant.second.example")
            .is_ok());
        assert!(fabric
            .require_destination(&first.id, "https://tenant.private.example")
            .is_err());
        pending.cancel();
    }

    #[tokio::test]
    async fn discovery_add_remove_and_peer_rotation_preserve_protection_and_healthy_ingress() {
        let dir = tempfile::tempdir().unwrap();
        let mut gateway = gateway();
        let generated = crate::wireguard_keys::generate(dir.path(), &gateway.id).unwrap();
        gateway.wireguard_public_key = Some(generated.public_key.clone());
        gateway.wireguard_enrolled_key = Some(generated.public_key);
        gateway.wireguard_key_file = Some(generated.path.clone());
        let ingress = |id: &str, key: u8, port: u16| crate::config::WireguardIngress {
            id: id.into(),
            endpoint: format!("127.0.0.1:{port}"),
            public_key: base64::engine::general_purpose::STANDARD.encode([key; 32]),
            hosts: vec![crate::config::WireguardHost {
                name: format!("*.{id}.example"),
                addresses: vec!["10.7.0.1".parse().unwrap()],
            }],
        };
        gateway.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: generated.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.0/24".into()],
            persistent_keepalive: None,
            ingresses: vec![ingress("first", 2, 9)],
        });
        let fabric = fabric().await;
        let prepared = prepare(&gateway);
        gateway.wireguard_protection = prepared.protection.clone();
        fabric.reconcile(&gateway, prepared).unwrap();
        fabric.settled().await.unwrap();
        let first_fingerprint =
            fabric.policy.lock().unwrap().rows[&gateway.id].routes[0].fingerprint;
        let mut discovery = crate::devserver::GatewayDiscovery {
            kind: "chan-gateway".into(),
            api_version: 1,
            identity_origin: gateway.url.clone(),
            mobile_authorize_url: format!("{}/mobile/authorize", gateway.url),
            mobile_entry_url: format!("{}/mobile/entry", gateway.url),
            mobile_roster_url: format!("{}/mobile/roster", gateway.url),
            devserver_proxy_origin: "https://proxy.example".into(),
            devserver_proxy_host_depth: 2,
            wireguard: Some(crate::devserver::WireguardDiscovery {
                mobile_enrollment: false,
                endpoint: "127.0.0.1:9".into(),
                public_key: ingress("first", 2, 9).public_key,
                allowed_ips: Some(vec!["10.7.0.0/24".into()]),
                persistent_keepalive: None,
                ingresses: Some(vec![ingress("first", 2, 9), ingress("second", 3, 10)]),
            }),
        };
        assert!(reconcile_discovery(&mut gateway, &discovery).unwrap());
        let prepared = prepare(&gateway);
        prepared.validate().unwrap();
        gateway.wireguard_protection = prepared.protection.clone();
        fabric.reconcile(&gateway, prepared).unwrap();
        fabric.settled().await.unwrap();
        let before = fabric.policy.lock().unwrap().rows[&gateway.id]
            .routes
            .iter()
            .map(|route| (route.id.clone(), route.fingerprint))
            .collect::<Vec<_>>();
        assert_eq!(before[0].1, first_fingerprint);
        assert_eq!(before.len(), 2);
        assert!(gateway
            .wireguard_protection
            .hosts
            .contains(&"*.second.example".into()));
        let entry = discovery.wireguard.as_mut().unwrap();
        let next = ingress("second", 4, 11);
        entry.endpoint = next.endpoint.clone();
        entry.public_key = next.public_key.clone();
        entry.ingresses = Some(vec![next]);
        assert!(reconcile_discovery(&mut gateway, &discovery).unwrap());
        let prepared = prepare(&gateway);
        gateway.wireguard_protection = prepared.protection.clone();
        fabric.reconcile(&gateway, prepared).unwrap();
        fabric.settled().await.unwrap();
        let policy = fabric.policy.lock().unwrap();
        assert_eq!(policy.rows[&gateway.id].routes.len(), 1);
        assert_ne!(policy.rows[&gateway.id].routes[0].fingerprint, before[1].1);
        assert!(policy.retained.hosts.contains(&"*.first.example".into()));
        drop(policy);
        assert!(fabric
            .require_destination(&gateway.id, "https://tenant.first.example")
            .is_err());
        assert!(fabric
            .require_destination(&gateway.id, "https://tenant.second.example")
            .is_ok());
        let mut manual = manual(dir.path());
        assert!(!reconcile_discovery(&mut manual, &discovery).unwrap());
    }

    #[tokio::test]
    async fn protected_literal_ipv6_and_mapped_aliases_refuse_without_webview_capability() {
        for (network, target) in [
            ("fd77::/64", "https://[fd77::1]"),
            ("10.7.0.0/24", "https://[::ffff:10.7.0.1]"),
            ("::ffff:10.7.0.0/120", "https://10.7.0.1"),
        ] {
            let mut gateway = gateway();
            gateway.wireguard = Some("/missing/client.conf".into());
            gateway.wireguard_protection.networks = vec![network.into()];
            let fabric = Fabric::bind().await.unwrap();
            fabric.set_capability(Err("WireGuard requires iOS 17".into()));
            fabric.reconcile(&gateway, prepare(&gateway)).unwrap();
            fabric.settled().await.unwrap();
            assert!(fabric
                .require_destination(&gateway.id, target)
                .unwrap_err()
                .contains("iOS 17"));
        }
        let networks = crate::wireguard_keys::cidrs(&["::/0".into()]).unwrap();
        assert!(!protected_address(
            &networks[0],
            "127.0.0.1".parse().unwrap()
        ));
    }

    fn generate_secret() -> (chan_wireguard::x25519::StaticSecret, String) {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).unwrap();
        let secret = chan_wireguard::x25519::StaticSecret::from(bytes);
        let public = base64::engine::general_purpose::STANDARD
            .encode(chan_wireguard::x25519::PublicKey::from(&secret).as_bytes());
        (secret, public)
    }

    struct LoopbackPeer {
        _tunnel: Tunnel,
        endpoint: String,
        public_key: String,
        http_port: u16,
        hits: Arc<std::sync::atomic::AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for LoopbackPeer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn start_loopback_peer(client_public_key: &str, body: &'static str) -> LoopbackPeer {
        let (peer_secret, peer_public) = generate_secret();
        let client_pub = parse_public_key(client_public_key).unwrap();
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_addr = udp.local_addr().unwrap();
        let placeholder: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let config = chan_wireguard::config::Config {
            private_key: peer_secret,
            addresses: vec![chan_wireguard::config::Cidr {
                addr: "10.7.0.1".parse().unwrap(),
                prefix: 32,
            }],
            mtu: None,
            peer: chan_wireguard::config::Peer {
                public_key: client_pub,
                preshared_key: None,
                endpoint: chan_wireguard::config::Endpoint::parse("127.0.0.1:9").unwrap(),
                allowed_ips: vec![chan_wireguard::config::Cidr {
                    addr: "10.7.0.2".parse().unwrap(),
                    prefix: 32,
                }],
                persistent_keepalive: None,
            },
        };
        let tunnel = Tunnel::start_on(config, udp, placeholder).unwrap();
        let mut listener = tunnel.listen(0).unwrap();
        let http_port = listener.port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let task_hits = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            loop {
                let Ok(mut stream) = listener.accept().await else {
                    break;
                };
                let conn_hits = Arc::clone(&task_hits);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    if stream.read(&mut buf).await.unwrap_or(0) == 0 {
                        return;
                    }
                    conn_hits.fetch_add(1, Ordering::Relaxed);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        LoopbackPeer {
            _tunnel: tunnel,
            endpoint: udp_addr.to_string(),
            public_key: peer_public,
            http_port,
            hits,
            task,
        }
    }

    fn proxy_client(fabric: &Fabric) -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .proxy(reqwest::Proxy::all(format!("http://{}", fabric.address())).unwrap())
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap()
    }

    fn enrolled_gateway_with_peers(
        id: &str,
        key: &crate::wireguard_keys::GeneratedKey,
        peers: &[(&str, &LoopbackPeer)],
    ) -> Gateway {
        let mut gw = gateway();
        gw.id = id.into();
        gw.wireguard_public_key = Some(key.public_key.clone());
        gw.wireguard_enrolled_key = Some(key.public_key.clone());
        gw.wireguard_key_file = Some(key.path.clone());
        let ingresses = peers
            .iter()
            .map(|(ingress_id, peer)| crate::config::WireguardIngress {
                id: (*ingress_id).into(),
                endpoint: peer.endpoint.clone(),
                public_key: peer.public_key.clone(),
                hosts: vec![crate::config::WireguardHost {
                    name: format!("*.{ingress_id}.example.test"),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            })
            .collect();
        gw.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: key.path.clone(),
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses,
        });
        let prepared = prepare(&gw);
        gw.wireguard_protection = prepared.protection;
        gw
    }

    #[tokio::test]
    async fn reconcile_replaces_a_tunnel_whose_driver_stopped() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (client_secret, client_public) = generate_secret();
        let peer = start_loopback_peer(&client_public, "ok").await;

        let conf = dir.path().join("client.conf");
        std::fs::write(
            &conf,
            format!(
                "[Interface]\nPrivateKey = {}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {}\nEndpoint = {}\nAllowedIPs = 10.7.0.1/32\n",
                base64::engine::general_purpose::STANDARD.encode(client_secret.to_bytes()),
                peer.public_key,
                peer.endpoint
            ),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();

        let mut gw = gateway();
        gw.wireguard = Some(conf);
        gw.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.private.example.test".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        let fabric = fabric().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();

        let client = proxy_client(&fabric);
        let url = format!(
            "http://tenant.private.example.test:{}/probe",
            peer.http_port
        );
        assert_eq!(
            client.get(&url).send().await.unwrap().text().await.unwrap(),
            "ok"
        );
        assert_eq!(fabric.view(&gw.id).0.as_deref(), Some("connected"));
        let before = fabric.ingress_instances(&gw.id);

        fabric.mark_closed_for_test(&gw.id, &gw.id);
        let (status, ingresses, _) = fabric.view(&gw.id);
        assert_eq!(status.as_deref(), Some(STOPPED));
        assert_eq!(ingresses[0].status, STOPPED);
        assert!(fabric.changes_routes(&gw.id, &prepare(&gw), true));
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.private.example.test")
            .unwrap_err()
            .contains(STOPPED));

        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        assert_ne!(fabric.ingress_instances(&gw.id), before);
        assert!(!fabric.changes_routes(&gw.id, &prepare(&gw), true));
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.private.example.test")
            .is_ok());
        assert_eq!(
            client.get(&url).send().await.unwrap().text().await.unwrap(),
            "ok"
        );
        assert_eq!(fabric.view(&gw.id).0.as_deref(), Some("connected"));
    }

    /// A gateway whose one ingress is the silent peer at 127.0.0.1:9.
    async fn silent_gateway(fabric: &Fabric, dir: &std::path::Path) -> Gateway {
        let gw = manual(dir);
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        gw
    }

    /// Hold the stand-in refresh until the returned gate closes.
    fn hold_refreshes(fabric: &Fabric) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *fabric.refresh_gate.lock().unwrap() = Arc::clone(&gate);
        gate
    }

    async fn wait_until(what: &str, done: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    const LONG_WAIT: Duration = Duration::from_secs(10);

    fn spawn_refresh(
        fabric: &Arc<Fabric>,
        id: &str,
    ) -> tokio::task::JoinHandle<Result<(), RefreshError>> {
        let fabric = Arc::clone(fabric);
        let id = id.to_string();
        tokio::spawn(async move { fabric.refresh_gateway(&id, LONG_WAIT).await })
    }

    fn calls(fabric: &Fabric) -> u64 {
        fabric.refresh_calls.load(Ordering::Acquire)
    }

    #[tokio::test]
    async fn concurrent_refreshes_of_a_gateway_share_one_tunnel_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let fabric = fabric().await;
        let gw = silent_gateway(&fabric, dir.path()).await;
        let gate = hold_refreshes(&fabric);
        let first = spawn_refresh(&fabric, &gw.id);
        let second = spawn_refresh(&fabric, &gw.id);
        wait_until("both refreshes joined", || {
            fabric.refresh_attempts.load(Ordering::Acquire) == 2
        })
        .await;
        assert_eq!(calls(&fabric), 1);
        gate.close();
        assert_eq!(first.await.unwrap(), Ok(()));
        assert_eq!(second.await.unwrap(), Ok(()));
        assert_eq!(calls(&fabric), 1);
    }

    #[tokio::test]
    async fn a_refresh_outlives_a_waiter_that_gives_up() {
        let dir = tempfile::tempdir().unwrap();
        let fabric = fabric().await;
        let gw = silent_gateway(&fabric, dir.path()).await;
        let gate = hold_refreshes(&fabric);
        assert_eq!(
            fabric
                .refresh_gateway(&gw.id, Duration::from_millis(50))
                .await,
            Err(RefreshError::TimedOut)
        );
        assert_eq!(calls(&fabric), 1);

        // Every retry reconciles first; the kept ingress keeps its refresh.
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        let retry = spawn_refresh(&fabric, &gw.id);
        wait_until("the retry joined", || {
            fabric.refresh_attempts.load(Ordering::Acquire) == 2
        })
        .await;
        assert_eq!(calls(&fabric), 1);
        gate.close();
        assert_eq!(retry.await.unwrap(), Ok(()));
        assert_eq!(calls(&fabric), 1);

        // The gateway's refresh succeeded: the next recovery refreshes again.
        assert_eq!(fabric.refresh_gateway(&gw.id, LONG_WAIT).await, Ok(()));
        assert_eq!(calls(&fabric), 2);
    }

    #[tokio::test]
    async fn an_answer_no_one_waited_for_is_kept_for_the_next_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let fabric = fabric().await;
        let gw = silent_gateway(&fabric, dir.path()).await;
        let gate = hold_refreshes(&fabric);
        assert!(fabric
            .refresh_gateway(&gw.id, Duration::from_millis(50))
            .await
            .is_err());
        let answered = fabric.refresh_answered(&gw.id);
        gate.close();
        tokio::time::timeout(Duration::from_secs(5), answered)
            .await
            .expect("the refresh in flight reports its end");

        assert_eq!(
            fabric
                .refresh_gateway(&gw.id, Duration::from_millis(50))
                .await,
            Ok(())
        );
        assert_eq!(calls(&fabric), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), fabric.refresh_answered(&gw.id))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_background_drops_the_refresh_in_flight_and_refuses_another() {
        let dir = tempfile::tempdir().unwrap();
        let fabric = fabric().await;
        let gw = silent_gateway(&fabric, dir.path()).await;
        let gate = hold_refreshes(&fabric);
        let waiting = spawn_refresh(&fabric, &gw.id);
        wait_until("the refresh started", || calls(&fabric) == 1).await;
        fabric.suspend();
        let stopped = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("a background stops the refresh's waiter")
            .unwrap()
            .unwrap_err()
            .to_string();
        assert!(stopped.contains("tunnel refresh stopped"), "{stopped}");

        let refused = fabric
            .refresh_gateway(&gw.id, LONG_WAIT)
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("background"), "{refused}");
        assert_eq!(calls(&fabric), 1);

        assert!(fabric.resume(fabric.resume_ticket()));
        let next = spawn_refresh(&fabric, &gw.id);
        wait_until("the next foreground refreshes again", || {
            calls(&fabric) == 2
        })
        .await;
        gate.close();
        assert_eq!(next.await.unwrap(), Ok(()));
    }

    /// The phone's refresh is the tunnel's own: it answers once the peer
    /// does, and keeps waiting while the peer is silent.
    #[tokio::test]
    async fn the_gateway_refresh_waits_for_the_peer_to_answer() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (client_secret, client_public) = generate_secret();
        let peer = start_loopback_peer(&client_public, "ok").await;
        let conf = dir.path().join("live.conf");
        std::fs::write(
            &conf,
            format!(
                "[Interface]\nPrivateKey = {}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {}\nEndpoint = {}\nAllowedIPs = 10.7.0.1/32\n",
                base64::engine::general_purpose::STANDARD.encode(client_secret.to_bytes()),
                peer.public_key,
                peer.endpoint
            ),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut live = gateway();
        live.wireguard = Some(conf);
        live.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.private.example.test".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        let answered = fabric().await;
        answered.real_refresh.store(true, Ordering::Release);
        answered.reconcile(&live, prepare(&live)).unwrap();
        answered.settled().await.unwrap();
        assert_eq!(answered.refresh_gateway(&live.id, LONG_WAIT).await, Ok(()));

        let silent = fabric().await;
        silent.real_refresh.store(true, Ordering::Release);
        let gw = silent_gateway(&silent, dir.path()).await;
        assert_eq!(
            silent.refresh_gateway(&gw.id, Duration::from_secs(1)).await,
            Err(RefreshError::TimedOut)
        );
        assert_eq!(calls(&answered), 1);
        assert_eq!(calls(&silent), 1);
    }

    /// With several ingresses, the gateway's refresh succeeds once its wait
    /// ends with one answered and none failed. The silent ingress keeps its
    /// refresh for the next call to join; the answered one refreshes again.
    #[tokio::test]
    async fn a_silent_ingress_does_not_hold_back_its_answered_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::wireguard_keys::generate(dir.path(), "gw-two").unwrap();
        let p1 = start_loopback_peer(&key.public_key, "p1").await;
        let p2 = start_loopback_peer(&key.public_key, "p2").await;
        let gw = enrolled_gateway_with_peers("gw-two", &key, &[("p1", &p1), ("p2", &p2)]);
        drop(p2);
        let fabric = fabric().await;
        fabric.real_refresh.store(true, Ordering::Release);
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        let short = Duration::from_millis(50);

        // The live ingress answers within the handshake floor; each short
        // wait until then joins the same two refreshes.
        tokio::time::timeout(LONG_WAIT, async {
            while let Err(error) = fabric.refresh_gateway(&gw.id, short).await {
                assert_eq!(error, RefreshError::TimedOut);
            }
        })
        .await
        .expect("the gateway is ready once its live ingress answers");
        assert_eq!(calls(&fabric), 2);

        // The answer was used: the live ingress refreshes again, the silent
        // one is still on its first refresh.
        let _ = fabric.refresh_gateway(&gw.id, short).await;
        assert_eq!(calls(&fabric), 3);
    }

    /// A failed refresh is no answer: a retry keeps its backoff, and the
    /// next attempt starts that refresh again.
    #[tokio::test]
    async fn a_failed_refresh_is_not_an_answer() {
        let dir = tempfile::tempdir().unwrap();
        let fabric = fabric().await;
        let gw = silent_gateway(&fabric, dir.path()).await;
        fabric.refresh_fails.store(true, Ordering::Release);
        let failed = fabric
            .refresh_gateway(&gw.id, LONG_WAIT)
            .await
            .unwrap_err()
            .to_string();
        assert!(failed.contains("test tunnel refresh failed"), "{failed}");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), fabric.refresh_answered(&gw.id))
                .await
                .is_err()
        );
        assert_eq!(calls(&fabric), 1);
        fabric.refresh_fails.store(false, Ordering::Release);
        assert_eq!(fabric.refresh_gateway(&gw.id, LONG_WAIT).await, Ok(()));
        assert_eq!(calls(&fabric), 2);
    }

    /// Answer the ingress's refresh at once, as its peer would.
    fn answer_now(fabric: &Fabric, gateway: &str, ingress: &str) {
        let result = futures::future::ready(Ok(())).boxed().shared();
        let mut policy = fabric.policy.lock().unwrap();
        let route = policy
            .rows
            .get_mut(gateway)
            .unwrap()
            .routes
            .iter_mut()
            .find(|route| route.id == ingress)
            .unwrap();
        if let Some(old) = route.refresh.take() {
            old.task.abort();
        }
        route.refresh = Some(InflightRefresh {
            result,
            task: tokio::spawn(async {}).abort_handle(),
            superseded: false,
        });
    }

    /// A gateway of two ingresses whose refresh just succeeded with p1
    /// answered and p2's refresh still held.
    async fn partly_ready(
        id: &'static str,
        dir: &std::path::Path,
    ) -> (
        Arc<Fabric>,
        Gateway,
        Arc<tokio::sync::Semaphore>,
        [LoopbackPeer; 2],
    ) {
        let key = crate::wireguard_keys::generate(dir, id).unwrap();
        let p1 = start_loopback_peer(&key.public_key, "p1").await;
        let p2 = start_loopback_peer(&key.public_key, "p2").await;
        let gw = enrolled_gateway_with_peers(id, &key, &[("p1", &p1), ("p2", &p2)]);
        let fabric = fabric().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        let gate = hold_refreshes(&fabric);
        let short = Duration::from_millis(50);
        assert_eq!(
            fabric.refresh_gateway(&gw.id, short).await,
            Err(RefreshError::TimedOut)
        );
        answer_now(&fabric, &gw.id, &format!("{id}/p1"));
        assert_eq!(fabric.refresh_gateway(&gw.id, short).await, Ok(()));
        assert_eq!(calls(&fabric), 2);
        (fabric, gw, gate, [p1, p2])
    }

    /// After a ready with one ingress silent, that ingress's later answer
    /// belongs to no recovery: the next one refreshes both ingresses.
    #[tokio::test]
    async fn an_answer_after_a_partial_ready_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (fabric, gw, gate, _peers) = partly_ready("gw-late", dir.path()).await;
        let answered =
            || tokio::time::timeout(Duration::from_millis(50), fabric.refresh_answered(&gw.id));
        assert!(answered().await.is_err());
        gate.close();
        wait_until("the superseded refresh ends", || {
            fabric.policy.lock().unwrap().rows[&gw.id].routes[1]
                .refresh
                .as_ref()
                .is_some_and(|refresh| refresh.answer().is_some())
        })
        .await;
        assert!(answered().await.is_err());
        assert_eq!(fabric.refresh_gateway(&gw.id, LONG_WAIT).await, Ok(()));
        assert_eq!(calls(&fabric), 4);
    }

    /// A recovery that joins a superseded refresh while it runs claims it:
    /// its answer then serves the recovery's next attempt.
    #[tokio::test]
    async fn a_recovery_that_joins_a_superseded_refresh_keeps_its_answer() {
        let dir = tempfile::tempdir().unwrap();
        let (fabric, gw, gate, _peers) = partly_ready("gw-claim", dir.path()).await;
        let short = Duration::from_millis(50);
        assert_eq!(
            fabric.refresh_gateway(&gw.id, short).await,
            Err(RefreshError::TimedOut)
        );
        assert_eq!(calls(&fabric), 3);
        gate.close();
        tokio::time::timeout(Duration::from_secs(5), fabric.refresh_answered(&gw.id))
            .await
            .expect("both refreshes answer");
        assert_eq!(fabric.refresh_gateway(&gw.id, short).await, Ok(()));
        assert_eq!(calls(&fabric), 3);
    }

    #[tokio::test]
    async fn enrolled_reconcile_restarts_only_the_ingress_whose_driver_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::wireguard_keys::generate(dir.path(), "gw-multi").unwrap();
        let p1 = start_loopback_peer(&key.public_key, "p1").await;
        let p2 = start_loopback_peer(&key.public_key, "p2").await;
        let gw = enrolled_gateway_with_peers("gw-multi", &key, &[("p1", &p1), ("p2", &p2)]);

        let fabric = fabric().await;
        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        let instances =
            || -> BTreeMap<String, u64> { fabric.ingress_instances(&gw.id).into_iter().collect() };
        let initial = instances();

        // While p1 is still "connecting", marking p2 closed must give STOPPED precedence.
        fabric.mark_closed_for_test(&gw.id, "gw-multi/p2");
        let (summary, ingresses, _) = fabric.view(&gw.id);
        assert_eq!(ingresses[0].status, "connecting");
        assert_eq!(ingresses[1].status, STOPPED);
        assert_eq!(summary.as_deref(), Some(STOPPED));
        assert!(fabric.changes_routes(&gw.id, &prepare(&gw), true));

        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        let after_p2 = instances();
        assert_eq!(after_p2["gw-multi/p1"], initial["gw-multi/p1"]);
        assert_ne!(after_p2["gw-multi/p2"], initial["gw-multi/p2"]);

        let client = proxy_client(&fabric);
        let u1 = format!("http://tenant.p1.example.test:{}/probe", p1.http_port);
        let u2 = format!("http://tenant.p2.example.test:{}/probe", p2.http_port);
        assert_eq!(
            client.get(&u1).send().await.unwrap().text().await.unwrap(),
            "p1"
        );
        assert_eq!(
            client.get(&u2).send().await.unwrap().text().await.unwrap(),
            "p2"
        );

        // Now mark p1 closed while p2 stays live and connected.
        fabric.mark_closed_for_test(&gw.id, "gw-multi/p1");
        let (summary, ingresses, _) = fabric.view(&gw.id);
        assert_eq!(ingresses[0].status, STOPPED);
        assert_eq!(ingresses[1].status, "connected");
        assert_eq!(summary.as_deref(), Some(STOPPED));
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.p1.example.test")
            .unwrap_err()
            .contains(STOPPED));
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.p2.example.test")
            .is_ok());

        fabric.reconcile(&gw, prepare(&gw)).unwrap();
        fabric.settled().await.unwrap();
        let after_p1 = instances();
        assert_ne!(after_p1["gw-multi/p1"], after_p2["gw-multi/p1"]);
        assert_eq!(after_p1["gw-multi/p2"], after_p2["gw-multi/p2"]);
        assert_eq!(
            client.get(&u1).send().await.unwrap().text().await.unwrap(),
            "p1"
        );
        assert_eq!(
            client.get(&u2).send().await.unwrap().text().await.unwrap(),
            "p2"
        );
    }

    #[tokio::test]
    async fn real_tunnel_shutdown_and_reconcile_saved_resume_recovery() {
        use tauri::{Listener, Manager};
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let wg_dir = store.lock().unwrap().wireguard_dir();
        let key = crate::wireguard_keys::generate(&wg_dir, "gw-resume").unwrap();
        let p1 = start_loopback_peer(&key.public_key, "p1").await;
        let p2 = start_loopback_peer(&key.public_key, "p2").await;
        let gw = enrolled_gateway_with_peers("gw-resume", &key, &[("p1", &p1), ("p2", &p2)]);
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw.clone());
            guard.save(&cfg).unwrap();
        }

        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let app = tauri::test::mock_app();
        app.manage(Arc::clone(&state));
        let (signal_tx, mut signal_rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(crate::serve::SERVES_CHANGED, move |_| {
            let _ = signal_tx.send(());
        });
        let app_for_invalidate = app.handle().clone();
        let _ = state
            .gateway_manager
            .transport_invalidate
            .set(Arc::new(move |id| {
                let state = app_for_invalidate.state::<Arc<crate::AppState>>();
                invalidate_native(&app_for_invalidate, &state, id);
            }));

        reconcile_saved(&state, &gw.id).unwrap();
        fabric.settled_gateway(&gw.id).await.unwrap();

        let client = proxy_client(&fabric);
        let u1 = format!("http://tenant.p1.example.test:{}/probe", p1.http_port);
        let u2 = format!("http://tenant.p2.example.test:{}/probe", p2.http_port);
        assert_eq!(
            client.get(&u1).send().await.unwrap().text().await.unwrap(),
            "p1"
        );
        assert_eq!(
            client.get(&u2).send().await.unwrap().text().await.unwrap(),
            "p2"
        );

        let synth_id = crate::gateway::synthesized_row_id(&gw.id, "alice", &"d".repeat(64));
        let gen_before = state.native_policy_generation(&synth_id);
        state.devservers.set(
            synth_id.clone(),
            crate::devserver::DevserverConn {
                https: false,
                host: "tenant.p1.example.test".into(),
                port: 443,
                token: String::new(),
                name: "alice".into(),
                gateway: None,
            },
        );
        assert!(state.devservers.is_connected(&synth_id));
        let before: BTreeMap<String, u64> = fabric.ingress_instances(&gw.id).into_iter().collect();

        // Trigger a real Tunnel::shut_down() on p1 via scratch ConnectProxy retirement.
        fabric
            .shut_down_ingress_for_test(&gw.id, "gw-resume/p1")
            .await;
        let (summary, ingresses, _) = fabric.view(&gw.id);
        assert_eq!(ingresses[0].status, STOPPED);
        assert_eq!(summary.as_deref(), Some(STOPPED));
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.p1.example.test")
            .unwrap_err()
            .contains(STOPPED));
        assert!(fabric.changes_routes(&gw.id, &prepare(&gw), true));

        // Execute the exact mobile_auth::resume_wireguard foreground call sequence.
        fabric.suspend();
        let ticket = fabric.resume_ticket();
        fabric.settled_gateway(&gw.id).await.unwrap();
        while signal_rx.try_recv().is_ok() {}
        assert!(fabric.resume(ticket));
        reconcile_saved(&state, &gw.id).unwrap();
        fabric.settled_gateway(&gw.id).await.unwrap();

        assert!(!state.devservers.is_connected(&synth_id));
        assert!(state.native_policy_generation(&synth_id) > gen_before);
        assert!(signal_rx.try_recv().is_ok());

        let after: BTreeMap<String, u64> = fabric.ingress_instances(&gw.id).into_iter().collect();
        assert_ne!(after["gw-resume/p1"], before["gw-resume/p1"]);
        assert_eq!(after["gw-resume/p2"], before["gw-resume/p2"]);
        assert_ne!(fabric.view(&gw.id).0.as_deref(), Some(STOPPED));
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.p1.example.test")
            .is_ok());
        assert_eq!(
            client.get(&u1).send().await.unwrap().text().await.unwrap(),
            "p1"
        );
        assert_eq!(
            client.get(&u2).send().await.unwrap().text().await.unwrap(),
            "p2"
        );
    }

    #[tokio::test]
    async fn reconcile_saved_recovery_with_no_connected_devservers_refreshes_launcher() {
        use tauri::{Listener, Manager};

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let wg_dir = store.lock().unwrap().wireguard_dir();
        let key = crate::wireguard_keys::generate(&wg_dir, "gw-no-ds").unwrap();
        let p1 = start_loopback_peer(&key.public_key, "p1").await;
        let gw = enrolled_gateway_with_peers("gw-no-ds", &key, &[("p1", &p1)]);
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw.clone());
            guard.save(&cfg).unwrap();
        }

        let state = Arc::new(crate::AppState::with_store(store));
        let lib_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(lib_home.path().join("library.toml"))
            .expect("open library");
        let embedded = crate::embedded::EmbeddedServer::for_tests(library).await;
        let notify = embedded.library_change_notify();
        assert!(state.embedded.set(embedded).is_ok());

        let fabric = fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let app = tauri::test::mock_app();
        app.manage(Arc::clone(&state));
        let (signal_tx, mut signal_rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(crate::serve::SERVES_CHANGED, move |_| {
            let _ = signal_tx.send(());
        });
        let app_for_invalidate = app.handle().clone();
        let _ = state
            .gateway_manager
            .transport_invalidate
            .set(Arc::new(move |id| {
                let state = app_for_invalidate.state::<Arc<crate::AppState>>();
                invalidate_native(&app_for_invalidate, &state, id);
            }));

        reconcile_saved(&state, &gw.id).unwrap();
        fabric.settled_gateway(&gw.id).await.unwrap();
        assert!(state.invalidate_gateway_native(&gw.id).is_empty());

        fabric
            .shut_down_ingress_for_test(&gw.id, "gw-no-ds/p1")
            .await;
        assert_eq!(fabric.view(&gw.id).0.as_deref(), Some(STOPPED));
        assert!(fabric.changes_routes(&gw.id, &prepare(&gw), true));

        while signal_rx.try_recv().is_ok() {}
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        reconcile_saved(&state, &gw.id).unwrap();
        fabric.settled_gateway(&gw.id).await.unwrap();

        assert!(signal_rx.try_recv().is_ok());
        tokio::time::timeout(Duration::from_secs(2), notified)
            .await
            .expect("recovery with zero connected devservers fires library_change_notify");
        assert_ne!(fabric.view(&gw.id).0.as_deref(), Some(STOPPED));
        assert!(fabric
            .require_destination(&gw.id, "https://tenant.p1.example.test")
            .is_ok());
    }

    #[tokio::test]
    async fn local_enrollment_routing_and_stopped_recovery_e2e() {
        use std::sync::atomic::AtomicUsize;
        use tauri::Manager;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let app = tauri::test::mock_app();
        app.manage(Arc::clone(&state));
        let app_for_invalidate = app.handle().clone();
        let _ = state
            .gateway_manager
            .transport_invalidate
            .set(Arc::new(move |id| {
                let state = app_for_invalidate.state::<Arc<crate::AppState>>();
                invalidate_native(&app_for_invalidate, &state, id);
            }));

        // Bind UDP sockets for p1 and p2 ahead of discovery so discovery advertises real endpoints.
        let p1_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let p2_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let p1_udp_addr = p1_udp.local_addr().unwrap();
        let p2_udp_addr = p2_udp.local_addr().unwrap();
        let (p1_secret, p1_pub) = generate_secret();
        let (p2_secret, p2_pub) = generate_secret();

        #[derive(Clone)]
        struct AuthCodeRecord {
            challenge: String,
            wireguard_public_key: String,
        }

        struct MockGateway {
            origin: String,
            p1_pub: String,
            p1_endpoint: String,
            p2_pub: String,
            p2_endpoint: String,
            expected_client_key: Mutex<Option<String>>,
            codes: Mutex<std::collections::HashMap<String, AuthCodeRecord>>,
            pat_secret: String,
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = listener.local_addr().unwrap();
        let mock_origin = format!("http://{mock_addr}");
        let pat_secret = "pat-e2e-secret".to_string();
        let mock = Arc::new(MockGateway {
            origin: mock_origin.clone(),
            p1_pub: p1_pub.clone(),
            p1_endpoint: p1_udp_addr.to_string(),
            p2_pub: p2_pub.clone(),
            p2_endpoint: p2_udp_addr.to_string(),
            expected_client_key: Mutex::new(None),
            codes: Mutex::new(std::collections::HashMap::new()),
            pat_secret: pat_secret.clone(),
        });

        let router = axum::Router::new()
            .route(
                "/.well-known/chan-gateway",
                axum::routing::get({
                    let mock = Arc::clone(&mock);
                    move || {
                        let mock = Arc::clone(&mock);
                        async move {
                            axum::Json(serde_json::json!({
                                "kind": "chan-gateway",
                                "api_version": 1,
                                "identity_origin": mock.origin,
                                "mobile_authorize_url": format!("{}/mobile/authorize", mock.origin),
                                "mobile_entry_url": format!("{}/mobile/v1/devserver/entry", mock.origin),
                                "mobile_roster_url": format!("{}/mobile/v1/devservers", mock.origin),
                                "devserver_proxy_origin": "https://proxy.e2e.invalid",
                                "devserver_proxy_host_depth": 2,
                                "wireguard": {
                                    "mobile_enrollment": true,
                                    "endpoint": mock.p1_endpoint,
                                    "public_key": mock.p1_pub,
                                    "allowed_ips": ["10.7.0.1/32"],
                                    "persistent_keepalive": 5,
                                    "ingresses": [
                                        {
                                            "id": "p1",
                                            "endpoint": mock.p1_endpoint,
                                            "public_key": mock.p1_pub,
                                            "hosts": [{
                                                "name": "*.p1.proxy.e2e.invalid",
                                                "addresses": ["10.7.0.1"]
                                            }]
                                        },
                                        {
                                            "id": "p2",
                                            "endpoint": mock.p2_endpoint,
                                            "public_key": mock.p2_pub,
                                            "hosts": [{
                                                "name": "*.p2.proxy.e2e.invalid",
                                                "addresses": ["10.7.0.1"]
                                            }]
                                        }
                                    ]
                                }
                            }))
                        }
                    }
                }),
            )
            .route(
                "/mobile/authorize",
                axum::routing::get({
                    let mock = Arc::clone(&mock);
                    move |axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| {
                        let mock = Arc::clone(&mock);
                        async move {
                            assert_eq!(q.get("redirect_uri").map(String::as_str), Some("chan://auth/callback"));
                            assert_eq!(q.get("code_challenge_method").map(String::as_str), Some("S256"));
                            assert_eq!(q.get("scopes").map(String::as_str), Some("mobile.account"));
                            let wg_key = q.get("wireguard_public_key").cloned().unwrap();
                            assert_eq!(
                                Some(wg_key.as_str()),
                                mock.expected_client_key.lock().unwrap().as_deref()
                            );
                            let challenge = q.get("code_challenge").cloned().unwrap();
                            let state_param = q.get("state").cloned().unwrap();
                            let code = "code-once-1".to_string();
                            mock.codes.lock().unwrap().insert(
                                code.clone(),
                                AuthCodeRecord {
                                    challenge,
                                    wireguard_public_key: wg_key,
                                },
                            );
                            let location = format!("chan://auth/callback?code={code}&state={state_param}");
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::FOUND)
                                .header(axum::http::header::LOCATION, location)
                                .body(axum::body::Body::empty())
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/mobile/authorize/redeem",
                axum::routing::post({
                    let mock = Arc::clone(&mock);
                    move |axum::Json(body): axum::Json<serde_json::Value>| {
                        let mock = Arc::clone(&mock);
                        async move {
                            let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("");
                            let verifier = body.get("code_verifier").and_then(|v| v.as_str()).unwrap_or("");
                            let Some(rec) = mock.codes.lock().unwrap().remove(code) else {
                                return axum::response::Response::builder()
                                    .status(axum::http::StatusCode::GONE)
                                    .body(axum::body::Body::empty())
                                    .unwrap();
                            };
                            let digest = Sha256::digest(verifier.as_bytes());
                            let expected_challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
                            assert_eq!(expected_challenge, rec.challenge);
                            assert!(!rec.wireguard_public_key.is_empty());
                            let payload = serde_json::json!({
                                "id": "11111111-1111-1111-1111-111111111111",
                                "secret": mock.pat_secret,
                                "label": "ios-e2e",
                                "expires_at": null,
                                "wireguard": {
                                    "server_public_key": mock.p1_pub,
                                    "endpoint": mock.p1_endpoint,
                                    "addresses": ["10.7.0.2/32"],
                                    "allowed_ips": ["10.7.0.1/32"],
                                    "persistent_keepalive": 5,
                                    "hosts": [{
                                        "name": "*.p1.proxy.e2e.invalid",
                                        "addresses": ["10.7.0.1"]
                                    }],
                                    "ingresses": [
                                        {
                                            "id": "p1",
                                            "server_public_key": mock.p1_pub,
                                            "endpoint": mock.p1_endpoint,
                                            "hosts": [{
                                                "name": "*.p1.proxy.e2e.invalid",
                                                "addresses": ["10.7.0.1"]
                                            }]
                                        },
                                        {
                                            "id": "p2",
                                            "server_public_key": mock.p2_pub,
                                            "endpoint": mock.p2_endpoint,
                                            "hosts": [{
                                                "name": "*.p2.proxy.e2e.invalid",
                                                "addresses": ["10.7.0.1"]
                                            }]
                                        }
                                    ]
                                }
                            });
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::OK)
                                .header(axum::http::header::CONTENT_TYPE, "application/json")
                                .body(axum::body::Body::from(payload.to_string()))
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/mobile/v1/devservers",
                axum::routing::get({
                    let mock = Arc::clone(&mock);
                    move |headers: axum::http::HeaderMap| {
                        let mock = Arc::clone(&mock);
                        async move {
                            let expected = format!("Bearer {}", mock.pat_secret);
                            let auth = headers
                                .get(axum::http::header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok());
                            assert_eq!(auth, Some(expected.as_str()));
                            axum::Json(serde_json::json!([{
                                "owner_user_id": "22222222-2222-2222-2222-222222222222",
                                "owner": "alice",
                                "devserver_id": "d".repeat(64),
                                "label": "box",
                                "online": true,
                                "shared": false,
                                "proxy_origin": "https://alice--dddddddddddd.p1.proxy.e2e.invalid"
                            }]))
                        }
                    }
                }),
            );
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let registry = crate::config::GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&state.gateway_remove_hook),
            Arc::clone(&state.gateway_manager),
        );
        let added = registry
            .add(chan_server::GatewayInput {
                url: mock_origin.clone(),
                label: Some("e2e".into()),
                wireguard: None,
            })
            .unwrap();
        let gw_id = added.id;

        // Generate client key through config::generate_wireguard_key against mock discovery.
        let outcome = crate::config::generate_wireguard_key(&store, &state.gateway_manager, &gw_id)
            .await
            .unwrap();
        let chan_server::WireguardKeyOutcome::Generated(entry) = outcome else {
            panic!("expected generated WireGuard key");
        };
        let client_public = entry.wireguard_public_key.unwrap();
        *mock.expected_client_key.lock().unwrap() = Some(client_public.clone());

        let (key_file, raw_config_json) = {
            let guard = store.lock().unwrap();
            let cfg = guard.get().unwrap();
            let row = cfg.gateways.iter().find(|g| g.id == gw_id).unwrap();
            let path = crate::wireguard_keys::selected_path(&guard.wireguard_dir(), row).unwrap();
            let raw = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
            (path, raw)
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let secret_text = std::fs::read_to_string(&key_file).unwrap();
        assert!(!raw_config_json.contains(secret_text.trim()));

        // Start real loopback peer tunnels admitting the generated client public key.
        let spawn_peer = |secret: chan_wireguard::x25519::StaticSecret,
                          udp: tokio::net::UdpSocket,
                          body: &'static str| {
            let client_pub = parse_public_key(&client_public).unwrap();
            let placeholder: SocketAddr = "127.0.0.1:9".parse().unwrap();
            let cfg = chan_wireguard::config::Config {
                private_key: secret,
                addresses: vec![chan_wireguard::config::Cidr {
                    addr: "10.7.0.1".parse().unwrap(),
                    prefix: 32,
                }],
                mtu: None,
                peer: chan_wireguard::config::Peer {
                    public_key: client_pub,
                    preshared_key: None,
                    endpoint: chan_wireguard::config::Endpoint::parse("127.0.0.1:9").unwrap(),
                    allowed_ips: vec![chan_wireguard::config::Cidr {
                        addr: "10.7.0.2".parse().unwrap(),
                        prefix: 32,
                    }],
                    persistent_keepalive: None,
                },
            };
            let tunnel = Tunnel::start_on(cfg, udp, placeholder).unwrap();
            let mut listener = tunnel.listen(0).unwrap();
            let port = listener.port();
            let hits = Arc::new(AtomicUsize::new(0));
            let task_hits = Arc::clone(&hits);
            let task = tokio::spawn(async move {
                loop {
                    let Ok(mut stream) = listener.accept().await else {
                        break;
                    };
                    let conn_hits = Arc::clone(&task_hits);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        if stream.read(&mut buf).await.unwrap_or(0) == 0 {
                            return;
                        }
                        conn_hits.fetch_add(1, Ordering::Relaxed);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            (tunnel, port, hits, task)
        };
        let (_t1, p1_http_port, p1_hits, p1_task) = spawn_peer(p1_secret, p1_udp, "p1-ok");
        let (_t2, p2_http_port, p2_hits, p2_task) = spawn_peer(p2_secret, p2_udp, "p2-ok");

        // Exercise OAuth /mobile/authorize + PKCE S256 + /mobile/authorize/redeem + /mobile/v1/devservers.
        let direct = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let discovery = crate::devserver::discover_gateway(&mock_origin)
            .await
            .unwrap();
        let verifier = "e2e-pkce-verifier-0123456789abcdef0123456789";
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        let state_nonce = "state-e2e-1";
        let auth_url = url::Url::parse_with_params(
            &discovery.mobile_authorize_url,
            &[
                ("redirect_uri", "chan://auth/callback"),
                ("state", state_nonce),
                ("label", "ios-e2e"),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("scopes", "mobile.account"),
                ("expires_in", "3600"),
                ("wireguard_public_key", client_public.as_str()),
            ],
        )
        .unwrap();
        let auth_resp = direct.get(auth_url).send().await.unwrap();
        assert_eq!(auth_resp.status(), reqwest::StatusCode::FOUND);
        let location = auth_resp
            .headers()
            .get(reqwest::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        let callback_url = url::Url::parse(location).unwrap();
        assert_eq!(callback_url.scheme(), "chan");
        assert_eq!(callback_url.host_str(), Some("auth"));
        assert_eq!(callback_url.path(), "/callback");
        let callback_params: std::collections::HashMap<String, String> =
            callback_url.query_pairs().into_owned().collect();
        assert_eq!(
            callback_params.get("state").map(String::as_str),
            Some(state_nonce)
        );
        let code = callback_params.get("code").unwrap().clone();

        let redeem_url = format!("{mock_origin}/mobile/authorize/redeem");
        let redeem_resp = direct
            .post(&redeem_url)
            .json(&serde_json::json!({
                "code": code,
                "code_verifier": verifier,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(redeem_resp.status(), reqwest::StatusCode::OK);
        let redeem_json: serde_json::Value = redeem_resp.json().await.unwrap();
        let replay = direct
            .post(&redeem_url)
            .json(&serde_json::json!({
                "code": code,
                "code_verifier": verifier,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), reqwest::StatusCode::GONE);

        let token = redeem_json.get("secret").and_then(|v| v.as_str()).unwrap();
        let roster_resp = direct
            .get(&discovery.mobile_roster_url)
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(roster_resp.status(), reqwest::StatusCode::OK);
        let roster: Vec<serde_json::Value> = roster_resp.json().await.unwrap();
        assert_eq!(roster.len(), 1);

        let wg_params: crate::wireguard_keys::EnrollmentParams =
            serde_json::from_value(redeem_json.get("wireguard").cloned().unwrap()).unwrap();
        let prepared_enrollment = crate::wireguard_keys::prepare(
            &key_file,
            &client_public,
            discovery.wireguard.as_ref().unwrap(),
            &wg_params,
        )
        .unwrap();
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let row = cfg.gateways.iter_mut().find(|g| g.id == gw_id).unwrap();
            row.wireguard_enrolled_key = Some(client_public.clone());
            row.wireguard_enrollment = Some(prepared_enrollment.parameters(key_file.clone()));
            guard.save(&cfg).unwrap();
        }

        reconcile_saved(&state, &gw_id).unwrap();
        fabric.settled_gateway(&gw_id).await.unwrap();

        let client = proxy_client(&fabric);
        let p1_url =
            format!("http://alice--dddddddddddd.p1.proxy.e2e.invalid:{p1_http_port}/probe");
        let p2_url =
            format!("http://alice--dddddddddddd.p2.proxy.e2e.invalid:{p2_http_port}/probe");
        assert_eq!(
            client
                .get(&p1_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p1-ok"
        );
        assert_eq!(p1_hits.load(Ordering::Relaxed), 1);
        assert_eq!(p2_hits.load(Ordering::Relaxed), 0);
        assert_eq!(
            client
                .get(&p2_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p2-ok"
        );
        assert_eq!(p2_hits.load(Ordering::Relaxed), 1);

        // Protected unmapped IP fails via the proxy without bypassing to host.
        let unmapped_resp = client.get("http://10.7.0.1:1/probe").send().await.unwrap();
        assert_eq!(unmapped_resp.status(), reqwest::StatusCode::BAD_GATEWAY);

        let before: BTreeMap<String, u64> = fabric.ingress_instances(&gw_id).into_iter().collect();

        // Shut down p1's real tunnel driver and verify fail-closed + STOPPED view.
        fabric
            .shut_down_ingress_for_test(&gw_id, &format!("{gw_id}/p1"))
            .await;
        assert_eq!(fabric.view(&gw_id).0.as_deref(), Some(STOPPED));
        assert!(fabric
            .require_destination(&gw_id, "https://alice--dddddddddddd.p1.proxy.e2e.invalid")
            .unwrap_err()
            .contains(STOPPED));
        assert!(fabric
            .require_destination(&gw_id, "https://alice--dddddddddddd.p2.proxy.e2e.invalid")
            .is_ok());
        assert_eq!(
            client.get(&p1_url).send().await.unwrap().status(),
            reqwest::StatusCode::BAD_GATEWAY
        );
        assert_eq!(p1_hits.load(Ordering::Relaxed), 1);

        // Foreground reconcile_saved restarts only p1 and traffic succeeds again.
        reconcile_saved(&state, &gw_id).unwrap();
        fabric.settled_gateway(&gw_id).await.unwrap();
        let after: BTreeMap<String, u64> = fabric.ingress_instances(&gw_id).into_iter().collect();
        assert_ne!(
            after[&format!("{gw_id}/p1")],
            before[&format!("{gw_id}/p1")]
        );
        assert_eq!(
            after[&format!("{gw_id}/p2")],
            before[&format!("{gw_id}/p2")]
        );
        assert_ne!(fabric.view(&gw_id).0.as_deref(), Some(STOPPED));
        assert_eq!(
            client
                .get(&p1_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p1-ok"
        );
        assert_eq!(p1_hits.load(Ordering::Relaxed), 2);
        assert_eq!(
            client
                .get(&p2_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p2-ok"
        );
        assert_eq!(p2_hits.load(Ordering::Relaxed), 2);

        p1_task.abort();
        p2_task.abort();
        server_task.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires live wg-peer and mock-gateway harness"]
    async fn live_wg_peer_s5_stopped_recovery() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use tauri::{Listener, Manager};

        let mock_origin = std::env::var("CHAN_IOS_E2E_MOCK_ORIGIN")
            .expect("CHAN_IOS_E2E_MOCK_ORIGIN must be set");
        let client_priv_b64 = std::env::var("CHAN_IOS_E2E_CLIENT_PRIV")
            .expect("CHAN_IOS_E2E_CLIENT_PRIV must be set");
        let probe_red = std::env::var("CHAN_IOS_E2E_PROBE_RED").ok().as_deref() == Some("1");

        let priv_bytes: [u8; 32] = base64::engine::general_purpose::STANDARD
            .decode(client_priv_b64.trim())
            .expect("decode client private key")
            .try_into()
            .expect("32-byte client key");
        let client_secret = chan_wireguard::x25519::StaticSecret::from(priv_bytes);
        let client_public = base64::engine::general_purpose::STANDARD
            .encode(chan_wireguard::x25519::PublicKey::from(&client_secret).as_bytes());

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let lib_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(lib_home.path().join("library.toml"))
            .expect("open library");
        let embedded = crate::embedded::EmbeddedServer::for_tests(library).await;
        embedded.install_devserver_feed(
            Arc::clone(&state.devserver_feed) as Arc<dyn chan_server::DevserverFeedSource>
        );
        let _ = state.embedded.set(embedded);

        let fabric = fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let (signal_tx, mut signal_rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(crate::serve::SERVES_CHANGED, move |_| {
            let _ = signal_tx.send(());
        });
        let app_for_invalidate = app.handle().clone();
        let _ = state
            .gateway_manager
            .transport_invalidate
            .set(Arc::new(move |id| {
                let state = app_for_invalidate.state::<Arc<crate::AppState>>();
                invalidate_native(&app_for_invalidate, &state, id);
            }));

        let registry = crate::config::GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&state.gateway_remove_hook),
            Arc::clone(&state.gateway_manager),
        );
        let added = registry
            .add(chan_server::GatewayInput {
                url: mock_origin.clone(),
                label: Some("s5-e2e".into()),
                wireguard: None,
            })
            .unwrap();
        let gw_id = added.id;

        let wg_dir = store.lock().unwrap().wireguard_dir();
        let key_file = crate::wireguard_keys::key_path(&wg_dir, &gw_id);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&wg_dir)
            .unwrap();
        std::fs::write(&key_file, format!("{}\n", client_priv_b64.trim())).unwrap();
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();

        let discovery = crate::devserver::discover_gateway(&mock_origin)
            .await
            .unwrap();
        let direct = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let verifier = "s5-pkce-verifier-0123456789abcdef0123456789";
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        let auth_url = url::Url::parse_with_params(
            &discovery.mobile_authorize_url,
            &[
                ("redirect_uri", "chan://auth/callback"),
                ("state", "s5-state-1"),
                ("label", "ios-s5"),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("scopes", "mobile.account"),
                ("expires_in", "3600"),
                ("wireguard_public_key", client_public.as_str()),
            ],
        )
        .unwrap();
        let auth_resp = direct.get(auth_url).send().await.unwrap();
        assert_eq!(auth_resp.status(), reqwest::StatusCode::FOUND);
        let callback_url = url::Url::parse(
            auth_resp
                .headers()
                .get(reqwest::header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap(),
        )
        .unwrap();
        let code = callback_url
            .query_pairs()
            .find(|(k, _)| k == "code")
            .unwrap()
            .1
            .into_owned();
        let redeem_json: serde_json::Value = direct
            .post(format!("{mock_origin}/mobile/authorize/redeem"))
            .json(&serde_json::json!({ "code": code, "code_verifier": verifier }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let pat_secret = redeem_json["secret"].as_str().unwrap().to_string();
        let wg_params: crate::wireguard_keys::EnrollmentParams =
            serde_json::from_value(redeem_json["wireguard"].clone()).unwrap();
        let prepared_enrollment = crate::wireguard_keys::prepare(
            &key_file,
            &client_public,
            discovery.wireguard.as_ref().unwrap(),
            &wg_params,
        )
        .unwrap();

        let gw_cfg = {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let row = cfg.gateways.iter_mut().find(|g| g.id == gw_id).unwrap();
            row.wireguard_public_key = Some(client_public.clone());
            row.wireguard_key_file = Some(key_file.clone());
            row.wireguard_enrolled_key = Some(client_public);
            row.wireguard_enrollment = Some(prepared_enrollment.parameters(key_file));
            row.wireguard_protection = prepare(row).protection;
            let cloned = row.clone();
            guard.save(&cfg).unwrap();
            cloned
        };

        let roster_json: serde_json::Value = direct
            .get(&discovery.mobile_roster_url)
            .bearer_auth(&pat_secret)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let owner_user_id =
            uuid::Uuid::parse_str(roster_json["user_id"].as_str().unwrap()).unwrap();
        let devserver_id = roster_json["devservers"][0]["devserver_id"]
            .as_str()
            .unwrap()
            .to_string();
        let owner = roster_json["devservers"][0]["owner"]
            .as_str()
            .unwrap()
            .to_string();
        let label = roster_json["devservers"][0]["label"]
            .as_str()
            .unwrap()
            .to_string();
        let proxy_origin = roster_json["devservers"][0]["proxy_origin"]
            .as_str()
            .unwrap()
            .to_string();

        state.gateway_manager.seed_test_runtime(
            &gw_id,
            discovery,
            vec![crate::gateway::RosterDevserver {
                owner_user_id,
                owner: owner.clone(),
                devserver_id: devserver_id.clone(),
                label,
                online: true,
                shared: false,
                proxy_origin: Some(proxy_origin.clone()),
            }],
        );
        crate::auth::test_gateway_pats().lock().unwrap().insert(
            mock_origin.clone(),
            crate::auth::StoredPat {
                id: "pat-s5".into(),
                secret: pat_secret,
                label: "ios-s5".into(),
                expires_at: String::new(),
            },
        );

        reconcile_saved(&state, &gw_id).unwrap();
        fabric.settled_gateway(&gw_id).await.unwrap();

        let synth_id = crate::gateway::synthesized_row_id(&gw_id, &owner, &devserver_id);
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("http://127.0.0.1:8471/?t=boot".parse().unwrap()),
        )
        .build()
        .unwrap();

        let p1_url = format!(
            "http://alice--{}.p1.localtest.me:8080/api/library/windows?via=s5-p1-initial",
            &devserver_id[..12]
        );
        let p2_url = format!(
            "http://alice--{}.p2.localtest.me:8080/api/library/windows?via=s5-p2-initial",
            &devserver_id[..12]
        );
        let p1_origin = format!(
            "https://alice--{}.p1.localtest.me:8080",
            &devserver_id[..12]
        );
        let p2_origin = format!(
            "https://alice--{}.p2.localtest.me:8080",
            &devserver_id[..12]
        );
        let client = proxy_client(&fabric);

        crate::devserver::with_test_wireguard_http(fabric.address(), async {
            assert_eq!(
                client.get(&p1_url).send().await.unwrap().status(),
                reqwest::StatusCode::OK
            );
            assert_eq!(
                client.get(&p2_url).send().await.unwrap().status(),
                reqwest::StatusCode::OK
            );

            crate::connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("initial rostered connect over live wg-peer");
            let rec = state
                .devserver_feed
                .record_for_window_id("w-ctrl")
                .expect("w-ctrl in feed")
                .1;
            crate::mobile_auth::mobile_open_existing_window_with_app(
                app.handle(),
                &state,
                &synth_id,
                &rec,
            )
            .await
            .expect("open w-ctrl over live wg-peer");
            let active_remote_url = main.url().unwrap();

            let before_instances: BTreeMap<String, u64> =
                fabric.ingress_instances(&gw_id).into_iter().collect();
            let before_tunnels: BTreeMap<String, Tunnel> = fabric
                .ingress_tunnels_for_test(&gw_id)
                .into_iter()
                .collect();
            let p1_before = &before_tunnels[&format!("{gw_id}/p1")];
            let p2_before = &before_tunnels[&format!("{gw_id}/p2")];
            assert!(!p1_before.is_closed());
            assert!(!p2_before.is_closed());

            // Shut down p1 using real Tunnel::shut_down().
            fabric
                .shut_down_ingress_for_test(&gw_id, &format!("{gw_id}/p1"))
                .await;

            assert!(p1_before.is_closed());
            assert!(!p2_before.is_closed());

            let (summary, ingresses, _) = fabric.view(&gw_id);
            if probe_red {
                assert_eq!(summary.as_deref(), Some("connecting"));
            } else {
                assert_eq!(summary.as_deref(), Some(STOPPED));
            }
            assert_eq!(ingresses[0].status, STOPPED);
            assert_eq!(ingresses[1].status, "connected");
            assert!(fabric.changes_routes(&gw_id, &prepare(&gw_cfg), true));
            assert!(fabric
                .require_destination(&gw_id, &p1_origin)
                .unwrap_err()
                .contains(STOPPED));
            assert!(fabric.require_destination(&gw_id, &p2_origin).is_ok());

            let reconn_err =
                crate::reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                    .await
                    .expect_err("reconnect must fail closed while p1 is stopped");
            assert!(reconn_err.contains(STOPPED), "{reconn_err}");
            assert_eq!(
                main.url().unwrap(),
                active_remote_url,
                "failed WireGuard reconnect must keep main on the remote page"
            );

            let p1_stopped = client
                .get(format!(
                    "http://alice--{}.p1.localtest.me:8080/api/library/windows?via=s5-p1-stopped",
                    &devserver_id[..12]
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(p1_stopped.status(), reqwest::StatusCode::BAD_GATEWAY);

            let mid_instances: BTreeMap<String, u64> =
                fabric.ingress_instances(&gw_id).into_iter().collect();
            let mid_tunnels: BTreeMap<String, Tunnel> = fabric
                .ingress_tunnels_for_test(&gw_id)
                .into_iter()
                .collect();
            assert_eq!(
                mid_instances[&format!("{gw_id}/p2")],
                before_instances[&format!("{gw_id}/p2")]
            );
            assert!(!mid_tunnels[&format!("{gw_id}/p2")].is_closed());
            let p2_sibling = client
                .get(format!(
                    "http://alice--{}.p2.localtest.me:8080/api/library/windows?via=s5-p2-sibling",
                    &devserver_id[..12]
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(p2_sibling.status(), reqwest::StatusCode::OK);

            // Foreground resume sequence.
            fabric.suspend();
            let ticket = fabric.resume_ticket();
            fabric.settled_gateway(&gw_id).await.unwrap();
            while signal_rx.try_recv().is_ok() {}
            assert!(fabric.resume(ticket));
            reconcile_saved(&state, &gw_id).unwrap();
            fabric.settled_gateway(&gw_id).await.unwrap();

            let after_instances: BTreeMap<String, u64> =
                fabric.ingress_instances(&gw_id).into_iter().collect();
            let after_tunnels: BTreeMap<String, Tunnel> = fabric
                .ingress_tunnels_for_test(&gw_id)
                .into_iter()
                .collect();
            let p1_after = &after_tunnels[&format!("{gw_id}/p1")];
            let p2_after = &after_tunnels[&format!("{gw_id}/p2")];
            assert_ne!(
                after_instances[&format!("{gw_id}/p1")],
                before_instances[&format!("{gw_id}/p1")]
            );
            assert_eq!(
                after_instances[&format!("{gw_id}/p2")],
                before_instances[&format!("{gw_id}/p2")]
            );
            assert!(!p1_after.is_closed());
            assert!(!p2_after.is_closed());
            assert_ne!(fabric.view(&gw_id).0.as_deref(), Some(STOPPED));
            assert!(fabric.require_destination(&gw_id, &p1_origin).is_ok());

            crate::reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect("reconnect succeeds after foreground tunnel recovery");

            let p1_recovered = client
                .get(format!(
                    "http://alice--{}.p1.localtest.me:8080/api/library/windows?via=s5-p1-recovered",
                    &devserver_id[..12]
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(p1_recovered.status(), reqwest::StatusCode::OK);
            let p2_recovered = client
                .get(format!(
                    "http://alice--{}.p2.localtest.me:8080/api/library/windows?via=s5-p2-recovered",
                    &devserver_id[..12]
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(p2_recovered.status(), reqwest::StatusCode::OK);
        })
        .await;

        crate::auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&mock_origin);
    }

    pub(crate) struct LoopbackPeerForwarder {
        _tunnel: Tunnel,
        pub(crate) endpoint: String,
        pub(crate) public_key: String,
        pub(crate) http_port: u16,
        pub(crate) hits: Arc<std::sync::atomic::AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for LoopbackPeerForwarder {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    pub(crate) async fn start_loopback_peer_forwarder(
        client_public_key: &str,
        upstream: SocketAddr,
    ) -> LoopbackPeerForwarder {
        let (peer_secret, peer_public) = generate_secret();
        let client_pub = parse_public_key(client_public_key).unwrap();
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_addr = udp.local_addr().unwrap();
        let placeholder: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let config = chan_wireguard::config::Config {
            private_key: peer_secret,
            addresses: vec![chan_wireguard::config::Cidr {
                addr: "10.7.0.1".parse().unwrap(),
                prefix: 32,
            }],
            mtu: None,
            peer: chan_wireguard::config::Peer {
                public_key: client_pub,
                preshared_key: None,
                endpoint: chan_wireguard::config::Endpoint::parse("127.0.0.1:9").unwrap(),
                allowed_ips: vec![chan_wireguard::config::Cidr {
                    addr: "10.7.0.2".parse().unwrap(),
                    prefix: 32,
                }],
                persistent_keepalive: None,
            },
        };
        let tunnel = Tunnel::start_on(config, udp, placeholder).unwrap();
        let mut listener = tunnel.listen(0).unwrap();
        let http_port = listener.port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let task_hits = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            loop {
                let Ok(mut stream) = listener.accept().await else {
                    break;
                };
                let conn_hits = Arc::clone(&task_hits);
                tokio::spawn(async move {
                    conn_hits.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut target) = tokio::net::TcpStream::connect(upstream).await {
                        let _ = tokio::io::copy_bidirectional(&mut stream, &mut target).await;
                    }
                });
            }
        });
        LoopbackPeerForwarder {
            _tunnel: tunnel,
            endpoint: udp_addr.to_string(),
            public_key: peer_public,
            http_port,
            hits,
            task,
        }
    }

    #[tokio::test]
    async fn ios17_floor_gates_mobile_enrollment_key_generation_and_routes() {
        use std::sync::atomic::AtomicBool;
        let major = 17;

        // Public unprotected destination that remains reachable even when WireGuard refuses.
        let public_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let public_addr = public_listener.local_addr().unwrap();
        let public_router =
            axum::Router::new().route("/probe", axum::routing::get(|| async { "public-ok" }));
        let public_task = tokio::spawn(async move {
            axum::serve(public_listener, public_router).await.unwrap();
        });

        let p1_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let p1_udp_addr = p1_udp.local_addr().unwrap();
        let (p1_secret, p1_pub) = generate_secret();
        let p1_endpoint = p1_udp_addr.to_string();

        let mobile_enrollment = Arc::new(AtomicBool::new(true));
        let disc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let disc_origin = format!("http://{}", disc_listener.local_addr().unwrap());
        let disc_origin_route = disc_origin.clone();
        let p1_endpoint_route = p1_endpoint.clone();
        let p1_pub_route = p1_pub.clone();
        let enroll_flag = Arc::clone(&mobile_enrollment);
        let disc_router = axum::Router::new().route(
            "/.well-known/chan-gateway",
            axum::routing::get(move || {
                let origin = disc_origin_route.clone();
                let endpoint = p1_endpoint_route.clone();
                let pubkey = p1_pub_route.clone();
                let flag = Arc::clone(&enroll_flag);
                async move {
                    axum::Json(serde_json::json!({
                        "kind": "chan-gateway",
                        "api_version": 1,
                        "identity_origin": origin,
                        "mobile_authorize_url": format!("{origin}/mobile/authorize"),
                        "mobile_entry_url": format!("{origin}/mobile/v1/devserver/entry"),
                        "mobile_roster_url": format!("{origin}/mobile/v1/devservers"),
                        "devserver_proxy_origin": "https://proxy.f1f2.invalid",
                        "devserver_proxy_host_depth": 2,
                        "wireguard": {
                            "mobile_enrollment": flag.load(Ordering::Relaxed),
                            "endpoint": endpoint,
                            "public_key": pubkey,
                            "allowed_ips": ["10.7.0.1/32"],
                            "persistent_keepalive": 5,
                            "ingresses": [{
                                "id": "p1",
                                "endpoint": endpoint,
                                "public_key": pubkey,
                                "hosts": [{
                                    "name": "*.p1.f1f2.invalid",
                                    "addresses": ["10.7.0.1"]
                                }]
                            }]
                        }
                    }))
                }
            }),
        );
        let disc_task = tokio::spawn(async move {
            axum::serve(disc_listener, disc_router).await.unwrap();
        });

        // Fabric #1: iOS below the 17.0 floor refuses key generation and tunnel activation.
        let dir1 = tempfile::tempdir().unwrap();
        let store1 = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir1.path().join("config.json"),
        )));
        let state1 = Arc::new(crate::AppState::with_store(Arc::clone(&store1)));
        let fabric1 = Fabric::bind().await.unwrap();
        fabric1.set_capability(crate::ios_proxy_floor::require_supported_version(major - 1));
        assert!(state1
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric1))
            .is_ok());

        let reg1 = crate::config::GatewayConfigRegistry::new(
            Arc::clone(&store1),
            Arc::clone(&state1.gateway_remove_hook),
            Arc::clone(&state1.gateway_manager),
        );
        let gw1 = reg1
            .add(chan_server::GatewayInput {
                url: disc_origin.clone(),
                label: Some("ios16".into()),
                wireguard: None,
            })
            .unwrap();
        let key_err =
            crate::config::generate_wireguard_key(&store1, &state1.gateway_manager, &gw1.id)
                .await
                .unwrap_err();
        assert!(key_err.contains("iOS 17"), "{key_err}");

        let pre_key = crate::wireguard_keys::generate(dir1.path(), "gw-pre").unwrap();
        let mut pre_gw = gateway();
        pre_gw.id = "gw-pre".into();
        pre_gw.wireguard_public_key = Some(pre_key.public_key.clone());
        pre_gw.wireguard_enrolled_key = Some(pre_key.public_key);
        pre_gw.wireguard_key_file = Some(pre_key.path.clone());
        pre_gw.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: pre_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![crate::config::WireguardIngress {
                id: "p1".into(),
                endpoint: p1_endpoint.clone(),
                public_key: p1_pub.clone(),
                hosts: vec![crate::config::WireguardHost {
                    name: "*.p1.f1f2.invalid".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let pre_prepared = prepare(&pre_gw);
        pre_gw.wireguard_protection = pre_prepared.protection.clone();
        fabric1.reconcile(&pre_gw, pre_prepared).unwrap();
        fabric1.settled().await.unwrap();
        assert!(fabric1.policy.lock().unwrap().rows["gw-pre"]
            .routes
            .is_empty());
        assert!(fabric1
            .view("gw-pre")
            .2
            .as_deref()
            .is_some_and(|r| r.contains("iOS 17")));
        assert!(fabric1
            .require_destination("gw-pre", "https://tenant.p1.f1f2.invalid")
            .unwrap_err()
            .contains("iOS 17"));
        let client1 = proxy_client(&fabric1);
        assert_eq!(
            client1
                .get("http://tenant.p1.f1f2.invalid:8080/probe")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::BAD_GATEWAY
        );
        let public_url = format!("http://localhost.:{}/probe", public_addr.port());
        assert!(fabric1.require_destination("gw-pre", &public_url).is_ok());
        assert_eq!(
            client1
                .get(&public_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "public-ok"
        );

        // Fabric #2: iOS 17 permits discovery-gated key generation and routes protected traffic.
        let dir2 = tempfile::tempdir().unwrap();
        let store2 = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir2.path().join("config.json"),
        )));
        let state2 = Arc::new(crate::AppState::with_store(Arc::clone(&store2)));
        let fabric2 = Fabric::bind().await.unwrap();
        fabric2.set_capability(crate::ios_proxy_floor::require_supported_version(major));
        assert!(state2
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric2))
            .is_ok());

        let reg2 = crate::config::GatewayConfigRegistry::new(
            Arc::clone(&store2),
            Arc::clone(&state2.gateway_remove_hook),
            Arc::clone(&state2.gateway_manager),
        );
        let gw2 = reg2
            .add(chan_server::GatewayInput {
                url: disc_origin.clone(),
                label: Some("ios17".into()),
                wireguard: None,
            })
            .unwrap();

        mobile_enrollment.store(false, Ordering::Relaxed);
        let not_offered =
            crate::config::generate_wireguard_key(&store2, &state2.gateway_manager, &gw2.id)
                .await
                .unwrap();
        assert!(matches!(
            not_offered,
            chan_server::WireguardKeyOutcome::NotOffered
        ));

        mobile_enrollment.store(true, Ordering::Relaxed);
        let outcome =
            crate::config::generate_wireguard_key(&store2, &state2.gateway_manager, &gw2.id)
                .await
                .unwrap();
        let chan_server::WireguardKeyOutcome::Generated(entry) = outcome else {
            panic!("expected Generated WireGuard key on iOS 17");
        };
        let client_public = entry.wireguard_public_key.unwrap();
        let key_file = {
            let guard = store2.lock().unwrap();
            let cfg = guard.get().unwrap();
            let row = cfg.gateways.iter().find(|g| g.id == gw2.id).unwrap();
            crate::wireguard_keys::selected_path(&guard.wireguard_dir(), row).unwrap()
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let peer_cfg = chan_wireguard::config::Config {
            private_key: p1_secret,
            addresses: vec![chan_wireguard::config::Cidr {
                addr: "10.7.0.1".parse().unwrap(),
                prefix: 32,
            }],
            mtu: None,
            peer: chan_wireguard::config::Peer {
                public_key: parse_public_key(&client_public).unwrap(),
                preshared_key: None,
                endpoint: chan_wireguard::config::Endpoint::parse("127.0.0.1:9").unwrap(),
                allowed_ips: vec![chan_wireguard::config::Cidr {
                    addr: "10.7.0.2".parse().unwrap(),
                    prefix: 32,
                }],
                persistent_keepalive: None,
            },
        };
        let peer_tunnel =
            Tunnel::start_on(peer_cfg, p1_udp, "127.0.0.1:9".parse().unwrap()).unwrap();
        let mut peer_listener = peer_tunnel.listen(0).unwrap();
        let peer_port = peer_listener.port();
        let peer_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peer_hits_task = Arc::clone(&peer_hits);
        let peer_task = tokio::spawn(async move {
            loop {
                let Ok(mut stream) = peer_listener.accept().await else {
                    break;
                };
                let hits = Arc::clone(&peer_hits_task);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    if stream.read(&mut buf).await.unwrap_or(0) == 0 {
                        return;
                    }
                    hits.fetch_add(1, Ordering::Relaxed);
                    let body = "ios17-wg-ok";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let discovery = crate::devserver::discover_gateway(&disc_origin)
            .await
            .unwrap();
        let wg_params: crate::wireguard_keys::EnrollmentParams =
            serde_json::from_value(serde_json::json!({
                "server_public_key": p1_pub,
                "endpoint": p1_endpoint,
                "addresses": ["10.7.0.2/32"],
                "allowed_ips": ["10.7.0.1/32"],
                "persistent_keepalive": 5,
                "hosts": [{ "name": "*.p1.f1f2.invalid", "addresses": ["10.7.0.1"] }],
                "ingresses": [{
                    "id": "p1",
                    "server_public_key": p1_pub,
                    "endpoint": p1_endpoint,
                    "hosts": [{ "name": "*.p1.f1f2.invalid", "addresses": ["10.7.0.1"] }]
                }]
            }))
            .unwrap();
        let prepared = crate::wireguard_keys::prepare(
            &key_file,
            &client_public,
            discovery.wireguard.as_ref().unwrap(),
            &wg_params,
        )
        .unwrap();
        {
            let mut guard = store2.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let row = cfg.gateways.iter_mut().find(|g| g.id == gw2.id).unwrap();
            row.wireguard_enrolled_key = Some(client_public);
            row.wireguard_enrollment = Some(prepared.parameters(key_file));
            guard.save(&cfg).unwrap();
        }
        reconcile_saved(&state2, &gw2.id).unwrap();
        fabric2.settled_gateway(&gw2.id).await.unwrap();
        assert!(fabric2
            .require_destination(&gw2.id, "https://tenant.p1.f1f2.invalid")
            .is_ok());
        let client2 = proxy_client(&fabric2);
        assert_eq!(
            client2
                .get(format!("http://tenant.p1.f1f2.invalid:{peer_port}/probe"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "ios17-wg-ok"
        );
        assert_eq!(peer_hits.load(Ordering::Relaxed), 1);

        peer_task.abort();
        disc_task.abort();
        public_task.abort();
    }

    #[tokio::test]
    async fn enrolled_two_ingress_discovery_retire_and_reconcile_recovery() {
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let p1_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let p2_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let p1_udp_addr = p1_udp.local_addr().unwrap();
        let p2_udp_addr = p2_udp.local_addr().unwrap();
        let (p1_secret, p1_pub) = generate_secret();
        let (p2_secret, p2_pub) = generate_secret();

        struct MockDisc {
            origin: String,
            p1_pub: String,
            p1_endpoint: String,
            p2_pub: String,
            p2_endpoint: String,
            include_p1: Mutex<bool>,
            codes: Mutex<std::collections::HashMap<String, String>>,
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let mock = Arc::new(MockDisc {
            origin: origin.clone(),
            p1_pub,
            p1_endpoint: p1_udp_addr.to_string(),
            p2_pub,
            p2_endpoint: p2_udp_addr.to_string(),
            include_p1: Mutex::new(true),
            codes: Mutex::new(std::collections::HashMap::new()),
        });

        let router = axum::Router::new()
            .route(
                "/.well-known/chan-gateway",
                axum::routing::get({
                    let mock = Arc::clone(&mock);
                    move || {
                        let mock = Arc::clone(&mock);
                        async move {
                            let with_p1 = *mock.include_p1.lock().unwrap();
                            let mut ingresses = Vec::new();
                            if with_p1 {
                                ingresses.push(serde_json::json!({
                                    "id": "p1",
                                    "endpoint": mock.p1_endpoint,
                                    "public_key": mock.p1_pub,
                                    "hosts": [{ "name": "*.p1.f2f3.invalid", "addresses": ["10.7.0.1"] }]
                                }));
                            }
                            ingresses.push(serde_json::json!({
                                "id": "p2",
                                "endpoint": mock.p2_endpoint,
                                "public_key": mock.p2_pub,
                                "hosts": [{ "name": "*.p2.f2f3.invalid", "addresses": ["10.7.0.1"] }]
                            }));
                            let (primary_ep, primary_pk) = if with_p1 {
                                (&mock.p1_endpoint, &mock.p1_pub)
                            } else {
                                (&mock.p2_endpoint, &mock.p2_pub)
                            };
                            axum::Json(serde_json::json!({
                                "kind": "chan-gateway",
                                "api_version": 1,
                                "identity_origin": mock.origin,
                                "mobile_authorize_url": format!("{}/mobile/authorize", mock.origin),
                                "mobile_entry_url": format!("{}/mobile/v1/devserver/entry", mock.origin),
                                "mobile_roster_url": format!("{}/mobile/v1/devservers", mock.origin),
                                "devserver_proxy_origin": "https://proxy.f2f3.invalid",
                                "devserver_proxy_host_depth": 2,
                                "wireguard": {
                                    "mobile_enrollment": true,
                                    "endpoint": primary_ep,
                                    "public_key": primary_pk,
                                    "allowed_ips": ["10.7.0.1/32"],
                                    "persistent_keepalive": 5,
                                    "ingresses": ingresses
                                }
                            }))
                        }
                    }
                }),
            )
            .route(
                "/mobile/authorize",
                axum::routing::get({
                    let mock = Arc::clone(&mock);
                    move |axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| {
                        let mock = Arc::clone(&mock);
                        async move {
                            let challenge = q.get("code_challenge").cloned().unwrap();
                            let state_param = q.get("state").cloned().unwrap();
                            let code = "code-f2f3".to_string();
                            mock.codes.lock().unwrap().insert(code.clone(), challenge);
                            let location = format!("chan://auth/callback?code={code}&state={state_param}");
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::FOUND)
                                .header(axum::http::header::LOCATION, location)
                                .body(axum::body::Body::empty())
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/mobile/authorize/redeem",
                axum::routing::post({
                    let mock = Arc::clone(&mock);
                    move |axum::Json(body): axum::Json<serde_json::Value>| {
                        let mock = Arc::clone(&mock);
                        async move {
                            let code = body["code"].as_str().unwrap_or("");
                            let verifier = body["code_verifier"].as_str().unwrap_or("");
                            let challenge = mock.codes.lock().unwrap().remove(code).unwrap();
                            let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD
                                .encode(Sha256::digest(verifier.as_bytes()));
                            assert_eq!(expected, challenge);
                            axum::Json(serde_json::json!({
                                "id": "11111111-1111-1111-1111-111111111111",
                                "secret": "pat-f2f3",
                                "label": "ios-f2f3",
                                "expires_at": null,
                                "wireguard": {
                                    "server_public_key": mock.p1_pub,
                                    "endpoint": mock.p1_endpoint,
                                    "addresses": ["10.7.0.2/32"],
                                    "allowed_ips": ["10.7.0.1/32"],
                                    "persistent_keepalive": 5,
                                    "hosts": [{ "name": "*.p1.f2f3.invalid", "addresses": ["10.7.0.1"] }],
                                    "ingresses": [
                                        {
                                            "id": "p1",
                                            "server_public_key": mock.p1_pub,
                                            "endpoint": mock.p1_endpoint,
                                            "hosts": [{ "name": "*.p1.f2f3.invalid", "addresses": ["10.7.0.1"] }]
                                        },
                                        {
                                            "id": "p2",
                                            "server_public_key": mock.p2_pub,
                                            "endpoint": mock.p2_endpoint,
                                            "hosts": [{ "name": "*.p2.f2f3.invalid", "addresses": ["10.7.0.1"] }]
                                        }
                                    ]
                                }
                            }))
                        }
                    }
                }),
            );
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let registry = crate::config::GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&state.gateway_remove_hook),
            Arc::clone(&state.gateway_manager),
        );
        let added = registry
            .add(chan_server::GatewayInput {
                url: origin.clone(),
                label: Some("f2f3".into()),
                wireguard: None,
            })
            .unwrap();
        let gw_id = added.id;

        let chan_server::WireguardKeyOutcome::Generated(entry) =
            crate::config::generate_wireguard_key(&store, &state.gateway_manager, &gw_id)
                .await
                .unwrap()
        else {
            panic!("expected Generated key");
        };
        let client_public = entry.wireguard_public_key.unwrap();
        let key_file = {
            let guard = store.lock().unwrap();
            let cfg = guard.get().unwrap();
            let row = cfg.gateways.iter().find(|g| g.id == gw_id).unwrap();
            crate::wireguard_keys::selected_path(&guard.wireguard_dir(), row).unwrap()
        };

        let spawn_peer = |secret: chan_wireguard::x25519::StaticSecret,
                          udp: tokio::net::UdpSocket,
                          body: &'static str| {
            let cfg = chan_wireguard::config::Config {
                private_key: secret,
                addresses: vec![chan_wireguard::config::Cidr {
                    addr: "10.7.0.1".parse().unwrap(),
                    prefix: 32,
                }],
                mtu: None,
                peer: chan_wireguard::config::Peer {
                    public_key: parse_public_key(&client_public).unwrap(),
                    preshared_key: None,
                    endpoint: chan_wireguard::config::Endpoint::parse("127.0.0.1:9").unwrap(),
                    allowed_ips: vec![chan_wireguard::config::Cidr {
                        addr: "10.7.0.2".parse().unwrap(),
                        prefix: 32,
                    }],
                    persistent_keepalive: None,
                },
            };
            let tunnel = Tunnel::start_on(cfg, udp, "127.0.0.1:9".parse().unwrap()).unwrap();
            let mut listener = tunnel.listen(0).unwrap();
            let port = listener.port();
            let hits = Arc::new(AtomicUsize::new(0));
            let task_hits = Arc::clone(&hits);
            let task = tokio::spawn(async move {
                loop {
                    let Ok(mut stream) = listener.accept().await else {
                        break;
                    };
                    let conn_hits = Arc::clone(&task_hits);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        if stream.read(&mut buf).await.unwrap_or(0) == 0 {
                            return;
                        }
                        conn_hits.fetch_add(1, Ordering::Relaxed);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            (tunnel, port, hits, task)
        };
        let (_t1, p1_port, p1_hits, p1_task) = spawn_peer(p1_secret, p1_udp, "p1-ok");
        let (_t2, p2_port, p2_hits, p2_task) = spawn_peer(p2_secret, p2_udp, "p2-ok");

        let direct = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let discovery = crate::devserver::discover_gateway(&origin).await.unwrap();
        let verifier = "f2f3-pkce-verifier-0123456789abcdef0123456789";
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        let auth_url = url::Url::parse_with_params(
            &discovery.mobile_authorize_url,
            &[
                ("redirect_uri", "chan://auth/callback"),
                ("state", "st-f2f3"),
                ("label", "ios"),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("scopes", "mobile.account"),
                ("expires_in", "3600"),
                ("wireguard_public_key", client_public.as_str()),
            ],
        )
        .unwrap();
        let auth_resp = direct.get(auth_url).send().await.unwrap();
        let callback = url::Url::parse(
            auth_resp
                .headers()
                .get(reqwest::header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap(),
        )
        .unwrap();
        let code = callback
            .query_pairs()
            .find(|(k, _)| k == "code")
            .unwrap()
            .1
            .into_owned();
        let redeem_json: serde_json::Value = direct
            .post(format!("{origin}/mobile/authorize/redeem"))
            .json(&serde_json::json!({ "code": code, "code_verifier": verifier }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let wg_params: crate::wireguard_keys::EnrollmentParams =
            serde_json::from_value(redeem_json["wireguard"].clone()).unwrap();
        let prepared_enrollment = crate::wireguard_keys::prepare(
            &key_file,
            &client_public,
            discovery.wireguard.as_ref().unwrap(),
            &wg_params,
        )
        .unwrap();
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let row = cfg.gateways.iter_mut().find(|g| g.id == gw_id).unwrap();
            row.wireguard_enrolled_key = Some(client_public);
            row.wireguard_enrollment = Some(prepared_enrollment.parameters(key_file));
            guard.save(&cfg).unwrap();
        }
        reconcile_saved(&state, &gw_id).unwrap();
        fabric.settled_gateway(&gw_id).await.unwrap();

        let client = proxy_client(&fabric);
        let p1_url = format!("http://alice--dddddddddddd.p1.f2f3.invalid:{p1_port}/probe");
        let p2_url = format!("http://alice--dddddddddddd.p2.f2f3.invalid:{p2_port}/probe");
        assert_eq!(
            client
                .get(&p1_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p1-ok"
        );
        assert_eq!(
            client
                .get(&p2_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p2-ok"
        );
        assert_eq!(p1_hits.load(Ordering::Relaxed), 1);
        assert_eq!(p2_hits.load(Ordering::Relaxed), 1);

        let before: BTreeMap<String, u64> = fabric.ingress_instances(&gw_id).into_iter().collect();

        // Discovery drops p1 while leaving p2 intact.
        *mock.include_p1.lock().unwrap() = false;
        let disc_without_p1 = crate::devserver::discover_gateway(&origin).await.unwrap();
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let row = cfg.gateways.iter_mut().find(|g| g.id == gw_id).unwrap();
            assert!(reconcile_discovery(row, &disc_without_p1).unwrap());
            guard.save(&cfg).unwrap();
        }
        reconcile_saved(&state, &gw_id).unwrap();
        fabric.settled_gateway(&gw_id).await.unwrap();

        let after_retire: BTreeMap<String, u64> =
            fabric.ingress_instances(&gw_id).into_iter().collect();
        assert!(!after_retire.contains_key(&format!("{gw_id}/p1")));
        assert_eq!(
            after_retire[&format!("{gw_id}/p2")],
            before[&format!("{gw_id}/p2")]
        );
        assert!(fabric
            .require_destination(&gw_id, "https://tenant.p1.f2f3.invalid")
            .is_err());
        assert_eq!(
            client.get(&p1_url).send().await.unwrap().status(),
            reqwest::StatusCode::BAD_GATEWAY
        );
        assert_eq!(p1_hits.load(Ordering::Relaxed), 1);
        assert!(fabric
            .require_destination(&gw_id, "https://tenant.p2.f2f3.invalid")
            .is_ok());
        assert_eq!(
            client
                .get(&p2_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p2-ok"
        );
        assert_eq!(p2_hits.load(Ordering::Relaxed), 2);

        // Discovery re-advertises p1; reconcile_discovery + reconcile_saved starts a fresh p1 tunnel.
        *mock.include_p1.lock().unwrap() = true;
        let disc_with_p1 = crate::devserver::discover_gateway(&origin).await.unwrap();
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let row = cfg.gateways.iter_mut().find(|g| g.id == gw_id).unwrap();
            assert!(reconcile_discovery(row, &disc_with_p1).unwrap());
            guard.save(&cfg).unwrap();
        }
        reconcile_saved(&state, &gw_id).unwrap();
        fabric.settled_gateway(&gw_id).await.unwrap();

        let after_restore: BTreeMap<String, u64> =
            fabric.ingress_instances(&gw_id).into_iter().collect();
        assert_ne!(
            after_restore[&format!("{gw_id}/p1")],
            before[&format!("{gw_id}/p1")]
        );
        assert_eq!(
            after_restore[&format!("{gw_id}/p2")],
            before[&format!("{gw_id}/p2")]
        );
        assert_eq!(
            client
                .get(&p1_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p1-ok"
        );
        assert_eq!(
            client
                .get(&p2_url)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "p2-ok"
        );
        assert_eq!(p1_hits.load(Ordering::Relaxed), 2);
        assert_eq!(p2_hits.load(Ordering::Relaxed), 3);

        p1_task.abort();
        p2_task.abort();
        server_task.abort();
    }
}
