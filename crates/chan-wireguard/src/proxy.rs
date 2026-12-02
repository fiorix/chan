//! The loopback HTTP proxy: one adapter through which a webview, an HTTP
//! client and a WebSocket dial reach hosts behind the tunnels.
//!
//! Every outbound leg the desktop has already knows how to dial through
//! an HTTP proxy, so one proxy on loopback puts them all inside the
//! tunnels without a TUN device and without a change to any of them. The
//! routing table is a live list of routes, each a tunnel under an id the
//! caller chose, which the caller edits while the proxy serves: a host
//! name a route maps is opened through its tunnel with no lookup on the
//! host, a destination inside one route's AllowedIPs is opened through
//! that route's tunnel, and anything else is connected directly on the
//! host. The pass-through is load-bearing, not a convenience: a webview
//! told to use a proxy sends every origin through it, loopback included
//! on Linux, so a proxy that refused the rest would take the local windows
//! down with it.
//!
//! Two request shapes are served. `CONNECT host:port` is what a browser
//! sends for an `https://` or `wss://` origin: the connection to the
//! destination is opened and the two are spliced. An absolute-form
//! request (`GET http://host/path`) is what a browser sends for a plain
//! `http://` origin, the local workspace windows among them: the request
//! is forwarded over a connection opened for it, with the response
//! streamed back, and an `Upgrade` the destination accepts is bridged.
//! hyper serves each client connection, so the same connection carries
//! any number of requests to any number of destinations, which is why a
//! transparent splice after the first request line would not do.

#[cfg(test)]
use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::future::{poll_fn, Future};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use http_body_util::{Either, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1 as client;
use hyper::ext::ReasonPhrase;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::http::uri::{self, PathAndQuery};
use hyper::server::conn::http1 as server;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Uri, Version};
use hyper_util::rt::{TokioIo, TokioTimer};
use parking_lot::{Mutex, RwLock};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use tokio::io::{copy_bidirectional, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
#[cfg(test)]
use tokio::sync::oneshot;
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

use crate::{config::Cidr, tunnel::Tunnel};

/// The most a request head may take; one longer is answered `431`. hyper
/// reads a head into one buffer bounded by this, so a client that never
/// ends its head cannot grow it forever. A browser's head is a few KiB,
/// cookies included.
const MAX_HEAD: usize = 64 * 1024;

/// How long a client has to send a request head, counted from the end
/// of the previous response as well as from the connect, so an idle
/// keep-alive connection is closed after this too. The close carries no
/// response; a browser reopens a connection it finds closed.
const HEAD_TIMEOUT: Duration = Duration::from_secs(60);

/// How long resolving the authority and opening the connection may take
/// together before the client is told the gateway timed out. This remains
/// the bound when a tunnel still has a session or awaits endpoint resolution.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// A request's SYN starts a handshake attempt when a tunnel has no session.
/// Give that attempt time to finish before refusing; the bound stays below
/// the connecting page's probe timeout so it can read the refusal and state.
const SESSION_TIMEOUT: Duration = Duration::from_secs(3);

/// Connections served at once. Past this the proxy stops accepting until
/// one ends, so a runaway local client cannot take every descriptor the
/// process has; the kernel's listen backlog holds the overflow.
const MAX_CONNECTIONS: usize = 256;

/// The pause after a failed accept (out of descriptors, most likely), so
/// the loop does not spin on the same error.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Maximum number of warn-level outcome lines emitted per 10 s window per
/// proxy before counting and carrying `suppressed` on the next allowed line.
const WARN_RATE_LIMIT_BURST: u64 = 8;
const WARN_RATE_LIMIT_WINDOW_MS: u64 = 10_000;

/// Cadence of the connection supervisor's per-minute activity summary.
const SUMMARY_INTERVAL: Duration = Duration::from_secs(60);

/// TCP keepalive on accepted loopback client sockets as belt and braces: probe
/// after 60 s idle, then every 10 s for 3 tries (~90 s idle reap; a loopback
/// peer normally closes with FIN or RST short of a kernel fault). Only the
/// configured option values are verified by the crate's tests on Linux; OS
/// socket reap and non-Linux platforms are not established by tests here.
const CLIENT_KEEPALIVE_IDLE: Duration = Duration::from_secs(60);
const CLIENT_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const CLIENT_KEEPALIVE_RETRIES: u32 = 3;

/// TCP keepalive on direct upstream sockets: for an idle socket, probe after
/// 60 s idle and then every 60 s for 4 tries (~300 s idle reap), so an outage
/// under 3 minutes always survives, up to 4 minutes depending on when in the
/// probe period it starts. With unacknowledged data in flight, the kernel sends
/// no keepalive probes and its own TCP retransmission limit governs reap. Only
/// the configured option values are verified by the crate's tests on Linux; OS
/// socket reap and non-Linux platforms are not established by tests here.
const DIRECT_KEEPALIVE_IDLE: Duration = Duration::from_secs(60);
const DIRECT_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(60);
const DIRECT_KEEPALIVE_RETRIES: u32 = 4;

/// smoltcp keepalive interval and abort timeout on proxy-opened tunnel streams:
/// 60 s probe cadence and 300 s abort timeout (reap at 300 s of polled time,
/// idle or with data in flight), so an outage under 3 minutes always survives,
/// up to 4 minutes depending on when in the probe period it starts, without
/// enabling keepalive or an idle timeout on `Tunnel::connect` for other
/// callers.
const TUNNEL_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(60);
const TUNNEL_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(300);

fn set_tcp_keepalive(
    stream: &TcpStream,
    idle: Duration,
    interval: Duration,
    retries: u32,
    label: &str,
) {
    let _ = (interval, retries);
    let keepalive = socket2::TcpKeepalive::new().with_time(idle);
    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "illumos",
        target_os = "ios",
        target_os = "visionos",
        target_os = "linux",
        target_os = "macos",
        target_os = "netbsd",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "windows",
        target_os = "cygwin",
        all(target_os = "wasi", not(target_env = "p1")),
    ))]
    let keepalive = keepalive.with_interval(interval).with_retries(retries);
    if let Err(error) = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive) {
        tracing::debug!(%error, "{label}");
    }
}

const PROBE_PATH: &str = "/.well-known/chan-connect-proxy-probe/v1";
const PROBE_NONCE_HEADER: &str = "x-chan-proxy-nonce";
const PROBE_MAC_HEADER: &str = "x-chan-proxy-mac";
const PROBE_DOMAIN: &[u8; 20] = b"chan.proxy.probe.v1\0";

/// One route of a [`ConnectProxy`]'s table.
#[derive(Clone, Debug)]
pub struct ProxyRoute {
    /// The tunnel that carries the destinations inside its peer's
    /// AllowedIPs. The route holds a handle of its own, so the tunnel runs
    /// at least as long as the route is in the table.
    pub tunnel: Tunnel,
    /// Host names the tunnel carries by name: a request for one connects
    /// through `tunnel` to its addresses with no lookup on the host. Empty
    /// for a route that carries destinations by address only.
    pub hosts: Vec<HostRoute>,
}

/// A host name a route carries without a lookup on the host, and the
/// tunnel addresses it stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRoute {
    /// A DNS name, or `*.` followed by one, which matches a name with one
    /// or more labels in front of that suffix but never the suffix alone.
    /// Matched without regard to ASCII case.
    pub name: String,
    /// The addresses a request for the name connects to, in order: the
    /// first of a family the tunnel has an address of is used. Each lies
    /// inside the route's tunnel's AllowedIPs.
    pub addresses: Vec<IpAddr>,
}

impl HostRoute {
    /// Whether the request authority `name`, already a well-formed DNS
    /// name, is this entry's name or falls under its wildcard.
    fn matches(&self, name: &str) -> bool {
        host_matches(&self.name, name)
    }
}

fn host_matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_prefix("*.") {
        Some(suffix) => {
            // The suffix and the dot in front of it, after at least one
            // label; every name here is ASCII, so byte offsets are
            // character offsets.
            let Some(head) = name.len().checked_sub(suffix.len() + 1) else {
                return false;
            };
            head > 0
                && name.as_bytes()[head] == b'.'
                && name[head + 1..].eq_ignore_ascii_case(suffix)
        }
        None => name.eq_ignore_ascii_case(pattern),
    }
}

/// Destinations that must never use the host's direct network path.
///
/// Live routes take precedence. Keep this set independently of live tunnels,
/// including destinations of an ingress that failed to start or was retired.
#[derive(Clone, Debug, Default)]
pub struct ProtectedDestinations {
    /// Exact DNS names or `*.` suffix patterns, as in [`HostRoute::name`].
    pub hosts: Vec<String>,
    /// Address ranges refused when no live tunnel route carries them.
    pub networks: Vec<Cidr>,
}

impl ProtectedDestinations {
    /// Validate host patterns and network prefixes without publishing policy.
    pub fn validate(&self) -> io::Result<()> {
        if self.hosts.iter().any(|host| host.parse::<IpAddr>().is_ok()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "use protected networks for IP addresses, not host patterns",
            ));
        }
        if self
            .hosts
            .iter()
            .any(|host| !is_dns_name(host.strip_prefix("*.").unwrap_or(host)))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a protected host is not a DNS name or *. and a DNS name",
            ));
        }
        if self
            .networks
            .iter()
            .any(|network| network.prefix > if network.addr.is_ipv4() { 32 } else { 128 })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a protected network has an invalid prefix length",
            ));
        }
        Ok(())
    }

    fn host(&self, host: &Host) -> bool {
        match host {
            Host::Name(name) => self
                .hosts
                .iter()
                .any(|pattern| host_matches(pattern, name.strip_suffix('.').unwrap_or(name))),
            Host::Ip(_) => false,
        }
    }

    fn address(&self, address: IpAddr) -> bool {
        self.networks
            .iter()
            .any(|network| network.contains(address) || admitted_alias(network, address).is_some())
    }
}

// An explicit mapped-v6 range also names its IPv4 spelling. A generic IPv6
// range such as ::/0 keeps its family meaning instead of capturing IPv4.
fn admitted_alias(network: &Cidr, address: IpAddr) -> Option<IpAddr> {
    let alias = match address {
        IpAddr::V4(address) => match network.addr {
            IpAddr::V6(prefix) if network.prefix >= 96 && prefix.to_ipv4_mapped().is_some() => {
                Some(IpAddr::V6(address.to_ipv6_mapped()))
            }
            _ => None,
        },
        IpAddr::V6(address) => address.to_ipv4_mapped().map(IpAddr::V4),
    }?;
    network.contains(alias).then_some(alias)
}

/// Completion of the connections and drivers retired by a protected-table update.
///
/// The proxy remains alive until this value is dropped or its wait completes.
/// Dropping the value does not undo denial or restart retired connections.
#[derive(Debug)]
pub struct Retirement {
    _proxy: Arc<ConnectProxy>,
    tunnels: Vec<Tunnel>,
    connections: Vec<watch::Receiver<()>>,
}

impl Retirement {
    /// Wait for retired tunnel drivers and cancelled direct connections to end.
    /// The caller may apply its own timeout; cancellation leaves protection set.
    pub async fn wait(self) {
        for tunnel in self.tunnels {
            tunnel.stopped().await;
        }
        for mut ended in self.connections {
            while ended.changed().await.is_ok() {}
        }
    }
}

/// Refuse a route whose host map could send a mapped name anywhere but
/// through its tunnel: a name no request authority can match, or an
/// address outside the tunnel's AllowedIPs, which `Tunnel::connect` would
/// refuse and nothing would carry.
fn check_route(route: &ProxyRoute) -> io::Result<()> {
    for host in &route.hosts {
        let suffix = host.name.strip_prefix("*.").unwrap_or(&host.name);
        if !is_dns_name(suffix) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the route's host {:?} is not a DNS name or *. and a DNS name",
                    host.name
                ),
            ));
        }
        let allowed = route.tunnel.allowed_ips();
        if let Some(outside) = host
            .addresses
            .iter()
            .find(|ip| !allowed.iter().any(|cidr| cidr.contains(**ip)))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the route maps {} to {outside}, which is outside its tunnel's AllowedIPs",
                    host.name
                ),
            ));
        }
    }
    Ok(())
}

/// An HTTP proxy on a loopback address that routes by destination.
///
/// Serves from the bound address until dropped, and every connection open
/// through it ends with it. It has no authentication, which is why it
/// binds loopback only: any process on the host may open a connection
/// through a tunnel, the same reach a kernel WireGuard interface on the
/// host would give it, and nothing beyond the host can.
///
/// The routes are live: [`add_route`](Self::add_route),
/// [`replace_route`](Self::replace_route) and
/// [`remove_route`](Self::remove_route) change them while the proxy serves,
/// and each request reads the table as it is when its destination is
/// opened. A connection already open keeps the stream it opened, so
/// replacing or removing its route does not end it; it ends when its
/// tunnel does, which is when the last handle of that tunnel is dropped,
/// the route's own included. [`replace_protected_routes`](Self::replace_protected_routes)
/// opts into denied destinations and explicit retirement instead; legacy
/// mutations then refuse without changing the protected policy.
pub struct ConnectProxy {
    local: SocketAddr,
    probe_key: Arc<hmac::Key>,
    loopback_allowed: Arc<AtomicBool>,
    router: Arc<Router>,
    #[cfg(test)]
    metrics: Arc<ProxyMetrics>,
    permits: Arc<Semaphore>,
    incoming: mpsc::UnboundedSender<Accepted>,
    supervisor: JoinHandle<()>,
    restart_lock: tokio::sync::Mutex<()>,
    state: Mutex<ListenerState>,
    #[cfg(test)]
    test_hooks: Arc<TestHooks>,
}

struct Accepted {
    socket: TcpStream,
    peer: SocketAddr,
    permit: OwnedSemaphorePermit,
}

struct ListenerState {
    accept: Option<JoinHandle<()>>,
    /// Already-aborted listener handles whose await was interrupted by
    /// cancelling a restart future; the next restart finishes awaiting them
    /// before rebinding so the port is free.
    stopping: Vec<JoinHandle<()>>,
    generation: u64,
    closed: bool,
}

/// Returns any unawaited aborted listener handles to [`ListenerState::stopping`]
/// if an in-flight [`ConnectProxy::restart_listener`] future is cancelled.
struct StoppingGuard<'a> {
    state: &'a Mutex<ListenerState>,
    handles: Vec<JoinHandle<()>>,
}

impl Drop for StoppingGuard<'_> {
    fn drop(&mut self) {
        if self.handles.is_empty() {
            return;
        }
        let mut state = self.state.lock();
        if state.closed {
            for handle in self.handles.drain(..) {
                handle.abort();
            }
        } else {
            state.stopping.append(&mut self.handles);
        }
    }
}

impl ConnectProxy {
    /// Bind `bind` and serve over `tunnels`, as
    /// [`bind_routed`](Self::bind_routed) does with one route per tunnel,
    /// in order, under the ids `"0"`, `"1"` and so on, and no host names.
    pub async fn bind(tunnels: Vec<Tunnel>, bind: SocketAddr) -> io::Result<ConnectProxy> {
        let routes = tunnels
            .into_iter()
            .enumerate()
            .map(|(index, tunnel)| {
                let route = ProxyRoute {
                    tunnel,
                    hosts: Vec::new(),
                };
                (index.to_string(), route)
            })
            .collect();
        Self::bind_routed(routes, bind).await
    }

    /// Bind `bind`, which must be a loopback address (port 0 picks one),
    /// and serve CONNECT and plain-HTTP forwarding with `routes` as the
    /// starting table, each under its id. A host name the table maps is
    /// matched first, in table order, and connected through its route's
    /// tunnel with no lookup on the host; any other destination is
    /// resolved, and the first route, in table order, whose tunnel's
    /// AllowedIPs contain a resolved address carries it, while a
    /// destination inside none is connected directly. An empty table
    /// connects everything directly until a route is added. Two routes
    /// under one id are refused with `AlreadyExists`, and a host map that
    /// [`add_route`](Self::add_route) refuses is refused here the same way.
    /// Must be called within a tokio runtime, which the accept task runs
    /// on.
    pub async fn bind_routed(
        routes: Vec<(String, ProxyRoute)>,
        bind: SocketAddr,
    ) -> io::Result<ConnectProxy> {
        Self::bind_routed_inner(routes, bind, false, SUMMARY_INTERVAL).await
    }

    /// Bind a routed proxy that connects exact loopback authorities directly
    /// while loopback destinations are allowed.
    ///
    /// The exception is immutable and precedes routes and protected
    /// destinations: `localhost` (ASCII case-insensitive), `127.0.0.1`, and
    /// `::1` remain local. Other names and addresses are not exempt, even if
    /// they resolve or map to loopback. Existing local connections keep this
    /// exception through route updates.
    /// [`set_loopback_allowed`](Self::set_loopback_allowed) overrides the
    /// exception for subsequent requests.
    pub async fn bind_routed_with_loopback_bypass(
        routes: Vec<(String, ProxyRoute)>,
        bind: SocketAddr,
    ) -> io::Result<ConnectProxy> {
        Self::bind_routed_inner(routes, bind, true, SUMMARY_INTERVAL).await
    }

    async fn bind_routed_inner(
        routes: Vec<(String, ProxyRoute)>,
        bind: SocketAddr,
        bypass_loopback: bool,
        summary_interval: Duration,
    ) -> io::Result<ConnectProxy> {
        if !bind.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the proxy has no authentication and binds a loopback address only",
            ));
        }
        let mut table: Vec<(String, ProxyRoute)> = Vec::with_capacity(routes.len());
        for (id, route) in routes {
            check_route(&route)?;
            if table.iter().any(|(held, _)| *held == id) {
                return Err(held_id(&id));
            }
            table.push((id, route));
        }
        let probe_key = Arc::new(probe_key(&SystemRandom::new())?);
        let loopback_allowed = Arc::new(AtomicBool::new(true));
        let listener = TcpListener::bind(bind).await?;
        let local = listener.local_addr()?;
        let count = table.len();
        #[cfg(test)]
        let test_hooks = Arc::new(TestHooks::new());
        let router = Arc::new(Router {
            table: RwLock::new(Routing {
                routes: table,
                protected: None,
                direct: Vec::new(),
                bypass_loopback,
            }),
            #[cfg(test)]
            hooks: test_hooks.clone(),
            #[cfg(test)]
            test_resolver: RwLock::new(HashMap::new()),
        });
        let metrics = Arc::new(ProxyMetrics::new());
        let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let (incoming, incoming_rx) = mpsc::unbounded_channel();
        let supervisor = tokio::spawn(connection_supervisor(
            router.clone(),
            probe_key.clone(),
            loopback_allowed.clone(),
            metrics.clone(),
            summary_interval,
            incoming_rx,
            #[cfg(test)]
            test_hooks.track_task(false),
        ));
        let accept = spawn_listener(
            listener,
            permits.clone(),
            incoming.clone(),
            #[cfg(test)]
            test_hooks.clone(),
        );
        let state = Mutex::new(ListenerState {
            accept: Some(accept),
            stopping: Vec::new(),
            generation: 0,
            closed: false,
        });
        tracing::debug!(%local, routes = count, "proxy listening");
        Ok(ConnectProxy {
            local,
            probe_key,
            loopback_allowed,
            router,
            #[cfg(test)]
            metrics,
            permits,
            incoming,
            supervisor,
            restart_lock: tokio::sync::Mutex::new(()),
            state,
            #[cfg(test)]
            test_hooks,
        })
    }

    /// The address clients connect to.
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Allow or refuse loopback destinations on subsequent requests.
    ///
    /// This is read once for each request, including requests on existing
    /// keep-alive connections. A request already being routed completes under
    /// its earlier value; live connections are not closed. The local listener
    /// probe remains available while loopback destinations are refused. The
    /// switch governs only requests made through this proxy.
    pub fn set_loopback_allowed(&self, allowed: bool) {
        self.loopback_allowed.store(allowed, Ordering::Release);
    }

    /// Check that a fresh TCP connection to this proxy's local address is
    /// answered by this proxy instance.
    ///
    /// Sends a fresh random challenge without application credentials and
    /// verifies a response authenticated with this instance's private key and
    /// the connection's endpoints. Returns true only for a complete valid
    /// response, and false for a received response that fails authentication
    /// or framing. The server sends a small, complete response.
    ///
    /// This checks acceptance and the local probe handler during the exchange;
    /// it does not check upstream routes or guarantee ownership of later
    /// connections. It does not restart the listener, change routing, or close
    /// existing connections.
    ///
    /// Returns [`io::ErrorKind::WouldBlock`] when no admission permit is free
    /// or another probe or restart is in progress, and the underlying error
    /// for transport failures. EOF before any response is
    /// [`io::ErrorKind::UnexpectedEof`]; random-source failure is
    /// [`io::ErrorKind::Other`].
    ///
    /// The caller must bound the whole future with a deadline. Saturation and
    /// deadline expiry are inconclusive and must not alone trigger a restart.
    /// Because the accept task holds one permit while waiting in `accept`,
    /// `WouldBlock` is conservative and can occur when no free permit remains
    /// even though the accept task still holds the last permit for one more
    /// connection. Cancelling the future drops its client socket and releases
    /// its operation lock.
    ///
    /// Caller rule: `Ok(true)` proves this proxy answered that exchange,
    /// though not later connections; `Ok(false)` means a peer on the address
    /// sent an unauthenticated or invalid response, so ownership is not proven
    /// and credentials must not be sent. [`io::ErrorKind::WouldBlock`] means
    /// no free admission permit is available (conservative, as the accept task
    /// may still hold the last one) or another probe or restart is in
    /// progress, which is not a dead listener and breaks any timeout streak. A
    /// caller deadline timeout is unknown because the accept task learns that
    /// its socket is gone only from an accept error, and then only retries the
    /// same socket, so an OS-reclaimed descriptor that never becomes readable
    /// leaves the task alive and idle, and a silent holder on the freed port
    /// looks like an idle listener; bound consecutive unknowns at three
    /// timeouts in a row, at least one second apart, with no `WouldBlock` in
    /// between, then call [`restart_listener`](Self::restart_listener)
    /// (treating [`io::ErrorKind::AddrInUse`] as the port being lost until a
    /// later call returns `Ok`). Other errors leave ownership unproven:
    /// transport errors (including [`io::ErrorKind::UnexpectedEof`]) indicate
    /// the listener did not complete the exchange and justify restarting, and
    /// an [`io::ErrorKind::Other`] random-source error does not imply a dead
    /// listener. Because [`restart_listener`](Self::restart_listener)
    /// returning `Ok` guarantees ownership only at the moment of return, prove
    /// ownership with `probe_listener` again before sending any request that
    /// carries a credential.
    pub async fn probe_listener(&self) -> io::Result<bool> {
        let _guard = self.restart_lock.try_lock().map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "a proxy probe or restart is in progress",
            )
        })?;
        if self.state.lock().closed {
            return Err(proxy_closed());
        }
        if self.permits.available_permits() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "proxy admission is unavailable",
            ));
        }
        self.probe_exchange(self.local).await
    }

    async fn probe_exchange(&self, addr: SocketAddr) -> io::Result<bool> {
        let nonce = probe_nonce(&SystemRandom::new())?;
        let mut stream = TcpStream::connect(addr).await?;
        let client = stream.local_addr()?;
        let request = format!(
            "GET {PROBE_PATH} HTTP/1.1\r\nHost: {}\r\nX-Chan-Proxy-Nonce: {}\r\nConnection: close\r\n\r\n",
            addr,
            hex_encode(&nonce)
        );
        debug_assert!(request.len() <= 256);
        stream.write_all(request.as_bytes()).await?;
        let mut response = [0u8; 513];
        let mut len = 0;
        loop {
            let count = stream.read(&mut response[len..]).await?;
            if count == 0 {
                if len == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "proxy probe returned no response",
                    ));
                }
                return Ok(probe_response_valid(
                    &response[..len],
                    &self.probe_key,
                    &nonce,
                    addr,
                    client,
                ));
            }
            len += count;
            if len == response.len() {
                return Ok(false);
            }
        }
    }

    /// Append `route` under `id`; the next connection to one of its
    /// destinations goes through it. An id already in the table is refused
    /// with `AlreadyExists`, and with `InvalidInput` a host entry whose
    /// name is not a DNS name or `*.` and one, or whose address lies
    /// outside the tunnel's AllowedIPs, so a mapped name can never take the
    /// direct path; a refusal leaves the table as it was.
    pub fn add_route(&self, id: &str, route: ProxyRoute) -> io::Result<()> {
        check_route(&route)?;
        let mut table = self.router.table.write();
        table.require_legacy()?;
        let routes = &mut table.routes;
        if routes.iter().any(|(held, _)| held == id) {
            return Err(held_id(id));
        }
        routes.push((id.to_owned(), route));
        tracing::debug!(id, routes = routes.len(), "proxy route added");
        Ok(())
    }

    /// Put `route` under `id`: in the place of the route held there, so
    /// its order among the routes stands, or at the end when the id is
    /// new. The route it replaces is dropped once the new one is in the
    /// table, so the next connection goes through the new tunnel while the
    /// connections the old one carries end only when its last handle does.
    /// A host map [`add_route`](Self::add_route) refuses is refused the
    /// same way, and the table is left as it was.
    pub fn replace_route(&self, id: &str, route: ProxyRoute) -> io::Result<()> {
        check_route(&route)?;
        let replaced = {
            let mut table = self.router.table.write();
            table.require_legacy()?;
            let routes = &mut table.routes;
            let replaced = match routes.iter_mut().find(|(held, _)| held == id) {
                Some((_, held)) => Some(std::mem::replace(held, route)),
                None => {
                    routes.push((id.to_owned(), route));
                    None
                }
            };
            tracing::debug!(
                id,
                replaced = replaced.is_some(),
                routes = routes.len(),
                "proxy route set"
            );
            replaced
        };
        // A tunnel's last handle stops its driver; that work stays outside
        // the table's lock.
        drop(replaced);
        Ok(())
    }

    /// Remove the route under `id`, so its destinations are connected
    /// directly from the next connection on; `false` when no route has
    /// that id, or when protected routing is enabled. Connections open through
    /// it end with its tunnel.
    pub fn remove_route(&self, id: &str) -> bool {
        let removed = {
            let mut table = self.router.table.write();
            if table.protected.is_some() {
                return false;
            }
            let routes = &mut table.routes;
            let removed = routes
                .iter()
                .position(|(held, _)| held == id)
                .map(|index| routes.remove(index));
            tracing::debug!(
                id,
                removed = removed.is_some(),
                routes = routes.len(),
                "proxy route removed"
            );
            removed
        };
        let found = removed.is_some();
        drop(removed);
        found
    }

    /// Replace the complete routing table in the supplied order. All ids
    /// and host maps are validated before publication; a refusal leaves
    /// the old table intact. Retained tunnel handles keep their sessions
    /// and streams, while removed tunnels end after their last handle is
    /// dropped. An owner of several related routes can therefore reorder
    /// or reconcile them without exposing a partially updated table.
    pub fn replace_routes(&self, routes: Vec<(String, ProxyRoute)>) -> io::Result<()> {
        let mut ids = std::collections::HashSet::new();
        for (id, route) in &routes {
            check_route(route)?;
            if !ids.insert(id) {
                return Err(held_id(id));
            }
        }
        let previous = {
            let mut table = self.router.table.write();
            table.require_legacy()?;
            std::mem::replace(&mut table.routes, routes)
        };
        drop(previous);
        Ok(())
    }

    /// Atomically publish routes and destinations that cannot fall back directly.
    ///
    /// A live mapped route takes precedence over protected host patterns. Other
    /// protected names are refused before DNS; resolved protected addresses are
    /// refused unless a live route carries them. The caller retains protection
    /// for failed and removed ingresses in each complete replacement set.
    ///
    /// An unchanged id, tunnel instance and host map keeps its streams. Removing
    /// or replacing a route stops its tunnel even if another handle exists; a
    /// changed id or map must therefore use a fresh tunnel. Already direct
    /// connections newly covered by either routes or protection are cancelled.
    /// Await the returned retirement before treating their teardown as complete.
    ///
    /// Invalid input leaves policy and connections unchanged. After the first
    /// successful call, legacy route mutations refuse without changing policy.
    /// Hold the proxy in an `Arc` so the owned retirement can keep it alive.
    pub fn replace_protected_routes(
        self: &Arc<Self>,
        routes: Vec<(String, ProxyRoute)>,
        protected: ProtectedDestinations,
    ) -> io::Result<Retirement> {
        protected.validate()?;
        let mut ids = std::collections::HashSet::new();
        for (id, route) in &routes {
            check_route(route)?;
            if !ids.insert(id) {
                return Err(held_id(id));
            }
        }
        let (previous, tunnels, connections) = {
            let mut table = self.router.table.write();
            let mut tunnels = Vec::new();
            for (id, previous) in &table.routes {
                let kept = routes.iter().any(|(next_id, next)| {
                    id == next_id
                        && previous.tunnel.same_instance(&next.tunnel)
                        && previous.hosts == next.hosts
                });
                if !kept {
                    if routes
                        .iter()
                        .any(|(_, next)| previous.tunnel.same_instance(&next.tunnel))
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "a changed protected route requires a fresh tunnel",
                        ));
                    }
                    if !tunnels
                        .iter()
                        .any(|held: &Tunnel| held.same_instance(&previous.tunnel))
                    {
                        tunnels.push(previous.tunnel.clone());
                    }
                }
            }
            let previous = std::mem::replace(&mut table.routes, routes);
            table.protected = Some(protected);
            let direct: Vec<_> = table.direct.iter().filter_map(Weak::upgrade).collect();
            table.direct.retain(|entry| entry.strong_count() != 0);
            let mut connections = Vec::new();
            for attempt in direct {
                if !table.permits_direct(&attempt.host, &attempt.addresses.lock()) {
                    attempt.connection.cancel.send_replace(true);
                    connections.push(attempt.connection.ended.clone());
                }
            }
            (previous, tunnels, connections)
        };
        for tunnel in &tunnels {
            tunnel.shut_down();
        }
        drop(previous);
        Ok(Retirement {
            _proxy: self.clone(),
            tunnels,
            connections,
        })
    }

    /// How many routes the table holds.
    pub fn routes(&self) -> usize {
        self.router.table.read().routes.len()
    }

    /// Close the current loopback listener task and bind the same local
    /// address again.
    ///
    /// Must be polled on the same tokio runtime that bound the proxy: the
    /// replacement listener binds on the current reactor and spawns its
    /// accept task on the runtime polling the call.
    ///
    /// Returning `Ok(addr)` guarantees that `addr` (equal to
    /// [`local_addr`](Self::local_addr)) is bound and listening, so callers
    /// can connect immediately. Live connections accepted before the
    /// restart remain open until they end or the proxy is dropped, and the
    /// routing table and any protected destinations are never modified; a
    /// restart never opens a direct route. Closing the old listener resets
    /// connections that finished their TCP handshake and had not yet been
    /// accepted. Rebinding beside live accepted connections is proven on
    /// Linux by the crate's tests, rests on the same `SO_REUSEADDR` rule on
    /// macOS and iOS (`mio` 1.2.0), and is not established on Windows.
    ///
    /// Every failure returns an [`io::Error`]: [`io::ErrorKind::AddrInUse`]
    /// when another socket holds the address (another listener or a socket
    /// bound to it without `SO_REUSEADDR`, which can last a connection's
    /// lifetime plus its `TIME_WAIT`), [`io::ErrorKind::ConnectionAborted`]
    /// once the proxy has shut down, or the underlying bind error. After any
    /// `Err` there is no listener at all, even where the old one was healthy;
    /// the router and live connections remain intact and the same call may be
    /// repeated. Dropping an in-flight call can leave the proxy with no
    /// listener until the next call completes. Concurrent calls are serialized
    /// and may share one successful restart result.
    ///
    /// A live accept task does not mean the bound address still belongs to
    /// this proxy. Because the accept task learns that its socket is gone only
    /// from an accept error, and then only retries the same socket, a
    /// descriptor the OS reclaimed that never becomes readable leaves the task
    /// alive and idle, and a silent holder on the freed port looks like an
    /// idle listener. A caller that treats a timeout as unknown needs a bound
    /// on consecutive unknowns before calling `restart_listener`: three
    /// timeouts in a row, at least one second apart, with no `WouldBlock` in
    /// between (a full or busy proxy may not answer and is not a dead
    /// listener); then restart. Treat `AddrInUse` as the port being lost until
    /// a later call returns `Ok`. Because `Ok` guarantees ownership only at
    /// the moment of return, prove ownership of the address again before any
    /// request that carries a credential.
    pub async fn restart_listener(&self) -> io::Result<SocketAddr> {
        let entry_gen = {
            let state = self.state.lock();
            if state.closed {
                return Err(proxy_closed());
            }
            state.generation
        };

        #[cfg(test)]
        let waiter = self.test_hooks.enter_restart_waiter();
        let _guard = self.restart_lock.lock().await;
        #[cfg(test)]
        drop(waiter);

        let to_stop = {
            let mut state = self.state.lock();
            if state.closed {
                return Err(proxy_closed());
            }
            // Coalesce only when a replacement listener is currently installed.
            // A caller preempted after reading `entry_gen` could otherwise see
            // a higher generation from a completed restart whose listener was
            // later cleared by a failed or cancelled restart, and return `Ok`
            // with no listener running.
            if state.generation > entry_gen && state.accept.is_some() {
                return Ok(self.local);
            }
            let mut handles = std::mem::take(&mut state.stopping);
            if let Some(handle) = state.accept.take() {
                handle.abort();
                handles.push(handle);
            }
            handles
        };

        let mut stopping = StoppingGuard {
            state: &self.state,
            handles: to_stop,
        };
        // Await via `last_mut` before `pop` so dropping this future mid-await
        // leaves the unfinished handle in `stopping.handles`, where
        // `StoppingGuard::drop` returns it to `state.stopping` for the next
        // restart to finish awaiting before rebinding.
        while let Some(handle) = stopping.handles.last_mut() {
            if let Err(error) = handle.await {
                if error.is_panic() {
                    tracing::debug!(local = %self.local, %error, "proxy listener task panicked");
                }
            }
            stopping.handles.pop();
        }
        drop(stopping);

        #[cfg(test)]
        self.test_hooks.maybe_pause_before_bind().await;

        if self.state.lock().closed {
            return Err(proxy_closed());
        }

        tracing::debug!(local = %self.local, "restarting proxy listener");
        #[cfg(test)]
        self.test_hooks.note_bind_attempt();
        let listener = match TcpListener::bind(self.local).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(local = %self.local, %error, "proxy listener restart failed");
                return Err(error);
            }
        };

        {
            let mut state = self.state.lock();
            // Re-check under the state lock after binding so a shutdown racing
            // `TcpListener::bind` cannot leave a newly spawned listener task
            // behind after `close` has already run.
            if state.closed {
                drop(listener);
                return Err(proxy_closed());
            }
            let accept = spawn_listener(
                listener,
                self.permits.clone(),
                self.incoming.clone(),
                #[cfg(test)]
                self.test_hooks.clone(),
            );
            state.accept = Some(accept);
            state.generation += 1;
        }
        tracing::debug!(local = %self.local, "proxy listener restarted");
        Ok(self.local)
    }

    fn close(&self) {
        let (accept, stopping) = {
            let mut state = self.state.lock();
            state.closed = true;
            (state.accept.take(), std::mem::take(&mut state.stopping))
        };
        if let Some(handle) = accept {
            handle.abort();
        }
        for handle in stopping {
            handle.abort();
        }
        self.permits.close();
        self.supervisor.abort();
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SocketKeepaliveSnapshot {
    enabled: bool,
    #[cfg(not(windows))]
    time: Duration,
    #[cfg(not(windows))]
    interval: Duration,
    retries: u32,
}

#[cfg(test)]
impl SocketKeepaliveSnapshot {
    fn read_from(stream: &TcpStream) -> io::Result<Self> {
        let sock = socket2::SockRef::from(stream);
        Ok(Self {
            enabled: sock.keepalive()?,
            #[cfg(not(windows))]
            time: sock.tcp_keepalive_time()?,
            #[cfg(not(windows))]
            interval: sock.tcp_keepalive_interval()?,
            retries: sock.tcp_keepalive_retries()?,
        })
    }
}

#[cfg(test)]
#[derive(Clone)]
enum TestResolution {
    Addresses(Vec<IpAddr>),
    Error(io::ErrorKind),
    Pending,
}

#[cfg(test)]
struct TestHooks {
    current_kill: Mutex<Option<oneshot::Sender<()>>>,
    before_bind_pause: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    before_accept_pause: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    after_policy_pause: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    before_resolved_pause: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    accept_errors: watch::Sender<usize>,
    accept_entries: watch::Sender<usize>,
    accepted_count: AtomicUsize,
    bind_attempts: AtomicUsize,
    restart_waiters: watch::Sender<usize>,
    active_listeners: watch::Sender<usize>,
    live_tasks: watch::Sender<usize>,
    accepted_keepalives: Mutex<Vec<SocketKeepaliveSnapshot>>,
    direct_keepalives: Mutex<Vec<SocketKeepaliveSnapshot>>,
    tunnel_keepalives: Mutex<Vec<(Option<Duration>, Option<Duration>)>>,
    lookups: Mutex<Vec<String>>,
    connect_timeout: Mutex<Option<Duration>>,
    session_timeout: Mutex<Option<Duration>>,
    next_client_write: Mutex<Option<NextClientWrite>>,
}

#[cfg(test)]
enum NextClientWrite {
    Pause(oneshot::Sender<()>, oneshot::Receiver<()>),
    Fail(io::ErrorKind),
}

#[cfg(test)]
struct TestClientStream {
    inner: TcpStream,
    hooks: Arc<TestHooks>,
    pending_release: Option<oneshot::Receiver<()>>,
}

#[cfg(test)]
impl AsyncRead for TestClientStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

#[cfg(test)]
impl AsyncWrite for TestClientStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if let Some(release) = this.pending_release.as_mut() {
            if Pin::new(release).poll(cx).is_pending() {
                return Poll::Pending;
            }
            this.pending_release = None;
        }
        if let Some(action) = this.hooks.next_client_write.lock().take() {
            match action {
                NextClientWrite::Fail(kind) => {
                    return Poll::Ready(Err(io::Error::new(kind, "injected client write failure")));
                }
                NextClientWrite::Pause(entered, mut release) => {
                    let _ = entered.send(());
                    if Pin::new(&mut release).poll(cx).is_pending() {
                        this.pending_release = Some(release);
                        return Poll::Pending;
                    }
                }
            }
        }
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
impl TestHooks {
    fn new() -> Self {
        Self {
            current_kill: Mutex::new(None),
            before_bind_pause: Mutex::new(None),
            before_accept_pause: Mutex::new(None),
            after_policy_pause: Mutex::new(None),
            before_resolved_pause: Mutex::new(None),
            accept_errors: watch::channel(0).0,
            accept_entries: watch::channel(0).0,
            accepted_count: AtomicUsize::new(0),
            bind_attempts: AtomicUsize::new(0),
            restart_waiters: watch::channel(0).0,
            active_listeners: watch::channel(0).0,
            live_tasks: watch::channel(0).0,
            accepted_keepalives: Mutex::new(Vec::new()),
            direct_keepalives: Mutex::new(Vec::new()),
            tunnel_keepalives: Mutex::new(Vec::new()),
            lookups: Mutex::new(Vec::new()),
            connect_timeout: Mutex::new(None),
            session_timeout: Mutex::new(None),
            next_client_write: Mutex::new(None),
        }
    }

    fn install_kill(&self) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        *self.current_kill.lock() = Some(tx);
        rx
    }

    fn track_task(self: &Arc<Self>, is_listener: bool) -> TaskGuard {
        self.live_tasks.send_modify(|n| *n += 1);
        if is_listener {
            self.active_listeners.send_modify(|n| *n += 1);
        }
        TaskGuard {
            hooks: Arc::clone(self),
            is_listener,
        }
    }

    fn enter_restart_waiter(self: &Arc<Self>) -> WaiterGuard {
        self.restart_waiters.send_modify(|n| *n += 1);
        WaiterGuard {
            hooks: Arc::clone(self),
        }
    }

    async fn maybe_pause_before_bind(&self) {
        let pause = self.before_bind_pause.lock().take();
        if let Some((entered, release)) = pause {
            let _ = entered.send(());
            let _ = release.await;
        }
    }

    async fn maybe_pause_before_accept(&self) {
        let pause = self.before_accept_pause.lock().take();
        if let Some((entered, release)) = pause {
            let _ = entered.send(());
            let _ = release.await;
        }
    }

    async fn maybe_pause_after_policy(&self) {
        let pause = self.after_policy_pause.lock().take();
        if let Some((entered, release)) = pause {
            let _ = entered.send(());
            let _ = release.await;
        }
    }

    async fn maybe_pause_before_resolved(&self) {
        let pause = self.before_resolved_pause.lock().take();
        if let Some((entered, release)) = pause {
            let _ = entered.send(());
            let _ = release.await;
        }
    }

    fn record_lookup(&self, name: &str) {
        self.lookups.lock().push(name.to_owned());
    }

    fn note_bind_attempt(&self) {
        self.bind_attempts.fetch_add(1, Ordering::SeqCst);
    }

    fn note_entering_accept(&self) {
        self.accept_entries.send_modify(|n| *n += 1);
    }

    fn note_accepted(&self) {
        self.accepted_count.fetch_add(1, Ordering::SeqCst);
    }

    fn note_accept_error(&self) {
        self.accept_errors.send_modify(|n| *n += 1);
    }

    fn record_accepted_keepalive(&self, stream: &TcpStream) {
        if let Ok(snapshot) = SocketKeepaliveSnapshot::read_from(stream) {
            self.accepted_keepalives.lock().push(snapshot);
        }
    }

    fn record_direct_keepalive(&self, stream: &TcpStream) {
        if let Ok(snapshot) = SocketKeepaliveSnapshot::read_from(stream) {
            self.direct_keepalives.lock().push(snapshot);
        }
    }

    fn record_tunnel_keepalive(&self, stream: &crate::Stream) {
        self.tunnel_keepalives
            .lock()
            .push(stream.keepalive_for_test());
    }

    fn connect_timeout(&self) -> Duration {
        self.connect_timeout.lock().unwrap_or(CONNECT_TIMEOUT)
    }

    fn session_timeout(&self) -> Duration {
        self.session_timeout.lock().unwrap_or(SESSION_TIMEOUT)
    }
}

#[cfg(test)]
struct TaskGuard {
    hooks: Arc<TestHooks>,
    is_listener: bool,
}

#[cfg(test)]
impl Drop for TaskGuard {
    fn drop(&mut self) {
        if self.is_listener {
            self.hooks.active_listeners.send_modify(|n| *n -= 1);
        }
        self.hooks.live_tasks.send_modify(|n| *n -= 1);
    }
}

#[cfg(test)]
struct WaiterGuard {
    hooks: Arc<TestHooks>,
}

#[cfg(test)]
impl Drop for WaiterGuard {
    fn drop(&mut self) {
        self.hooks.restart_waiters.send_modify(|n| *n -= 1);
    }
}

fn proxy_closed() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "the proxy has shut down")
}

fn probe_rng_error(_: ring::error::Unspecified) -> io::Error {
    io::Error::other("proxy probe random source failed")
}

fn probe_key(rng: &dyn SecureRandom) -> io::Result<hmac::Key> {
    probe_key_with(|bytes| rng.fill(bytes))
}

fn probe_key_with(
    fill: impl FnOnce(&mut [u8]) -> Result<(), ring::error::Unspecified>,
) -> io::Result<hmac::Key> {
    let mut bytes = [0; 32];
    fill(&mut bytes).map_err(probe_rng_error)?;
    Ok(hmac::Key::new(hmac::HMAC_SHA256, &bytes))
}

fn probe_nonce(rng: &dyn SecureRandom) -> io::Result<[u8; 32]> {
    probe_nonce_with(|bytes| rng.fill(bytes))
}

fn probe_nonce_with(
    fill: impl FnOnce(&mut [u8]) -> Result<(), ring::error::Unspecified>,
) -> io::Result<[u8; 32]> {
    let mut nonce = [0; 32];
    fill(&mut nonce).map_err(probe_rng_error)?;
    Ok(nonce)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 15) as usize] as char);
    }
    encoded
}

fn hex_decode_32(value: &[u8]) -> Option<[u8; 32]> {
    if value.len() != 64 {
        return None;
    }
    let mut decoded = [0; 32];
    for (index, pair) in value.chunks_exact(2).enumerate() {
        fn digit(byte: u8) -> Option<u8> {
            match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                _ => None,
            }
        }
        decoded[index] = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(decoded)
}

fn probe_endpoint(addr: SocketAddr) -> [u8; 19] {
    let mut encoded = [0; 19];
    match addr.ip() {
        IpAddr::V4(ip) => {
            encoded[0] = 4;
            encoded[1..5].copy_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            encoded[0] = 6;
            encoded[1..17].copy_from_slice(&ip.octets());
        }
    }
    encoded[17..19].copy_from_slice(&addr.port().to_be_bytes());
    encoded
}

fn probe_transcript(nonce: &[u8; 32], server: SocketAddr, client: SocketAddr) -> [u8; 90] {
    let mut input = [0; 90];
    input[..20].copy_from_slice(PROBE_DOMAIN);
    input[20..52].copy_from_slice(nonce);
    input[52..71].copy_from_slice(&probe_endpoint(server));
    input[71..90].copy_from_slice(&probe_endpoint(client));
    input
}

fn probe_response_valid(
    bytes: &[u8],
    key: &hmac::Key,
    nonce: &[u8; 32],
    server: SocketAddr,
    client: SocketAddr,
) -> bool {
    if bytes.len() > 512 || !bytes.ends_with(b"\r\n\r\n") || !bytes.is_ascii() {
        return false;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut lines = text[..text.len() - 4].split("\r\n");
    let Some(status) = lines.next() else {
        return false;
    };
    if !status.starts_with("HTTP/1.1 200 ")
        || !status[13..].bytes().all(|b| (b' '..=b'~').contains(&b))
    {
        return false;
    }
    let mut names = Vec::new();
    let mut length = false;
    let mut close = false;
    let mut mac = None;
    for line in lines {
        if line.is_empty() || line.bytes().any(|b| b == b'\r' || b == b'\n') {
            return false;
        }
        let Some((name, value)) = line.split_once(':') else {
            return false;
        };
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            return false;
        };
        if names.contains(&name) {
            return false;
        }
        names.push(name.clone());
        let value = value.trim_matches([' ', '\t']);
        if value.bytes().any(|b| !(b' '..=b'~').contains(&b)) {
            return false;
        }
        if name == header::CONTENT_LENGTH {
            if value != "0" {
                return false;
            }
            length = true;
        } else if name == header::CONNECTION {
            if !value.eq_ignore_ascii_case("close") {
                return false;
            }
            close = true;
        } else if name == PROBE_MAC_HEADER {
            mac = hex_decode_32(value.as_bytes());
            if mac.is_none() {
                return false;
            }
        } else if name == header::TRANSFER_ENCODING
            || name == header::SET_COOKIE
            || name == header::LOCATION
        {
            return false;
        }
    }
    if !length || !close {
        return false;
    }
    let Some(mac) = mac else {
        return false;
    };
    hmac::verify(key, &probe_transcript(nonce, server, client), &mac).is_ok()
}

fn held_id(id: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("the proxy already has a route with the id {id:?}"),
    )
}

impl Drop for ConnectProxy {
    fn drop(&mut self) {
        self.close();
    }
}

impl fmt::Debug for ConnectProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectProxy")
            .field("local", &self.local)
            .field("routes", &self.routes())
            .finish()
    }
}

/// Policy and direct registrations share one lock so publication cannot miss
/// a direct dial that has already selected its destination.
struct Router {
    table: RwLock<Routing>,
    #[cfg(test)]
    hooks: Arc<TestHooks>,
    #[cfg(test)]
    test_resolver: RwLock<HashMap<String, TestResolution>>,
}

struct Routing {
    routes: Vec<(String, ProxyRoute)>,
    protected: Option<ProtectedDestinations>,
    direct: Vec<Weak<DirectAttempt>>,
    bypass_loopback: bool,
}

impl Routing {
    fn bypasses_loopback(&self, host: &Host) -> bool {
        self.bypass_loopback
            && match host {
                Host::Name(name) => name.eq_ignore_ascii_case("localhost"),
                Host::Ip(ip) => {
                    *ip == IpAddr::V4(Ipv4Addr::LOCALHOST) || *ip == IpAddr::V6(Ipv6Addr::LOCALHOST)
                }
            }
    }

    fn require_legacy(&self) -> io::Result<()> {
        if self.protected.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "use replace_protected_routes on a protected proxy",
            ));
        }
        Ok(())
    }

    fn mapped(&self, host: &Host) -> Option<(Tunnel, Vec<IpAddr>)> {
        let Host::Name(name) = host else { return None };
        let name = name.strip_suffix('.').unwrap_or(name);
        if !is_dns_name(name) {
            return None;
        }
        self.routes.iter().find_map(|(_, route)| {
            route
                .hosts
                .iter()
                .find(|host| host.matches(name))
                .map(|host| (route.tunnel.clone(), host.addresses.clone()))
        })
    }

    fn tunnel_for(&self, ip: IpAddr) -> Option<(Tunnel, IpAddr)> {
        // Exact matches retain the table's existing family and route priority.
        let exact = self
            .routes
            .iter()
            .map(|(_, route)| &route.tunnel)
            .find(|tunnel| tunnel.allowed_ips().iter().any(|cidr| cidr.contains(ip)));
        if let Some(tunnel) = exact {
            return Some((tunnel.clone(), ip));
        }
        self.protected.as_ref()?;
        self.routes.iter().find_map(|(_, route)| {
            route
                .tunnel
                .allowed_ips()
                .iter()
                .find_map(|network| admitted_alias(network, ip))
                .map(|address| (route.tunnel.clone(), address))
        })
    }

    fn protects_host(&self, host: &Host) -> bool {
        self.protected
            .as_ref()
            .is_some_and(|protected| protected.host(host))
    }

    fn protects_address(&self, address: IpAddr) -> bool {
        self.protected
            .as_ref()
            .is_some_and(|protected| protected.address(address))
    }

    fn permits_direct(&self, host: &Host, addresses: &[SocketAddr]) -> bool {
        if self.bypasses_loopback(host) {
            return true;
        }
        self.mapped(host).is_none()
            && !self.protects_host(host)
            && !addresses.iter().any(|address| {
                self.tunnel_for(address.ip()).is_some() || self.protects_address(address.ip())
            })
    }
}

/// Only potentially direct operations are registered. A weak entry disappears
/// when its resolution, dial or upstream stream ends, including cancellation.
struct DirectAttempt {
    host: Host,
    addresses: Mutex<Vec<SocketAddr>>,
    connection: Arc<ConnectionControl>,
}

struct ConnectionControl {
    cancel: watch::Sender<bool>,
    ended: watch::Receiver<()>,
}

impl ConnectionControl {
    fn cancelled(&self) -> bool {
        *self.cancel.borrow()
    }
}

async fn cancelled(receiver: &mut watch::Receiver<bool>) {
    while !*receiver.borrow_and_update() {
        if receiver.changed().await.is_err() {
            break;
        }
    }
}

#[cfg(not(test))]
struct ListenerRun {
    listener: TcpListener,
    permits: Arc<Semaphore>,
    incoming: mpsc::UnboundedSender<Accepted>,
}

#[cfg(not(test))]
impl ListenerRun {
    async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
        self.listener.accept().await
    }
}

#[cfg(test)]
struct ListenerRun {
    listener: Option<TcpListener>,
    permits: Arc<Semaphore>,
    incoming: mpsc::UnboundedSender<Accepted>,
    hooks: Arc<TestHooks>,
    kill: Option<oneshot::Receiver<()>>,
    // Dropped last so the OS socket closes before any test observes the task stopped.
    _task: TaskGuard,
}

#[cfg(test)]
impl ListenerRun {
    async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
        self.hooks.maybe_pause_before_accept().await;
        let Some(listener) = self.listener.as_ref() else {
            return Err(io::Error::other("injected defunct proxy listener"));
        };
        match self.kill.as_mut() {
            Some(kill) => tokio::select! {
                biased;
                signal = kill => {
                    self.kill = None;
                    if signal.is_ok() {
                        self.listener = None;
                        Err(io::Error::other("injected defunct proxy listener"))
                    } else {
                        self.listener
                            .as_ref()
                            .expect("listener still alive")
                            .accept()
                            .await
                    }
                }
                accepted = listener.accept() => accepted,
            },
            None => listener.accept().await,
        }
    }
}

fn spawn_listener(
    listener: TcpListener,
    permits: Arc<Semaphore>,
    incoming: mpsc::UnboundedSender<Accepted>,
    #[cfg(test)] hooks: Arc<TestHooks>,
) -> JoinHandle<()> {
    #[cfg(not(test))]
    let run = ListenerRun {
        listener,
        permits,
        incoming,
    };
    #[cfg(test)]
    let run = {
        let kill = hooks.install_kill();
        let task = hooks.track_task(true);
        ListenerRun {
            listener: Some(listener),
            permits,
            incoming,
            hooks,
            kill: Some(kill),
            _task: task,
        }
    };
    tokio::spawn(accept_loop(run))
}

async fn accept_loop(mut run: ListenerRun) {
    loop {
        // Acquire a connection permit before accepting so overflow stays in
        // the kernel listen backlog when all MAX_CONNECTIONS slots are full.
        let Ok(permit) = run.permits.clone().acquire_owned().await else {
            break;
        };
        #[cfg(test)]
        run.hooks.note_entering_accept();
        match run.accept().await {
            Ok((socket, peer)) => {
                #[cfg(test)]
                run.hooks.note_accepted();
                if run
                    .incoming
                    .send(Accepted {
                        socket,
                        peer,
                        permit,
                    })
                    .is_err()
                {
                    break;
                }
            }
            Err(e) => {
                drop(permit);
                tracing::debug!(error = %e, "proxy accept failed");
                #[cfg(test)]
                run.hooks.note_accept_error();
                tokio::time::sleep(ACCEPT_BACKOFF).await;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RouteKind {
    Mapped,
    Address,
    Direct,
    Loopback,
    Protected,
    None,
}

impl RouteKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Mapped => "mapped",
            Self::Address => "address",
            Self::Direct => "direct",
            Self::Loopback => "loopback",
            Self::Protected => "protected",
            Self::None => "none",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
enum Stage {
    Policy = 0,
    Resolve,
    SessionWait,
    SynReset,
    TunnelClosed,
    Dial,
    Deadline,
    Head,
    Local,
}

impl Stage {
    const COUNT: usize = 9;

    fn as_str(self) -> &'static str {
        match self {
            Self::Policy => "policy",
            Self::Resolve => "resolve",
            Self::SessionWait => "session-wait",
            Self::SynReset => "syn-reset",
            Self::TunnelClosed => "tunnel-closed",
            Self::Dial => "dial",
            Self::Deadline => "deadline",
            Self::Head => "head",
            Self::Local => "local",
        }
    }
}

#[derive(Clone, Copy)]
enum WarnOutcome {
    Failed(StatusCode),
    Dropped,
}

/// Formats only an `io::ErrorKind` variant name (or `"none"`), so error
/// `Display` strings that can carry addresses or host names cannot reach logs.
struct ErrorKindLabel(Option<io::ErrorKind>);

impl fmt::Display for ErrorKindLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(kind) => fmt::Debug::fmt(&kind, f),
            None => f.write_str("none"),
        }
    }
}

fn sample_local_handshake(tunnel: Option<&Tunnel>) -> &'static str {
    match tunnel.map(|t| t.status().handshake) {
        Some(crate::HandshakeState::Live(_)) => "live",
        Some(crate::HandshakeState::Lost(_)) => "lost",
        Some(crate::HandshakeState::Never) => "never",
        None => "not_sampled",
    }
}

fn hyper_io_error_kind(error: &hyper::Error) -> Option<io::ErrorKind> {
    let mut source = std::error::Error::source(error);
    while let Some(err) = source {
        if let Some(io_err) = err.downcast_ref::<io::Error>() {
            return Some(io_err.kind());
        }
        source = err.source();
    }
    None
}

fn elapsed_millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Lock-free two-atomic rate limiter: allows at most [`WARN_RATE_LIMIT_BURST`]
/// warn events per [`WARN_RATE_LIMIT_WINDOW_MS`] window anchored at the first
/// event of each window, counting suppressed events for the next allowed line.
struct WarnRateLimiter {
    /// Packed `(window_start_ms << 8) | emitted_in_window`. A count of 0 marks
    /// the initial empty state before any warn event has been emitted.
    window_state: AtomicU64,
    /// Suppressed warn events waiting to be reported on the next allowed line.
    suppressed: AtomicU64,
}

impl WarnRateLimiter {
    fn new() -> Self {
        Self {
            window_state: AtomicU64::new(0),
            suppressed: AtomicU64::new(0),
        }
    }

    fn try_acquire(&self, now_ms: u64) -> Option<u64> {
        const MAX_MS: u64 = (1u64 << 56) - 1;
        let now_ms = now_ms.min(MAX_MS);
        let mut current = self.window_state.load(Ordering::Relaxed);
        loop {
            let cur_start = current >> 8;
            let cur_count = current & 0xff;
            let next = if cur_count == 0
                || now_ms.saturating_sub(cur_start) >= WARN_RATE_LIMIT_WINDOW_MS
            {
                (now_ms << 8) | 1
            } else if cur_count < WARN_RATE_LIMIT_BURST {
                (cur_start << 8) | (cur_count + 1)
            } else {
                self.suppressed.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            match self.window_state.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(self.suppressed.swap(0, Ordering::AcqRel)),
                Err(observed) => current = observed,
            }
        }
    }
}

fn next_seq() -> u64 {
    let mut bytes = [0u8; 8];
    let _ = SystemRandom::new().fill(&mut bytes);
    u64::from_le_bytes(bytes)
}

struct ProxyMetrics {
    started: Instant,
    active_connections: AtomicUsize,
    warn_limiter: WarnRateLimiter,
    ok: AtomicU64,
    max_ok_ms: AtomicU64,
    stages: [AtomicU64; Stage::COUNT],
    dropped: AtomicU64,
    summary_suppressed: AtomicU64,
    #[cfg(test)]
    rate_limit_offset_ms: AtomicU64,
    #[cfg(test)]
    summary_ticks: AtomicU64,
    #[cfg(test)]
    connections_finished: AtomicU64,
}

impl ProxyMetrics {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            active_connections: AtomicUsize::new(0),
            warn_limiter: WarnRateLimiter::new(),
            ok: AtomicU64::new(0),
            max_ok_ms: AtomicU64::new(0),
            stages: std::array::from_fn(|_| AtomicU64::new(0)),
            dropped: AtomicU64::new(0),
            summary_suppressed: AtomicU64::new(0),
            #[cfg(test)]
            rate_limit_offset_ms: AtomicU64::new(0),
            #[cfg(test)]
            summary_ticks: AtomicU64::new(0),
            #[cfg(test)]
            connections_finished: AtomicU64::new(0),
        }
    }

    fn track_connection(self: &Arc<Self>) -> ActiveConnectionGuard {
        self.active_connections.fetch_add(1, Ordering::Relaxed);
        ActiveConnectionGuard {
            metrics: Arc::clone(self),
        }
    }

    fn active_connections(&self) -> usize {
        self.active_connections.load(Ordering::Relaxed)
    }

    fn now_ms(&self) -> u64 {
        let base = elapsed_millis(self.started);
        #[cfg(test)]
        {
            base.saturating_add(self.rate_limit_offset_ms.load(Ordering::Relaxed))
        }
        #[cfg(not(test))]
        {
            base
        }
    }

    fn record_open_succeeded(
        &self,
        seq: u64,
        attempt: &OpenAttempt,
        status: StatusCode,
        elapsed_ms: u64,
    ) {
        if status.is_success() {
            self.max_ok_ms.fetch_max(elapsed_ms, Ordering::Relaxed);
        }
        // Release pairs with Acquire in `emit_summary_if_active` so any `ok`
        // increment observed by a summary already published its `max_ok_ms`.
        self.ok.fetch_add(1, Ordering::Release);
        if tracing::enabled!(target: "chan_wireguard::proxy", tracing::Level::DEBUG) {
            let local_handshake = sample_local_handshake(attempt.tunnel.as_ref());
            let active_connections = self.active_connections();
            tracing::debug!(
                target: "chan_wireguard::proxy",
                seq,
                route = attempt.route.as_str(),
                status = status.as_u16(),
                elapsed_ms,
                local_handshake,
                active_connections,
                "proxy open succeeded"
            );
        }
    }

    fn record_warn(
        &self,
        outcome: WarnOutcome,
        seq: u64,
        attempt: &OpenAttempt,
        error: Option<io::ErrorKind>,
        elapsed_ms: u64,
    ) {
        let (status, message) = match outcome {
            WarnOutcome::Failed(status) => {
                self.stages[attempt.stage as usize].fetch_add(1, Ordering::Relaxed);
                (status.as_u16(), "proxy open failed")
            }
            WarnOutcome::Dropped => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                (0u16, "proxy request ended before an answer")
            }
        };
        let Some(suppressed) = self.warn_limiter.try_acquire(self.now_ms()) else {
            self.summary_suppressed.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let local_handshake = sample_local_handshake(attempt.tunnel.as_ref());
        let active_connections = self.active_connections();
        tracing::warn!(
            target: "chan_wireguard::proxy",
            seq,
            route = attempt.route.as_str(),
            stage = attempt.stage.as_str(),
            status,
            error = %ErrorKindLabel(error),
            elapsed_ms,
            local_handshake,
            active_connections,
            suppressed = (suppressed > 0).then_some(suppressed),
            "{message}"
        );
    }

    fn emit_summary_if_active(&self) {
        #[cfg(test)]
        self.summary_ticks.fetch_add(1, Ordering::Release);
        let ok = self.ok.swap(0, Ordering::Acquire);
        let max_ok_ms = if ok > 0 {
            self.max_ok_ms.swap(0, Ordering::Relaxed)
        } else {
            0
        };
        let stages = std::array::from_fn::<u64, { Stage::COUNT }, _>(|i| {
            self.stages[i].swap(0, Ordering::Relaxed)
        });
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        let suppressed = self.summary_suppressed.swap(0, Ordering::Relaxed);
        if ok == 0 && dropped == 0 && suppressed == 0 && stages.iter().all(|&n| n == 0) {
            return;
        }
        let active_connections = self.active_connections();
        tracing::info!(
            target: "chan_wireguard::proxy",
            ok,
            policy = stages[Stage::Policy as usize],
            resolve = stages[Stage::Resolve as usize],
            session_wait = stages[Stage::SessionWait as usize],
            syn_reset = stages[Stage::SynReset as usize],
            tunnel_closed = stages[Stage::TunnelClosed as usize],
            dial = stages[Stage::Dial as usize],
            deadline = stages[Stage::Deadline as usize],
            head = stages[Stage::Head as usize],
            local = stages[Stage::Local as usize],
            dropped,
            suppressed,
            active_connections,
            max_ok_ms,
            "proxy opens in the last minute"
        );
    }
}

struct ActiveConnectionGuard {
    metrics: Arc<ProxyMetrics>,
}

impl Drop for ActiveConnectionGuard {
    fn drop(&mut self) {
        self.metrics
            .active_connections
            .fetch_sub(1, Ordering::Relaxed);
        #[cfg(test)]
        self.metrics
            .connections_finished
            .fetch_add(1, Ordering::Release);
    }
}

struct OpenAttempt {
    route: RouteKind,
    stage: Stage,
    tunnel: Option<Tunnel>,
}

impl OpenAttempt {
    fn new() -> Self {
        Self {
            route: RouteKind::None,
            stage: Stage::Head,
            tunnel: None,
        }
    }

    fn set_protected(&mut self) {
        self.route = RouteKind::Protected;
        self.tunnel = None;
        self.stage = Stage::Policy;
    }
}

/// Tracks a single CONNECT or forwarded request until a response is written or
/// an outcome is recorded; dropping while still armed logs a drop before an
/// answer using the latest route, stage, and tunnel observed.
struct RequestGuard {
    metrics: Arc<ProxyMetrics>,
    seq: u64,
    started: Instant,
    attempt: OpenAttempt,
    armed: bool,
}

impl RequestGuard {
    fn new(metrics: Arc<ProxyMetrics>, request_seen: &AtomicBool, seq: u64) -> Self {
        request_seen.store(true, Ordering::Release);
        Self {
            metrics,
            seq,
            started: Instant::now(),
            attempt: OpenAttempt::new(),
            armed: true,
        }
    }

    fn succeed(mut self, status: StatusCode) {
        self.armed = false;
        self.metrics.record_open_succeeded(
            self.seq,
            &self.attempt,
            status,
            elapsed_millis(self.started),
        );
    }

    fn fail(&mut self, status: StatusCode, stage: Stage, error: Option<io::ErrorKind>) {
        self.armed = false;
        self.attempt.stage = stage;
        self.metrics.record_warn(
            WarnOutcome::Failed(status),
            self.seq,
            &self.attempt,
            error,
            elapsed_millis(self.started),
        );
    }

    fn record_drop(&mut self, error: Option<io::ErrorKind>) {
        if !self.armed {
            return;
        }
        self.armed = false;
        self.metrics.record_warn(
            WarnOutcome::Dropped,
            self.seq,
            &self.attempt,
            error,
            elapsed_millis(self.started),
        );
    }

    fn drop_before_answer(mut self, error: Option<io::ErrorKind>) {
        self.record_drop(error);
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.record_drop(None);
    }
}

async fn connection_supervisor(
    router: Arc<Router>,
    probe_key: Arc<hmac::Key>,
    loopback_allowed: Arc<AtomicBool>,
    metrics: Arc<ProxyMetrics>,
    summary_interval: Duration,
    mut incoming: mpsc::UnboundedReceiver<Accepted>,
    #[cfg(test)] _task: TaskGuard,
) {
    // The set owns every connection task for the proxy's lifetime so
    // replacing the listener preserves live connections while dropping the
    // proxy aborts this task and ends them all.
    let mut connections: JoinSet<()> = JoinSet::new();
    let mut summary = tokio::time::interval_at(
        tokio::time::Instant::now() + summary_interval,
        summary_interval,
    );
    summary.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            accepted = incoming.recv() => match accepted {
                Some(accepted) => {
                    let active = metrics.track_connection();
                    connections.spawn(serve(
                        active,
                        router.clone(),
                        probe_key.clone(),
                        loopback_allowed.clone(),
                        metrics.clone(),
                        accepted.socket,
                        accepted.peer,
                        accepted.permit,
                    ));
                }
                None => break,
            },
            Some(finished) = connections.join_next() => {
                if let Err(e) = finished {
                    if e.is_panic() {
                        tracing::error!(error = %e, "a proxy connection task panicked");
                    }
                }
            }
            _ = summary.tick() => {
                metrics.emit_summary_if_active();
            }
        }
    }
}

/// The body of a response to the client: local bytes for CONNECT, a 101
/// or a refusal, or the destination's response body streamed through.
type ResponseBody = Either<Full<Bytes>, Incoming>;

fn empty() -> ResponseBody {
    Either::Left(Full::new(Bytes::new()))
}

/// The connection to the destination, through a tunnel or direct, as one
/// type hyper and the splice can take.
trait Io: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

/// One accepted client connection: hyper serves its requests through
/// `handle`, and the tasks a request leaves behind (a splice, the
/// connection to a destination) are kept here so the connection task
/// waits for them and aborting it ends them.
struct Connection {
    router: Arc<Router>,
    probe_key: Arc<hmac::Key>,
    loopback_allowed: Arc<AtomicBool>,
    metrics: Arc<ProxyMetrics>,
    seq: u64,
    request_seen: AtomicBool,
    local: SocketAddr,
    peer: SocketAddr,
    side: Mutex<JoinSet<()>>,
    control: Arc<ConnectionControl>,
}

#[allow(clippy::too_many_arguments)]
async fn serve(
    _active: ActiveConnectionGuard,
    router: Arc<Router>,
    probe_key: Arc<hmac::Key>,
    loopback_allowed: Arc<AtomicBool>,
    metrics: Arc<ProxyMetrics>,
    client: TcpStream,
    peer: SocketAddr,
    _permit: OwnedSemaphorePermit,
) {
    let Ok(local) = client.local_addr() else {
        return;
    };
    // Each direction carries small frames the other end waits on, so
    // holding one for a full segment adds a round trip to every one.
    if let Err(e) = client.set_nodelay(true) {
        tracing::debug!(error = %e, "proxy client socket nodelay");
    }
    set_tcp_keepalive(
        &client,
        CLIENT_KEEPALIVE_IDLE,
        CLIENT_KEEPALIVE_INTERVAL,
        CLIENT_KEEPALIVE_RETRIES,
        "proxy client socket keepalive",
    );
    #[cfg(test)]
    router.hooks.record_accepted_keepalive(&client);
    let (cancel, mut cancellation) = watch::channel(false);
    let (ended, completion) = watch::channel(());
    let seq = next_seq();
    let conn_started = Instant::now();
    let connection = Arc::new(Connection {
        router,
        probe_key,
        loopback_allowed,
        metrics,
        seq,
        request_seen: AtomicBool::new(false),
        local,
        peer,
        side: Mutex::new(JoinSet::new()),
        control: Arc::new(ConnectionControl {
            cancel,
            ended: completion,
        }),
    });
    let service = service_fn({
        let connection = connection.clone();
        move |request| {
            let connection = connection.clone();
            async move { Ok::<_, Infallible>(connection.handle(request).await) }
        }
    });
    let mut builder = server::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(HEAD_TIMEOUT)
        .max_buf_size(MAX_HEAD);
    let served_result = {
        #[cfg(test)]
        let client_io = TokioIo::new(TestClientStream {
            inner: client,
            hooks: connection.router.hooks.clone(),
            pending_release: None,
        });
        #[cfg(not(test))]
        let client_io = TokioIo::new(client);
        let served = builder.serve_connection(client_io, service).with_upgrades();
        tokio::pin!(served);
        tokio::select! {
            biased;
            _ = cancelled(&mut cancellation) => None,
            result = &mut served => Some(result),
        }
    };
    // Any request that reached the handler owns its own outcome (through its
    // `RequestGuard`, whether dropped inline, moved to a CONNECT/101 side task,
    // or consumed after forwarding a response head). Restricting hyper's
    // `IncompleteMessage` drop line to connections with `!request_seen` prevents
    // double-logging an answered forward whose client closes mid-body or an
    // already-guarded CONNECT; the cost is that a partial head on a reused
    // keep-alive connection is not logged.
    if let Some(Err(e)) = served_result {
        tracing::debug!(%peer, error = %e, "proxy connection ended");
        let outcome = if e.is_parse_too_large() {
            Some((
                WarnOutcome::Failed(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE),
                None,
            ))
        } else if e.is_parse_version_h2() || e.is_parse_status() {
            Some((WarnOutcome::Dropped, None))
        } else if e.is_parse() {
            Some((WarnOutcome::Failed(StatusCode::BAD_REQUEST), None))
        } else if e.is_incomplete_message() && !connection.request_seen.load(Ordering::Acquire) {
            Some((WarnOutcome::Dropped, hyper_io_error_kind(&e)))
        } else {
            None
        };
        if let Some((outcome, error)) = outcome {
            connection.metrics.record_warn(
                outcome,
                connection.seq,
                &OpenAttempt::new(),
                error,
                elapsed_millis(conn_started),
            );
        }
    }
    // The HTTP connection is gone before side tasks are joined, so a cancelled
    // request or response body cannot retain an upstream past completion.
    let mut side = std::mem::take(&mut *connection.side.lock());
    loop {
        tokio::select! {
            biased;
            _ = cancelled(&mut cancellation) => {
                side.shutdown().await;
                break;
            },
            joined = side.join_next() => if joined.is_none() { break; },
        }
    }
    drop(ended);
}

impl Connection {
    async fn handle(self: Arc<Self>, request: Request<Incoming>) -> Response<ResponseBody> {
        if let Some(response) = self.probe(&request) {
            return response;
        }
        let loopback_allowed = self.loopback_allowed.load(Ordering::Acquire);
        let result = if request.method() == Method::CONNECT {
            self.connect(request, loopback_allowed).await
        } else {
            self.forward(request, loopback_allowed).await
        };
        result.unwrap_or_else(|status| {
            tracing::debug!(peer = %self.peer, %status, "proxy request refused");
            refusal(status)
        })
    }

    fn probe(&self, request: &Request<Incoming>) -> Option<Response<ResponseBody>> {
        if request.uri().path() != PROBE_PATH {
            return None;
        }
        let local_target =
            if request.uri().scheme().is_none() && request.uri().authority().is_none() {
                true
            } else {
                request.uri().scheme_str() == Some("http")
                    && request
                        .uri()
                        .authority()
                        .and_then(|a| a.as_str().parse::<SocketAddr>().ok())
                        == Some(self.local)
            };
        if !local_target {
            return None;
        }
        let headers = request.headers();
        let host = headers.get_all(header::HOST).iter().collect::<Vec<_>>();
        let nonce = headers
            .get_all(PROBE_NONCE_HEADER)
            .iter()
            .collect::<Vec<_>>();
        let lengths = headers
            .get_all(header::CONTENT_LENGTH)
            .iter()
            .collect::<Vec<_>>();
        let valid = request.method() == Method::GET
            && request.version() == Version::HTTP_11
            && request.uri().query().is_none()
            && host.len() == 1
            && host[0]
                .to_str()
                .ok()
                .and_then(|v| v.parse::<SocketAddr>().ok())
                == Some(self.local)
            && nonce.len() == 1
            && lengths.len() <= 1
            && lengths.first().is_none_or(|v| v.as_bytes() == b"0")
            && !headers.contains_key(header::TRANSFER_ENCODING)
            && !headers.contains_key(header::UPGRADE)
            && !connection_tokens(headers).any(|token| token.eq_ignore_ascii_case("upgrade"));
        let Some(nonce) = valid.then(|| hex_decode_32(nonce[0].as_bytes())).flatten() else {
            return Some(refusal(StatusCode::BAD_REQUEST));
        };
        let tag = hmac::sign(
            &self.probe_key,
            &probe_transcript(&nonce, self.local, self.peer),
        );
        let mut response = Response::new(empty());
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
        response.headers_mut().insert(
            HeaderName::from_static(PROBE_MAC_HEADER),
            HeaderValue::from_str(&hex_encode(tag.as_ref())).expect("hex is a valid header value"),
        );
        Some(response)
    }

    /// Open the destination and answer 200; the splice runs once hyper
    /// hands the client connection over.
    async fn connect(
        &self,
        mut request: Request<Incoming>,
        loopback_allowed: bool,
    ) -> Result<Response<ResponseBody>, StatusCode> {
        let mut guard = RequestGuard::new(self.metrics.clone(), &self.request_seen, self.seq);
        let Some(authority) = connect_authority(request.uri()) else {
            guard.fail(StatusCode::BAD_REQUEST, Stage::Head, None);
            return Err(StatusCode::BAD_REQUEST);
        };
        let (upstream, target, route) = self.open(&authority, loopback_allowed, &mut guard).await?;
        let client = hyper::upgrade::on(&mut request);
        let peer = self.peer;
        tracing::debug!(%peer, %target, route, "CONNECT established");
        guard.attempt.stage = Stage::Head;
        self.side.lock().spawn(async move {
            match client.await {
                Ok(client) => {
                    guard.succeed(StatusCode::OK);
                    splice(TokioIo::new(client), upstream, peer, target).await;
                }
                Err(e) => {
                    guard.drop_before_answer(hyper_io_error_kind(&e));
                    tracing::debug!(%peer, %target, error = %e, "CONNECT client left");
                }
            }
        });
        let mut response = Response::new(empty());
        // The status code is what a client acts on; the phrase is the
        // one every CONNECT proxy writes.
        response
            .extensions_mut()
            .insert(ReasonPhrase::from_static(b"Connection Established"));
        Ok(response)
    }

    /// Forward an absolute-form request over a connection opened for it
    /// and stream the response back; a 101 bridges the two upgraded
    /// connections.
    async fn forward(
        &self,
        mut request: Request<Incoming>,
        loopback_allowed: bool,
    ) -> Result<Response<ResponseBody>, StatusCode> {
        let mut guard = RequestGuard::new(self.metrics.clone(), &self.request_seen, self.seq);
        let (authority, origin_form) = match forward_target(request.uri()) {
            Ok(target) => target,
            Err(status) => {
                if request.uri().scheme().is_none() && request.uri().authority().is_none() {
                    if let Some(authority) = request
                        .headers()
                        .get(header::HOST)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| parse_authority(value, Some(80)))
                    {
                        if let Err(failure) =
                            origin_form_policy(&authority, self.local, loopback_allowed)
                        {
                            if let Some(status) = failure.policy_status() {
                                guard.fail(status, Stage::Policy, None);
                                return Err(status);
                            }
                        }
                    }
                }
                guard.fail(status, Stage::Head, None);
                return Err(status);
            }
        };
        let version = request.version();
        // The client's upgrade handle is taken before the request moves on
        // to hyper's client, which has no use for it.
        let client_upgrade = wants_upgrade(&request).then(|| hyper::upgrade::on(&mut request));
        let (upstream, target, route) = self.open(&authority, loopback_allowed, &mut guard).await?;
        guard.attempt.stage = Stage::Head;
        let (mut sender, upstream) = match client::handshake(TokioIo::new(upstream)).await {
            Ok(pair) => pair,
            Err(e) => {
                guard.fail(
                    StatusCode::BAD_GATEWAY,
                    Stage::Head,
                    hyper_io_error_kind(&e),
                );
                return Err(StatusCode::BAD_GATEWAY);
            }
        };
        let peer = self.peer;
        self.side.lock().spawn(async move {
            if let Err(e) = upstream.with_upgrades().await {
                tracing::debug!(%peer, %target, error = %e, "proxy destination connection ended");
            }
        });

        *request.uri_mut() = origin_form;
        // The destination hop is this proxy's own HTTP/1.1 connection,
        // whatever the client spoke; hyper frames the client's side by
        // the client's version.
        *request.version_mut() = Version::HTTP_11;
        strip_hop_by_hop(request.headers_mut(), client_upgrade.is_some());
        request
            .headers_mut()
            .insert(header::HOST, authority.host_header());
        if client_upgrade.is_none() {
            // One connection per request: the destination may close it
            // once the response is out, which also ends a response body
            // of unstated length.
            request
                .headers_mut()
                .insert(header::CONNECTION, HeaderValue::from_static("close"));
        }
        tracing::debug!(%peer, %target, route, "forwarding");

        let mut response = match sender.send_request(request).await {
            Ok(response) => response,
            Err(e) => {
                tracing::debug!(%peer, %target, error = %e, "proxy destination gave no response");
                guard.fail(
                    StatusCode::BAD_GATEWAY,
                    Stage::Head,
                    hyper_io_error_kind(&e),
                );
                return Err(StatusCode::BAD_GATEWAY);
            }
        };
        if response.status() == StatusCode::SWITCHING_PROTOCOLS {
            // A 101 to a request that asked for no upgrade is the
            // destination's error, and hyper could not hand the client
            // connection over for it.
            let Some(client) = client_upgrade else {
                guard.fail(StatusCode::BAD_GATEWAY, Stage::Head, None);
                return Err(StatusCode::BAD_GATEWAY);
            };
            let destination = hyper::upgrade::on(&mut response);
            self.side.lock().spawn(async move {
                let client = async move {
                    match client.await {
                        Ok(upgraded) => {
                            guard.succeed(StatusCode::SWITCHING_PROTOCOLS);
                            Ok(upgraded)
                        }
                        Err(e) => {
                            guard.drop_before_answer(hyper_io_error_kind(&e));
                            Err(e)
                        }
                    }
                };
                match tokio::try_join!(client, destination) {
                    Ok((client, destination)) => {
                        splice(
                            TokioIo::new(client),
                            TokioIo::new(destination),
                            peer,
                            target,
                        )
                        .await
                    }
                    Err(e) => {
                        tracing::debug!(%peer, %target, error = %e, "proxy upgrade not completed")
                    }
                }
            });
            tracing::debug!(%peer, %target, route, "proxy upgrade bridged");
            let (mut parts, _) = response.into_parts();
            strip_hop_by_hop(&mut parts.headers, true);
            parts.version = version;
            return Ok(Response::from_parts(parts, empty()));
        }
        guard.succeed(response.status());
        let (mut parts, body) = response.into_parts();
        strip_hop_by_hop(&mut parts.headers, false);
        parts.version = version;
        Ok(Response::from_parts(parts, Either::Right(body)))
    }

    /// Resolve the authority and open the connection to it, under the
    /// deadline, as the statuses a refusal answers with.
    async fn open(
        &self,
        authority: &Authority,
        loopback_allowed: bool,
        guard: &mut RequestGuard,
    ) -> Result<(Box<dyn Io>, SocketAddr, &'static str), StatusCode> {
        #[cfg(test)]
        let connect_timeout = self.router.hooks.connect_timeout();
        #[cfg(not(test))]
        let connect_timeout = CONNECT_TIMEOUT;
        match timeout(
            connect_timeout,
            connect_tracked(
                &self.router,
                authority,
                &self.control,
                self.local,
                loopback_allowed,
                &mut guard.attempt,
            ),
        )
        .await
        {
            Ok(Ok(opened)) => Ok(opened),
            Ok(Err(failure)) => {
                let error_kind = match &failure {
                    ConnectFailure::Io(e) => {
                        tracing::debug!(peer = %self.peer, error = %e, "proxy destination unreachable");
                        Some(e.kind())
                    }
                    ConnectFailure::SelfTarget | ConnectFailure::LoopbackDisabled => None,
                };
                let status = failure.policy_status().unwrap_or(StatusCode::BAD_GATEWAY);
                let stage = if failure.policy_status().is_some() {
                    Stage::Policy
                } else {
                    guard.attempt.stage
                };
                guard.fail(status, stage, error_kind);
                Err(status)
            }
            Err(_) => {
                guard.fail(StatusCode::GATEWAY_TIMEOUT, Stage::Deadline, None);
                Err(StatusCode::GATEWAY_TIMEOUT)
            }
        }
    }
}

/// Copy both ways until either side ends, then drop both.
async fn splice<C, U>(mut client: C, mut upstream: U, peer: SocketAddr, target: SocketAddr)
where
    C: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    match copy_bidirectional(&mut client, &mut upstream).await {
        Ok((to_target, to_client)) => {
            tracing::debug!(%peer, %target, to_target, to_client, "proxy splice closed");
        }
        Err(e) => tracing::debug!(%peer, %target, error = %e, "proxy splice ended"),
    }
}

/// The response a request is refused with: policy refusals have a plain
/// body, other refusals are empty, and all close the client connection.
fn refusal(status: StatusCode) -> Response<ResponseBody> {
    let body = match status {
        StatusCode::FORBIDDEN => "loopback destination is disabled\n",
        StatusCode::LOOP_DETECTED => "proxy self-target is refused\n",
        _ => "",
    };
    let mut response = Response::new(Either::Left(Full::new(Bytes::from(body))));
    *response.status_mut() = status;
    if !body.is_empty() {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
    }
    response
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
}

/// Whether the request asks the destination for a protocol upgrade: an
/// `Upgrade` header named by `Connection`, on HTTP/1.1, as RFC 7230
/// requires for the header to mean anything.
fn wants_upgrade(request: &Request<Incoming>) -> bool {
    request.version() == Version::HTTP_11
        && request.headers().contains_key(header::UPGRADE)
        && connection_tokens(request.headers()).any(|token| token.eq_ignore_ascii_case("upgrade"))
}

/// The header names the `Connection` header lists.
fn connection_tokens(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

/// The headers that belong to one hop (RFC 7230 6.1) and the proxy's own
/// ones; `Transfer-Encoding` is hyper's, which frames each hop itself.
const HOP_BY_HOP: [HeaderName; 9] = [
    header::CONNECTION,
    HeaderName::from_static("keep-alive"),
    header::PROXY_AUTHENTICATE,
    header::PROXY_AUTHORIZATION,
    HeaderName::from_static("proxy-connection"),
    header::TE,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
];

/// Remove the hop-by-hop headers, the ones `Connection` names included.
/// With `upgrade` the `Upgrade` header stays and `Connection` names it,
/// which is what carries a protocol switch across the hop.
fn strip_hop_by_hop(headers: &mut HeaderMap, upgrade: bool) {
    let named: Vec<HeaderName> = connection_tokens(headers)
        .filter_map(|token| HeaderName::from_bytes(token.as_bytes()).ok())
        .collect();
    for name in named.iter().chain(HOP_BY_HOP.iter()) {
        if upgrade && *name == header::UPGRADE {
            continue;
        }
        headers.remove(name);
    }
    if upgrade {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    }
}

/// The destination of a request: an address literal, or a name resolved
/// at connect time, and the port.
#[derive(Clone)]
struct Authority {
    host: Host,
    port: u16,
}

#[derive(Clone)]
enum Host {
    Ip(IpAddr),
    Name(String),
}

impl Authority {
    /// The `Host` header of a forwarded request: the authority of the
    /// target, as RFC 7230 has a proxy send it, with port 80 left off as
    /// a browser does.
    fn host_header(&self) -> HeaderValue {
        let host = match &self.host {
            Host::Ip(IpAddr::V6(ip)) => format!("[{ip}]"),
            Host::Ip(IpAddr::V4(ip)) => ip.to_string(),
            Host::Name(name) => name.clone(),
        };
        let value = if self.port == 80 {
            host
        } else {
            format!("{host}:{}", self.port)
        };
        HeaderValue::from_str(&value).expect("a parsed authority has header characters only")
    }
}

/// The target of a CONNECT: an authority with a port and nothing else.
fn connect_authority(uri: &Uri) -> Option<Authority> {
    if uri.scheme().is_some()
        || uri
            .path_and_query()
            .is_some_and(|pq| !pq.as_str().is_empty())
    {
        return None;
    }
    parse_authority(uri.authority()?.as_str(), None)
}

/// The target of a request to forward: absolute-form with the `http`
/// scheme, or `ws`, which WebKitGTK writes on a WebSocket upgrade to a
/// plain origin and which names the same hop, as the authority to open
/// and the origin-form target the destination is sent. Origin-form,
/// which is a request to this proxy itself, and any other scheme are
/// refused: `https://` and `wss://` reach the proxy as CONNECT, and the
/// rest it does not speak.
fn forward_target(uri: &Uri) -> Result<(Authority, Uri), StatusCode> {
    if !matches!(uri.scheme_str(), Some("http" | "ws")) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let authority = uri
        .authority()
        .and_then(|authority| parse_authority(authority.as_str(), Some(80)))
        .ok_or(StatusCode::BAD_REQUEST)?;
    let mut parts = uri::Parts::default();
    parts.path_and_query = Some(
        uri.path_and_query()
            .cloned()
            .unwrap_or_else(|| PathAndQuery::from_static("/")),
    );
    let origin_form = Uri::from_parts(parts).map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok((authority, origin_form))
}

/// `host[:port]` with the host an IPv4 literal, a bracketed IPv6 literal
/// or a name of the characters a DNS name may carry. A bare IPv6 literal
/// has no unambiguous port and is refused; so is a missing port when
/// there is no default for it, a port of 0 and a port that is not a
/// number.
fn parse_authority(target: &str, default_port: Option<u16>) -> Option<Authority> {
    let (host, port) = match target.strip_prefix('[') {
        Some(rest) => {
            let (literal, port) = rest.split_once(']')?;
            let ip = literal.parse::<Ipv6Addr>().ok()?;
            (Host::Ip(IpAddr::V6(ip)), port.strip_prefix(':'))
        }
        None => {
            let (host, port) = match target.rsplit_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (target, None),
            };
            let host = match host.parse::<Ipv4Addr>() {
                Ok(ip) => Host::Ip(IpAddr::V4(ip)),
                Err(_) if is_name(host) => Host::Name(host.to_owned()),
                Err(_) => return None,
            };
            (host, port)
        }
    };
    let port = match port {
        Some(port) => {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            port.parse::<u16>().ok()?
        }
        None => default_port?,
    };
    if port == 0 {
        return None;
    }
    Some(Authority { host, port })
}

/// Letters, digits, hyphens, underscores and dots, within the length a
/// DNS name may have; a name is passed to the resolver and nowhere else.
fn is_name(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

/// A name [`is_name`] accepts whose labels are all non-empty: the form a
/// host entry's name, or the suffix of its wildcard, must take.
fn is_dns_name(host: &str) -> bool {
    is_name(host) && host.split('.').all(|label| !label.is_empty())
}

/// Open the connection to the authority. A name a route maps goes through
/// that route's tunnel with no lookup on the host. Anything else is
/// resolved on the host, every time, so a name that moves is followed,
/// and goes through the tunnel of the first route whose AllowedIPs
/// contain a resolved address, or directly when none does.
async fn connect_tracked(
    router: &Arc<Router>,
    authority: &Authority,
    control: &Arc<ConnectionControl>,
    local: SocketAddr,
    loopback_allowed: bool,
    open_attempt: &mut OpenAttempt,
) -> Result<(Box<dyn Io>, SocketAddr, &'static str), ConnectFailure> {
    let resolved =
        destination_policy_tracked(router, authority, local, loopback_allowed, open_attempt)
            .await?;
    #[cfg(test)]
    router.hooks.maybe_pause_after_policy().await;
    let initial = match authority.host {
        Host::Ip(ip) => vec![SocketAddr::new(ip, authority.port)],
        Host::Name(_) => Vec::new(),
    };
    let (route, attempt) = {
        let mut table = router.table.write();
        let route = table.select_tracked(&authority.host, &initial, open_attempt)?;
        let attempt = if route.is_none() {
            let attempt = Arc::new(DirectAttempt {
                host: authority.host.clone(),
                addresses: Mutex::new(initial.clone()),
                connection: control.clone(),
            });
            table.direct.retain(|entry| entry.strong_count() != 0);
            table.direct.push(Arc::downgrade(&attempt));
            Some(attempt)
        } else {
            None
        };
        (route, attempt)
    };
    if let Some(route) = route {
        check_selected_route(&route, authority.port, local, loopback_allowed)?;
        return Ok(route
            .connect(
                authority.port,
                open_attempt,
                #[cfg(test)]
                &router.hooks,
            )
            .await?);
    }
    let attempt = attempt.expect("a possibly direct destination is registered");
    let addresses = match &authority.host {
        Host::Ip(_) => initial,
        Host::Name(name) => match resolved {
            Some(addresses) => addresses,
            None => {
                check_localhost_policy(&authority.host, authority.port, local, loopback_allowed)?;
                open_attempt.stage = Stage::Resolve;
                resolve_authority(router, name, authority.port).await?
            }
        },
    };
    #[cfg(test)]
    router.hooks.maybe_pause_before_resolved().await;
    connect_resolved_checked(
        router,
        attempt,
        addresses,
        authority.port,
        Some((local, loopback_allowed)),
        open_attempt,
    )
    .await
}

#[derive(Debug)]
enum ConnectFailure {
    SelfTarget,
    LoopbackDisabled,
    Io(io::Error),
}

impl fmt::Display for ConnectFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SelfTarget => f.write_str("proxy self-target is refused"),
            Self::LoopbackDisabled => f.write_str("loopback destination is disabled"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl From<io::Error> for ConnectFailure {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectFailureKind {
    SelfTarget,
    LoopbackDisabled,
    Io(io::ErrorKind),
}

impl ConnectFailure {
    fn policy_status(&self) -> Option<StatusCode> {
        match self {
            Self::SelfTarget => Some(StatusCode::LOOP_DETECTED),
            Self::LoopbackDisabled => Some(StatusCode::FORBIDDEN),
            Self::Io(_) => None,
        }
    }

    #[cfg(test)]
    fn kind(&self) -> ConnectFailureKind {
        match self {
            Self::SelfTarget => ConnectFailureKind::SelfTarget,
            Self::LoopbackDisabled => ConnectFailureKind::LoopbackDisabled,
            Self::Io(error) => ConnectFailureKind::Io(error.kind()),
        }
    }
}

fn check_selected_route(
    route: &Routed,
    port: u16,
    local: SocketAddr,
    loopback_allowed: bool,
) -> Result<(), ConnectFailure> {
    match route {
        Routed::Mapped(_, addresses) => check_policy_ips(addresses, port, local, loopback_allowed),
        Routed::Address(_, address) => {
            check_policy_ips(&[address.ip()], port, local, loopback_allowed)
        }
    }
}

fn is_localhost_name(host: &Host) -> bool {
    matches!(host, Host::Name(name) if name.trim_end_matches('.').eq_ignore_ascii_case("localhost"))
}

fn is_localhost_listener(ip: IpAddr) -> bool {
    same_listener_ip(IpAddr::V4(Ipv4Addr::LOCALHOST), ip)
        || same_listener_ip(IpAddr::V6(Ipv6Addr::LOCALHOST), ip)
}

fn check_policy_ips(
    ips: &[IpAddr],
    port: u16,
    local: SocketAddr,
    loopback_allowed: bool,
) -> Result<(), ConnectFailure> {
    if port == local.port() && ips.iter().any(|ip| same_listener_ip(*ip, local.ip())) {
        return Err(ConnectFailure::SelfTarget);
    }
    if !loopback_allowed && ips.iter().any(|ip| loopback_destination(*ip)) {
        return Err(ConnectFailure::LoopbackDisabled);
    }
    Ok(())
}

fn check_localhost_policy(
    host: &Host,
    port: u16,
    local: SocketAddr,
    loopback_allowed: bool,
) -> Result<(), ConnectFailure> {
    if is_localhost_name(host) {
        if port == local.port() && is_localhost_listener(local.ip()) {
            return Err(ConnectFailure::SelfTarget);
        }
        if !loopback_allowed {
            return Err(ConnectFailure::LoopbackDisabled);
        }
    }
    Ok(())
}

/// Judge an origin-form or `OPTIONS *` request's literal `Host` without host
/// DNS or route lookups: the request is refused either way, so only literal
/// addresses and `localhost` can trigger 508 or 403 over 400.
fn origin_form_policy(
    authority: &Authority,
    local: SocketAddr,
    loopback_allowed: bool,
) -> Result<(), ConnectFailure> {
    match &authority.host {
        Host::Ip(ip) => check_policy_ips(&[*ip], authority.port, local, loopback_allowed),
        Host::Name(_) => {
            check_localhost_policy(&authority.host, authority.port, local, loopback_allowed)
        }
    }
}

fn loopback_destination(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_unspecified(),
        IpAddr::V6(ip) => {
            ip.to_ipv4_mapped()
                .is_some_and(|mapped| mapped.is_loopback() || mapped.is_unspecified())
                || ip.is_loopback()
                || ip.is_unspecified()
        }
    }
}

fn same_listener_ip(target: IpAddr, local: IpAddr) -> bool {
    fn normalize(ip: IpAddr) -> IpAddr {
        match ip {
            IpAddr::V6(ip) => ip
                .to_ipv4_mapped()
                .map(IpAddr::V4)
                .unwrap_or(IpAddr::V6(ip)),
            other => other,
        }
    }
    let target = normalize(target);
    target.is_unspecified() || target == normalize(local)
}

/// Check destination policy before route selection, returning a single
/// host-resolver snapshot only when policy needs host DNS.
///
/// Mapped names are judged by their configured tunnel addresses only with no
/// host lookup. Non-bypassed protected names skip host lookup so
/// `Routing::select` refuses them before DNS. Literal `localhost` is checked
/// before any lookup so resolver failures cannot turn 403 or 508 into 502.
async fn destination_policy_tracked(
    router: &Arc<Router>,
    authority: &Authority,
    local: SocketAddr,
    loopback_allowed: bool,
    open_attempt: &mut OpenAttempt,
) -> Result<Option<Vec<SocketAddr>>, ConnectFailure> {
    open_attempt.stage = Stage::Policy;
    if let Host::Ip(ip) = &authority.host {
        if let Err(failure) = check_policy_ips(&[*ip], authority.port, local, loopback_allowed) {
            let _ = router.table.read().select_tracked(
                &authority.host,
                &[SocketAddr::new(*ip, authority.port)],
                open_attempt,
            );
            return Err(failure);
        }
        return Ok(None);
    }
    let selected = router
        .table
        .read()
        .select_tracked(&authority.host, &[], open_attempt);
    if let Ok(Some(Routed::Mapped(_, addresses))) = selected {
        check_policy_ips(&addresses, authority.port, local, loopback_allowed)?;
        return Ok(None);
    }
    check_localhost_policy(&authority.host, authority.port, local, loopback_allowed)?;
    if selected.is_err() {
        return Ok(None);
    }
    let Host::Name(name) = &authority.host else {
        unreachable!("Host::Ip returned above");
    };
    if !loopback_allowed || authority.port == local.port() {
        open_attempt.stage = Stage::Resolve;
        let addresses = resolve_authority(router, name, authority.port).await?;
        let ips: Vec<IpAddr> = addresses.iter().map(SocketAddr::ip).collect();
        open_attempt.stage = Stage::Policy;
        check_policy_ips(&ips, authority.port, local, loopback_allowed)?;
        return Ok(Some(addresses));
    }
    Ok(None)
}

async fn resolve_authority(
    #[cfg_attr(not(test), allow(unused_variables))] router: &Router,
    name: &str,
    port: u16,
) -> io::Result<Vec<SocketAddr>> {
    #[cfg(test)]
    {
        router.hooks.record_lookup(name);
        let entry = router
            .test_resolver
            .read()
            .get(&name.to_ascii_lowercase())
            .cloned();
        match entry {
            Some(TestResolution::Addresses(addresses)) => Ok(addresses
                .into_iter()
                .map(|ip| SocketAddr::new(ip, port))
                .collect()),
            Some(TestResolution::Error(kind)) => Err(io::Error::new(
                kind,
                format!("test resolver failed for {name}"),
            )),
            Some(TestResolution::Pending) => std::future::pending().await,
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unconfigured test resolution for {name}"),
            )),
        }
    }
    #[cfg(not(test))]
    {
        Ok(tokio::net::lookup_host((name, port)).await?.collect())
    }
}

async fn connect_resolved_checked(
    router: &Arc<Router>,
    attempt: Arc<DirectAttempt>,
    addresses: Vec<SocketAddr>,
    port: u16,
    policy: Option<(SocketAddr, bool)>,
    open_attempt: &mut OpenAttempt,
) -> Result<(Box<dyn Io>, SocketAddr, &'static str), ConnectFailure> {
    if addresses.is_empty() {
        open_attempt.stage = Stage::Resolve;
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the authority resolved to no address",
        )
        .into());
    }
    let route = {
        let table = router.table.write();
        if attempt.connection.cancelled() {
            open_attempt.set_protected();
            return Err(protected_destination().into());
        }
        let route = table.select_tracked(&attempt.host, &addresses, open_attempt)?;
        if let Some((local, allowed)) = policy {
            match &route {
                Some(route @ Routed::Mapped(_, _)) => {
                    check_selected_route(route, port, local, allowed)?;
                }
                // These checks only refuse a connection that would otherwise go
                // into a tunnel (for example, a name that was mapped or
                // protected during pre-selection policy, then unmapped before
                // selection and resolved to a loopback or self address inside
                // a tunnel's AllowedIPs).
                Some(route @ Routed::Address(_, _)) => {
                    check_localhost_policy(&attempt.host, port, local, allowed)?;
                    check_selected_route(route, port, local, allowed)?;
                    let ips: Vec<IpAddr> = addresses.iter().map(SocketAddr::ip).collect();
                    check_policy_ips(&ips, port, local, allowed)?;
                }
                None => {
                    check_localhost_policy(&attempt.host, port, local, allowed)?;
                    let ips: Vec<IpAddr> = addresses.iter().map(SocketAddr::ip).collect();
                    check_policy_ips(&ips, port, local, allowed)?;
                }
            }
        }
        *attempt.addresses.lock() = addresses.clone();
        route
    };
    if let Some(route) = route {
        drop(attempt);
        return Ok(route
            .connect(
                port,
                open_attempt,
                #[cfg(test)]
                &router.hooks,
            )
            .await?);
    }
    open_attempt.stage = Stage::Dial;
    let mut denied_by_policy = false;
    let connecting = TcpStream::connect(addresses.as_slice());
    tokio::pin!(connecting);
    let stream = match poll_fn(|cx| {
        let table = router.table.read();
        if attempt.connection.cancelled()
            || (table.protected.is_some() && !table.permits_direct(&attempt.host, &addresses))
        {
            denied_by_policy = true;
            return Poll::Ready(Err(protected_destination()));
        }
        connecting.as_mut().poll(cx)
    })
    .await
    {
        Ok(stream) => stream,
        Err(error) => {
            if denied_by_policy {
                open_attempt.set_protected();
            }
            return Err(error.into());
        }
    };
    if let Err(e) = stream.set_nodelay(true) {
        tracing::debug!(error = %e, "proxy destination socket nodelay");
    }
    set_tcp_keepalive(
        &stream,
        DIRECT_KEEPALIVE_IDLE,
        DIRECT_KEEPALIVE_INTERVAL,
        DIRECT_KEEPALIVE_RETRIES,
        "proxy destination socket keepalive",
    );
    #[cfg(test)]
    router.hooks.record_direct_keepalive(&stream);
    let peer = stream.peer_addr()?;
    Ok((
        Box::new(DirectIo {
            stream,
            router: router.clone(),
            attempt,
        }),
        peer,
        "direct",
    ))
}

fn protected_destination() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "the destination requires a live tunnel route",
    )
}

enum Routed {
    Mapped(Tunnel, Vec<IpAddr>),
    Address(Tunnel, SocketAddr),
}

impl Routed {
    async fn connect(
        self,
        port: u16,
        open_attempt: &mut OpenAttempt,
        #[cfg(test)] hooks: &TestHooks,
    ) -> io::Result<(Box<dyn Io>, SocketAddr, &'static str)> {
        match self {
            Self::Mapped(tunnel, addresses) => {
                connect_mapped(
                    &tunnel,
                    &addresses,
                    port,
                    open_attempt,
                    #[cfg(test)]
                    hooks,
                )
                .await
            }
            Self::Address(tunnel, address) => {
                let stream = connect_tunnel(
                    &tunnel,
                    address,
                    open_attempt,
                    #[cfg(test)]
                    hooks,
                )
                .await?;
                Ok((Box::new(stream), address, "tunnel"))
            }
        }
    }
}

impl Routing {
    fn select(&self, host: &Host, addresses: &[SocketAddr]) -> io::Result<Option<Routed>> {
        if self.bypasses_loopback(host) {
            return Ok(None);
        }
        if let Some((tunnel, addresses)) = self.mapped(host) {
            return Ok(Some(Routed::Mapped(tunnel, addresses)));
        }
        if self.protects_host(host) {
            return Err(protected_destination());
        }
        for address in addresses {
            if let Some((tunnel, ip)) = self.tunnel_for(address.ip()) {
                let target = if ip == address.ip() {
                    *address
                } else {
                    SocketAddr::new(ip, address.port())
                };
                return Ok(Some(Routed::Address(tunnel, target)));
            }
        }
        if addresses
            .iter()
            .any(|address| self.protects_address(address.ip()))
        {
            return Err(protected_destination());
        }
        Ok(None)
    }

    fn select_tracked(
        &self,
        host: &Host,
        addresses: &[SocketAddr],
        open_attempt: &mut OpenAttempt,
    ) -> io::Result<Option<Routed>> {
        let result = self.select(host, addresses);
        match &result {
            Ok(Some(Routed::Mapped(tunnel, _))) => {
                open_attempt.route = RouteKind::Mapped;
                open_attempt.tunnel = Some(tunnel.clone());
            }
            Ok(Some(Routed::Address(tunnel, _))) => {
                open_attempt.route = RouteKind::Address;
                open_attempt.tunnel = Some(tunnel.clone());
            }
            Ok(None) => {
                open_attempt.route = if self.bypasses_loopback(host) {
                    RouteKind::Loopback
                } else if !addresses.is_empty() {
                    RouteKind::Direct
                } else {
                    RouteKind::None
                };
                open_attempt.tunnel = None;
            }
            Err(_) => open_attempt.set_protected(),
        }
        result
    }
}

/// Synchronize each direct IO poll with policy publication. Bytes already
/// queued to the OS cannot be recalled, but no new poll may bypass denial.
struct DirectIo {
    stream: TcpStream,
    router: Arc<Router>,
    attempt: Arc<DirectAttempt>,
}

impl AsyncRead for DirectIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let _table = this.router.table.read();
        if this.attempt.connection.cancelled() {
            return Poll::Ready(Err(protected_destination()));
        }
        Pin::new(&mut this.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for DirectIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let _table = this.router.table.read();
        if this.attempt.connection.cancelled() {
            return Poll::Ready(Err(protected_destination()));
        }
        Pin::new(&mut this.stream).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let _table = this.router.table.read();
        if this.attempt.connection.cancelled() {
            return Poll::Ready(Err(protected_destination()));
        }
        Pin::new(&mut this.stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let _table = this.router.table.read();
        if this.attempt.connection.cancelled() {
            return Poll::Ready(Err(protected_destination()));
        }
        Pin::new(&mut this.stream).poll_shutdown(cx)
    }
}

/// Connect a mapped name through its tunnel to the first of its addresses
/// whose family the tunnel has an address of. `Tunnel::connect` refuses a
/// family it lacks with `AddrNotAvailable` before it sends anything, so
/// that refusal moves on to the next address; a map with none of the
/// tunnel's families fails with it, and nothing is ever dialed directly.
async fn connect_mapped(
    tunnel: &Tunnel,
    addresses: &[IpAddr],
    port: u16,
    open_attempt: &mut OpenAttempt,
    #[cfg(test)] hooks: &TestHooks,
) -> io::Result<(Box<dyn Io>, SocketAddr, &'static str)> {
    let mut lacking = io::Error::new(
        io::ErrorKind::AddrNotAvailable,
        "the mapped name has no address",
    );
    open_attempt.stage = Stage::Local;
    for ip in addresses {
        let addr = SocketAddr::new(*ip, port);
        match connect_tunnel(
            tunnel,
            addr,
            open_attempt,
            #[cfg(test)]
            hooks,
        )
        .await
        {
            Ok(stream) => return Ok((Box::new(stream), addr, "tunnel")),
            Err(e) if e.kind() == io::ErrorKind::AddrNotAvailable => lacking = e,
            Err(e) => return Err(e),
        }
    }
    Err(lacking)
}

fn classify_tunnel_error(tunnel: &Tunnel, error: &io::Error) -> Stage {
    match error.kind() {
        io::ErrorKind::ConnectionRefused => Stage::SynReset,
        io::ErrorKind::ConnectionAborted => Stage::TunnelClosed,
        io::ErrorKind::AddrNotAvailable
        | io::ErrorKind::NetworkUnreachable
        | io::ErrorKind::AddrInUse
        | io::ErrorKind::InvalidInput => Stage::Local,
        _ => {
            let status = tunnel.status();
            if status.endpoint.is_none()
                && (status.resolution_error.is_some() || status.resolution_stalled)
            {
                Stage::Resolve
            } else {
                Stage::Local
            }
        }
    }
}

/// Keep the handshake's initiating SYN in flight while a tunnel with a
/// known endpoint has no session. A session that appears at the deadline
/// still gets the outer connect deadline; a dark tunnel gets a 502.
async fn connect_tunnel(
    tunnel: &Tunnel,
    addr: SocketAddr,
    open_attempt: &mut OpenAttempt,
    #[cfg(test)] hooks: &TestHooks,
) -> io::Result<crate::Stream> {
    let status = tunnel.status();
    let result = if matches!(status.handshake, crate::HandshakeState::Live(_))
        || status.endpoint.is_none()
    {
        open_attempt.stage = if status.endpoint.is_none() {
            Stage::Resolve
        } else {
            Stage::Dial
        };
        tunnel.connect(addr).await
    } else {
        open_attempt.stage = Stage::SessionWait;
        #[cfg(test)]
        let session_timeout = hooks.session_timeout();
        #[cfg(not(test))]
        let session_timeout = SESSION_TIMEOUT;
        let connecting = tunnel.connect(addr);
        tokio::pin!(connecting);
        tokio::select! {
            result = &mut connecting => result,
            _ = tokio::time::sleep(session_timeout) => {
                let status = tunnel.status();
                if matches!(status.handshake, crate::HandshakeState::Live(_)) {
                    open_attempt.stage = Stage::Dial;
                    connecting.await
                } else {
                    tracing::debug!(
                        target = %addr,
                        route = "tunnel",
                        handshake = ?status.handshake,
                        "proxy refused a connection through a tunnel with no session"
                    );
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "the tunnel has no session"));
                }
            }
        }
    };
    let stream = match result {
        Ok(stream) => stream,
        Err(e) => {
            open_attempt.stage = classify_tunnel_error(tunnel, &e);
            return Err(e);
        }
    };
    stream.set_keepalive(TUNNEL_KEEPALIVE_INTERVAL, TUNNEL_KEEPALIVE_TIMEOUT);
    #[cfg(test)]
    hooks.record_tunnel_keepalive(&stream);
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::*;
    use crate::tunnel::TICK;
    use crate::x25519::{PublicKey, StaticSecret};
    use http_body_util::{BodyExt, Full};
    use hyper::body::{Body, Frame, SizeHint};
    use rand_core::OsRng;
    use std::future::Future;
    use std::io::{BufRead, Read, Write};
    use std::pin::Pin;
    use std::process::{Child, Command, Stdio};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UdpSocket;
    use tokio::sync::{mpsc, AcquireError, TryAcquireError};

    async fn connect_resolved(
        router: &Arc<Router>,
        attempt: Arc<DirectAttempt>,
        addresses: Vec<SocketAddr>,
        port: u16,
    ) -> Result<(Box<dyn Io>, SocketAddr, &'static str), ConnectFailure> {
        connect_resolved_checked(
            router,
            attempt,
            addresses,
            port,
            None,
            &mut OpenAttempt::new(),
        )
        .await
    }

    impl ConnectProxy {
        async fn kill_listener_for_test(&self) {
            let mut errors = self.test_hooks.accept_errors.subscribe();
            let before = *errors.borrow_and_update();
            let kill = self
                .test_hooks
                .current_kill
                .lock()
                .take()
                .expect("active listener kill hook");
            let _ = kill.send(());
            timeout(crate::testing::WAIT, async {
                while *errors.borrow_and_update() <= before {
                    errors.changed().await.expect("accept_errors watch open");
                }
            })
            .await
            .expect("killed listener must observe an accept error");
        }

        fn pause_next_restart_before_bind_for_test(
            &self,
        ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            *self.test_hooks.before_bind_pause.lock() = Some((entered_tx, release_rx));
            (entered_rx, release_tx)
        }

        fn pause_next_accept_for_test(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            *self.test_hooks.before_accept_pause.lock() = Some((entered_tx, release_rx));
            (entered_rx, release_tx)
        }

        async fn wait_restart_waiters_for_test(&self, count: usize) {
            let mut waiters = self.test_hooks.restart_waiters.subscribe();
            timeout(crate::testing::WAIT, async {
                while *waiters.borrow_and_update() < count {
                    waiters.changed().await.expect("restart_waiters watch open");
                }
            })
            .await
            .expect("expected restart waiter did not arrive");
        }

        fn active_listener_tasks_for_test(&self) -> usize {
            *self.test_hooks.active_listeners.borrow()
        }

        fn listener_generation_for_test(&self) -> u64 {
            self.state.lock().generation
        }

        fn bind_attempts_for_test(&self) -> usize {
            self.test_hooks.bind_attempts.load(Ordering::SeqCst)
        }

        fn shut_down_for_test(&self) {
            self.close();
        }

        async fn wait_all_tasks_stopped_for_test(&self) {
            timeout(crate::testing::WAIT, self.stopped_watcher_for_test())
                .await
                .expect("proxy tasks did not stop");
        }

        fn stopped_watcher_for_test(&self) -> impl Future<Output = ()> + Send + 'static {
            let mut live = self.test_hooks.live_tasks.subscribe();
            async move {
                while *live.borrow_and_update() > 0 {
                    if live.changed().await.is_err() {
                        break;
                    }
                }
            }
        }

        fn accept_entries_for_test(&self) -> usize {
            *self.test_hooks.accept_entries.borrow()
        }

        async fn wait_accept_entries_for_test(&self, target: usize) {
            let mut entries = self.test_hooks.accept_entries.subscribe();
            timeout(crate::testing::WAIT, async {
                while *entries.borrow_and_update() < target {
                    entries.changed().await.expect("accept_entries watch open");
                }
            })
            .await
            .expect("listener did not reach accept");
        }

        fn accepted_count_for_test(&self) -> usize {
            self.test_hooks.accepted_count.load(Ordering::SeqCst)
        }

        fn available_permits_for_test(&self) -> usize {
            self.permits.available_permits()
        }

        fn set_resolution_for_test(&self, name: &str, addresses: Vec<IpAddr>) {
            self.router.test_resolver.write().insert(
                name.to_ascii_lowercase(),
                TestResolution::Addresses(addresses),
            );
        }

        fn set_resolution_error_for_test(&self, name: &str, kind: io::ErrorKind) {
            self.router
                .test_resolver
                .write()
                .insert(name.to_ascii_lowercase(), TestResolution::Error(kind));
        }

        fn set_resolution_pending_for_test(&self, name: &str) {
            self.router
                .test_resolver
                .write()
                .insert(name.to_ascii_lowercase(), TestResolution::Pending);
        }

        fn lookups_for_test(&self, name: &str) -> usize {
            self.test_hooks
                .lookups
                .lock()
                .iter()
                .filter(|seen| seen.eq_ignore_ascii_case(name))
                .count()
        }

        fn total_lookups_for_test(&self) -> usize {
            self.test_hooks.lookups.lock().len()
        }

        fn pause_next_connect_after_policy_for_test(
            &self,
        ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            *self.test_hooks.after_policy_pause.lock() = Some((entered_tx, release_rx));
            (entered_rx, release_tx)
        }

        fn pause_next_connect_before_resolved_for_test(
            &self,
        ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            *self.test_hooks.before_resolved_pause.lock() = Some((entered_tx, release_rx));
            (entered_rx, release_tx)
        }

        fn try_acquire_permits_for_test(
            &self,
            n: u32,
        ) -> Result<OwnedSemaphorePermit, TryAcquireError> {
            self.permits.clone().try_acquire_many_owned(n)
        }

        async fn acquire_permits_for_test(
            &self,
            n: u32,
        ) -> Result<OwnedSemaphorePermit, AcquireError> {
            self.permits.clone().acquire_many_owned(n).await
        }

        fn accepted_keepalives_for_test(&self) -> Vec<SocketKeepaliveSnapshot> {
            self.test_hooks.accepted_keepalives.lock().clone()
        }

        fn direct_keepalives_for_test(&self) -> Vec<SocketKeepaliveSnapshot> {
            self.test_hooks.direct_keepalives.lock().clone()
        }

        fn tunnel_keepalives_for_test(&self) -> Vec<(Option<Duration>, Option<Duration>)> {
            self.test_hooks.tunnel_keepalives.lock().clone()
        }

        async fn bind_routed_with_summary_interval_for_test(
            routes: Vec<(String, ProxyRoute)>,
            bind: SocketAddr,
            bypass_loopback: bool,
            summary_interval: Duration,
        ) -> io::Result<ConnectProxy> {
            Self::bind_routed_inner(routes, bind, bypass_loopback, summary_interval).await
        }

        fn set_connect_timeout_for_test(&self, duration: Duration) {
            *self.test_hooks.connect_timeout.lock() = Some(duration);
        }

        fn set_session_timeout_for_test(&self, duration: Duration) {
            *self.test_hooks.session_timeout.lock() = Some(duration);
        }

        fn advance_rate_limit_clock_for_test(&self, delta: Duration) {
            let ms = u64::try_from(delta.as_millis()).unwrap_or(u64::MAX);
            self.metrics
                .rate_limit_offset_ms
                .fetch_add(ms, Ordering::Relaxed);
        }

        fn active_connections_for_test(&self) -> usize {
            self.metrics.active_connections()
        }

        fn summary_ticks_for_test(&self) -> u64 {
            self.metrics.summary_ticks.load(Ordering::Acquire)
        }

        fn connections_finished_for_test(&self) -> u64 {
            self.metrics.connections_finished.load(Ordering::Acquire)
        }

        fn pause_next_client_write_for_test(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            *self.test_hooks.next_client_write.lock() =
                Some(NextClientWrite::Pause(entered_tx, release_rx));
            (entered_rx, release_tx)
        }

        fn fail_next_client_write_for_test(&self, kind: io::ErrorKind) {
            *self.test_hooks.next_client_write.lock() = Some(NextClientWrite::Fail(kind));
        }
    }

    fn host_cidr(addr: IpAddr) -> Cidr {
        Cidr {
            addr,
            prefix: if addr.is_ipv4() { 32 } else { 128 },
        }
    }

    fn loopback() -> SocketAddr {
        "127.0.0.1:0".parse().unwrap()
    }

    async fn probe_head(proxy: &ConnectProxy, target: &str, headers: &str) -> (Vec<u8>, TcpStream) {
        let mut stream = TcpStream::connect(proxy.local_addr()).await.unwrap();
        let request = format!(
            "GET {target} HTTP/1.1\r\nHost: {}\r\n{headers}\r\n",
            proxy.local_addr()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let head = timeout(WAIT, read_head(&mut stream))
            .await
            .unwrap()
            .unwrap();
        (head, stream)
    }

    async fn expect_probe_bad(proxy: &ConnectProxy, request: &str) {
        let mut stream = TcpStream::connect(proxy.local_addr()).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let head = timeout(WAIT, read_head(&mut stream))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head), 400);
        let headers = headers_of(&head);
        assert!(headers.contains(&"content-length: 0".to_owned()));
        assert!(headers.contains(&"connection: close".to_owned()));
        let mut byte = [0];
        assert_eq!(
            timeout(WAIT, stream.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn probe_healthy_ipv4_and_ipv6() {
        let v4 = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        assert!(timeout(WAIT, v4.probe_listener()).await.unwrap().unwrap());
        assert!(timeout(WAIT, v4.probe_listener()).await.unwrap().unwrap());
        let v6 = ConnectProxy::bind(Vec::new(), "[::1]:0".parse().unwrap())
            .await
            .unwrap();
        assert!(timeout(WAIT, v6.probe_listener()).await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn probe_closed_and_capacity_are_inconclusive_or_aborted() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        proxy.wait_accept_entries_for_test(1).await;
        let held = proxy
            .try_acquire_permits_for_test((MAX_CONNECTIONS - 1) as u32)
            .unwrap();
        let accepted = proxy.accepted_count_for_test();
        let binds = proxy.bind_attempts_for_test();
        assert_eq!(
            timeout(WAIT, proxy.probe_listener())
                .await
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(proxy.accepted_count_for_test(), accepted);
        assert_eq!(proxy.bind_attempts_for_test(), binds);
        drop(held);
        assert!(timeout(WAIT, proxy.probe_listener())
            .await
            .unwrap()
            .unwrap());
        proxy.shut_down_for_test();
        assert_eq!(
            proxy.probe_listener().await.unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
    }

    #[tokio::test]
    async fn probe_restart_lock_and_recovery() {
        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        let (entered, release) = proxy.pause_next_restart_before_bind_for_test();
        let restarting = tokio::spawn({
            let proxy = Arc::clone(&proxy);
            async move { proxy.restart_listener().await }
        });
        timeout(WAIT, entered).await.unwrap().unwrap();
        assert_eq!(
            timeout(WAIT, proxy.probe_listener())
                .await
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        release.send(()).unwrap();
        timeout(WAIT, restarting).await.unwrap().unwrap().unwrap();
        assert!(timeout(WAIT, proxy.probe_listener())
            .await
            .unwrap()
            .unwrap());
    }

    #[tokio::test]
    async fn probe_page_forms_close_without_routing() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        for target in [
            PROBE_PATH.to_owned(),
            format!("http://{}{PROBE_PATH}", proxy.local_addr()),
        ] {
            let (head, mut stream) = probe_head(&proxy, &target, "X-Chan-Proxy-Nonce: 0000000000000000000000000000000000000000000000000000000000000000\r\nConnection: close\r\n").await;
            assert_eq!(status_of(&head), 200);
            assert!(headers_of(&head)
                .iter()
                .any(|h| h.starts_with("x-chan-proxy-mac: ")));
            let mut byte = [0];
            assert_eq!(
                timeout(WAIT, stream.read(&mut byte))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
        }
        assert_eq!(proxy.bind_attempts_for_test(), 0);
    }

    #[tokio::test]
    async fn probe_bad_local_requests_are_closed_without_body_wait() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        assert!(proxy.probe_listener().await.unwrap());
        for headers in [
            "Connection: close\r\n",
            "X-Chan-Proxy-Nonce: zz\r\nConnection: close\r\n",
            "X-Chan-Proxy-Nonce: 0000000000000000000000000000000000000000000000000000000000000000\r\nX-Chan-Proxy-Nonce: 0000000000000000000000000000000000000000000000000000000000000000\r\n",
            "X-Chan-Proxy-Nonce: 0000000000000000000000000000000000000000000000000000000000000000\r\nContent-Length: 1\r\n",
            "X-Chan-Proxy-Nonce: 0000000000000000000000000000000000000000000000000000000000000000\r\nUpgrade: websocket\r\nConnection: upgrade\r\n",
        ] {
            let (head, mut stream) = probe_head(&proxy, PROBE_PATH, headers).await;
            assert_eq!(status_of(&head), 400);
            let mut byte = [0];
            assert_eq!(timeout(WAIT, stream.read(&mut byte)).await.unwrap().unwrap(), 0);
        }
        let nonce = "0000000000000000000000000000000000000000000000000000000000000000";
        expect_probe_bad(
            &proxy,
            &format!(
                "GET {PROBE_PATH}?query=1 HTTP/1.1\r\nHost: {}\r\nX-Chan-Proxy-Nonce: {nonce}\r\nConnection: close\r\n\r\n",
                proxy.local_addr()
            ),
        )
        .await;
        expect_probe_bad(
            &proxy,
            &format!(
                "GET {PROBE_PATH} HTTP/1.0\r\nHost: {}\r\nX-Chan-Proxy-Nonce: {nonce}\r\n\r\n",
                proxy.local_addr()
            ),
        )
        .await;
        expect_probe_bad(&proxy, &format!("POST {PROBE_PATH} HTTP/1.1\r\nHost: {}\r\nX-Chan-Proxy-Nonce: {nonce}\r\nContent-Length: 0\r\n\r\n", proxy.local_addr())).await;
        expect_probe_bad(&proxy, &format!("GET {PROBE_PATH} HTTP/1.1\r\nHost: 127.0.0.1:1\r\nX-Chan-Proxy-Nonce: {nonce}\r\n\r\n")).await;
        expect_probe_bad(&proxy, &format!("GET http://{}{PROBE_PATH} HTTP/1.1\r\nHost: 127.0.0.1:1\r\nX-Chan-Proxy-Nonce: {nonce}\r\n\r\n", proxy.local_addr())).await;
        expect_probe_bad(&proxy, &format!("GET {PROBE_PATH} HTTP/1.1\r\nHost: {}\r\nX-Chan-Proxy-Nonce: {nonce}\r\nTransfer-Encoding: chunked\r\n\r\n", proxy.local_addr())).await;
    }

    #[tokio::test]
    async fn probe_does_not_interrupt_existing_connect() {
        let target = TcpListener::bind(loopback()).await.unwrap();
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let (mut client, mut upstream) =
            open_direct_at(&proxy, &target.local_addr().unwrap().to_string(), &target).await;
        ping(&mut client, &mut upstream).await;
        assert!(timeout(WAIT, proxy.probe_listener())
            .await
            .unwrap()
            .unwrap());
        ping(&mut client, &mut upstream).await;
    }

    #[tokio::test]
    async fn probe_does_not_interrupt_tunnel_connect() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let proxy = ConnectProxy::bind(vec![a], loopback()).await.unwrap();
        let mut client = send_connect(&proxy, &format!("{B_ADDR}:{}", listener.port())).await;
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head), 200);
        let mut upstream = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        ping(&mut client, &mut upstream).await;
        assert!(timeout(WAIT, proxy.probe_listener())
            .await
            .unwrap()
            .unwrap());
        ping(&mut client, &mut upstream).await;
    }

    #[tokio::test]
    async fn probe_path_for_another_authority_is_forwarded() {
        let upstream = TcpListener::bind(loopback()).await.unwrap();
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        let request = format!(
            "GET http://{}{PROBE_PATH} HTTP/1.1\r\nHost: {}\r\n\r\n",
            upstream.local_addr().unwrap(),
            upstream.local_addr().unwrap()
        );
        client.write_all(request.as_bytes()).await.unwrap();
        let (mut remote, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
        let head = timeout(WAIT, read_head(&mut remote))
            .await
            .unwrap()
            .unwrap();
        assert!(head.starts_with(format!("GET {PROBE_PATH} HTTP/1.1\r\n").as_bytes()));
        remote
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head), 204);
    }

    struct ProbeChild(Child);

    impl Drop for ProbeChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn probe_child(addr: SocketAddr, mode: &str, response: &[u8]) -> ProbeChild {
        let encoded: String = response.iter().map(|byte| format!("{byte:02x}")).collect();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "proxy::tests::probe_foreign_child_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("CHAN_PROXY_PROBE_CHILD_MODE", mode)
            .env("CHAN_PROXY_PROBE_CHILD_ADDR", addr.to_string())
            .env("CHAN_PROXY_PROBE_CHILD_RESPONSE", encoded)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.as_mut().unwrap();
        let mut lines = std::io::BufReader::new(stdout);
        loop {
            let mut line = String::new();
            assert!(
                lines.read_line(&mut line).unwrap() > 0,
                "child exited before binding"
            );
            if line.contains("READY ") {
                assert!(line.contains(&format!("READY {}", child.id())));
                break;
            }
        }
        assert_ne!(child.id(), std::process::id());
        ProbeChild(child)
    }

    #[test]
    #[ignore = "started by the foreign-listener tests with an explicit mode"]
    fn probe_foreign_child_helper() {
        let mode = std::env::var("CHAN_PROXY_PROBE_CHILD_MODE").expect("child mode");
        let addr: SocketAddr = std::env::var("CHAN_PROXY_PROBE_CHILD_ADDR")
            .unwrap()
            .parse()
            .unwrap();
        let listener = std::net::TcpListener::bind(addr).unwrap();
        println!("READY {}", std::process::id());
        std::io::stdout().flush().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut bytes = Vec::new();
        let mut byte = [0];
        while bytes.len() <= 256 && !bytes.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).unwrap() == 0 {
                break;
            }
            bytes.push(byte[0]);
        }
        match mode.as_str() {
            "silent" => {
                let _ = stream.read(&mut byte);
            }
            "replay" => {
                let encoded = std::env::var("CHAN_PROXY_PROBE_CHILD_RESPONSE").unwrap();
                let response: Vec<u8> = encoded
                    .as_bytes()
                    .chunks_exact(2)
                    .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                    .collect();
                stream.write_all(&response).unwrap();
            }
            _ => panic!("unknown child mode"),
        }
    }

    #[tokio::test]
    async fn probe_dead_listener_and_foreign_silent_child() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        assert!(proxy.probe_listener().await.unwrap());
        proxy.kill_listener_for_test().await;
        let result = timeout(WAIT, proxy.probe_listener()).await.unwrap();
        assert!(result.is_err());
        let child = probe_child(proxy.local_addr(), "silent", &[]);
        assert!(timeout(Duration::from_millis(250), proxy.probe_listener())
            .await
            .is_err());
        drop(child);
        timeout(WAIT, proxy.restart_listener())
            .await
            .unwrap()
            .unwrap();
        assert!(timeout(WAIT, proxy.probe_listener())
            .await
            .unwrap()
            .unwrap());
    }

    #[tokio::test]
    async fn probe_replayed_mac_from_foreign_child_is_false() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let (old_response, _) = probe_head(&proxy, PROBE_PATH, "X-Chan-Proxy-Nonce: 0000000000000000000000000000000000000000000000000000000000000000\r\nConnection: close\r\n").await;
        assert_eq!(status_of(&old_response), 200);
        proxy.kill_listener_for_test().await;
        let child = probe_child(proxy.local_addr(), "replay", &old_response);
        assert!(!timeout(WAIT, proxy.probe_listener())
            .await
            .unwrap()
            .unwrap());
        drop(child);
    }

    #[tokio::test]
    async fn probe_relay_through_old_accepted_connection_is_false() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        assert!(proxy.probe_listener().await.unwrap());
        let count = proxy.accepted_count_for_test();
        let mut old = TcpStream::connect(proxy.local_addr()).await.unwrap();
        timeout(WAIT, async {
            while proxy.accepted_count_for_test() == count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        proxy.kill_listener_for_test().await;
        let fake = TcpListener::bind(proxy.local_addr()).await.unwrap();
        let relay = tokio::spawn(async move {
            let (mut incoming, _) = fake.accept().await.unwrap();
            let challenge = read_head(&mut incoming).await.unwrap();
            old.write_all(&challenge).await.unwrap();
            let answer = read_head(&mut old).await.unwrap();
            incoming.write_all(&answer).await.unwrap();
        });
        assert!(!timeout(WAIT, proxy.probe_listener())
            .await
            .unwrap()
            .unwrap());
        timeout(WAIT, relay).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn probe_other_instance_cannot_answer_for_this_one() {
        let a = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let b = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        assert!(a.probe_listener().await.unwrap());
        let a_addr = a.local_addr();
        let b_addr = b.local_addr();
        a.kill_listener_for_test().await;
        let fake = TcpListener::bind(a_addr).await.unwrap();
        let relay = tokio::spawn(async move {
            let (mut incoming, _) = fake.accept().await.unwrap();
            let challenge = read_head(&mut incoming).await.unwrap();
            let rewritten = String::from_utf8(challenge)
                .unwrap()
                .replace(&a_addr.to_string(), &b_addr.to_string());
            let mut second = TcpStream::connect(b_addr).await.unwrap();
            second.write_all(rewritten.as_bytes()).await.unwrap();
            let answer = read_head(&mut second).await.unwrap();
            incoming.write_all(&answer).await.unwrap();
        });
        assert!(!timeout(WAIT, a.probe_listener()).await.unwrap().unwrap());
        timeout(WAIT, relay).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn probe_wedged_accept_reaches_caller_deadline() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let (entered, release) = proxy.pause_next_accept_for_test();
        let first = TcpStream::connect(proxy.local_addr()).await.unwrap();
        timeout(WAIT, entered).await.unwrap().unwrap();
        assert!(timeout(Duration::from_millis(250), proxy.probe_listener())
            .await
            .is_err());
        release.send(()).unwrap();
        drop(first);
        assert!(timeout(WAIT, proxy.probe_listener())
            .await
            .unwrap()
            .unwrap());
    }

    #[tokio::test]
    async fn probe_real_full_cap_returns_would_block_without_accept_or_restart() {
        let target = TcpListener::bind(loopback()).await.unwrap();
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let mut pairs = Vec::new();
        for _ in 0..2 {
            pairs.push(
                open_direct_at(&proxy, &target.local_addr().unwrap().to_string(), &target).await,
            );
        }
        // The other occupied slots are simulated with permits so this test
        // runs with the default 256-descriptor limit on macOS.
        let held = proxy
            .try_acquire_permits_for_test((MAX_CONNECTIONS - 3) as u32)
            .unwrap();
        assert_eq!(proxy.accepted_count_for_test(), 2);
        assert_eq!(proxy.available_permits_for_test(), 0);
        let (client, upstream) = &mut pairs[0];
        ping(client, upstream).await;
        let (client, upstream) = &mut pairs[1];
        ping(client, upstream).await;
        let accepted = proxy.accepted_count_for_test();
        let binds = proxy.bind_attempts_for_test();
        assert_eq!(
            timeout(WAIT, proxy.probe_listener())
                .await
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(proxy.accepted_count_for_test(), accepted);
        assert_eq!(proxy.bind_attempts_for_test(), binds);
        drop(held);
        timeout(WAIT, async {
            while proxy.available_permits_for_test() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(timeout(WAIT, proxy.probe_listener())
            .await
            .unwrap()
            .unwrap());
        let (client, upstream) = &mut pairs[0];
        ping(client, upstream).await;
        let (client, upstream) = &mut pairs[1];
        ping(client, upstream).await;
    }

    #[tokio::test]
    async fn loopback_switch_is_read_for_each_keepalive_request() {
        let (target, _server, mut seen) = recording_server("ok").await;
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let mut client = http_client::<Full<Bytes>>(proxy.local_addr()).await;
        let request = || {
            Request::builder()
                .uri(format!("http://{target}/"))
                .body(Full::default())
                .unwrap()
        };
        let first = client.send_request(request()).await.unwrap();
        assert_eq!(first.status(), StatusCode::CREATED);
        first.into_body().collect().await.unwrap();
        seen.recv().await.unwrap();
        proxy.set_loopback_allowed(false);
        let response = client.send_request(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.headers()[header::CONNECTION], "close");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"loopback destination is disabled\n");
        assert!(seen.try_recv().is_err());
        proxy.set_loopback_allowed(true);
        let mut later = http_client::<Full<Bytes>>(proxy.local_addr()).await;
        assert_eq!(
            later.send_request(request()).await.unwrap().status(),
            StatusCode::CREATED
        );
        seen.recv().await.unwrap();
    }

    #[tokio::test]
    async fn own_address_is_refused_for_connect_and_http_forms() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        proxy.set_resolution_for_test("onbox.test", vec![proxy.local_addr().ip()]);
        let port = proxy.local_addr().port();
        for allowed in [true, false] {
            proxy.set_loopback_allowed(allowed);
            for target in [
                format!(
                    "CONNECT {} HTTP/1.1\r\nHost: {}\r\n\r\n",
                    proxy.local_addr(),
                    proxy.local_addr()
                ),
                format!("CONNECT localhost:{port} HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n"),
                format!("CONNECT onbox.test:{port} HTTP/1.1\r\nHost: onbox.test:{port}\r\n\r\n"),
                format!(
                    "GET http://{}/ HTTP/1.1\r\nHost: {}\r\n\r\n",
                    proxy.local_addr(),
                    proxy.local_addr()
                ),
                format!("GET http://localhost:{port}/ HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n"),
                format!(
                    "GET http://onbox.test:{port}/ HTTP/1.1\r\nHost: onbox.test:{port}\r\n\r\n"
                ),
                format!("GET / HTTP/1.1\r\nHost: {}\r\n\r\n", proxy.local_addr()),
                format!("GET / HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n"),
            ] {
                let mut stream = TcpStream::connect(proxy.local_addr()).await.unwrap();
                stream.write_all(target.as_bytes()).await.unwrap();
                let head = timeout(WAIT, read_head(&mut stream))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(status_of(&head), 508, "{target}");
                assert!(headers_of(&head).contains(&"connection: close".to_owned()));
            }
            // Origin-form requests judge literal Host values only with no lookup,
            // so a non-localhost name answers 400 even on the proxy's port.
            let before = proxy.lookups_for_test("onbox.test");
            expect_refusal(
                &proxy,
                &format!("GET / HTTP/1.1\r\nHost: onbox.test:{port}\r\n\r\n"),
                400,
            )
            .await;
            assert_eq!(proxy.lookups_for_test("onbox.test"), before);
        }
    }

    #[tokio::test]
    async fn loopback_switch_refuses_resolved_names_and_address_spellings() {
        for bypass in [false, true] {
            let proxy = if bypass {
                ConnectProxy::bind_routed_with_loopback_bypass(Vec::new(), loopback())
                    .await
                    .unwrap()
            } else {
                ConnectProxy::bind(Vec::new(), loopback()).await.unwrap()
            };
            proxy.set_loopback_allowed(false);
            proxy.set_resolution_for_test("onbox.test", vec!["127.0.0.1".parse().unwrap()]);
            for host in [
                "127.0.0.1",
                "127.0.0.2",
                "localhost",
                "localhost.",
                "onbox.test",
                "[::1]",
                "[::ffff:127.0.0.1]",
                "0.0.0.0",
                "[::]",
            ] {
                let target = format!("GET http://{host}:9/ HTTP/1.1\r\nHost: {host}:9\r\n\r\n");
                let mut stream = TcpStream::connect(proxy.local_addr()).await.unwrap();
                stream.write_all(target.as_bytes()).await.unwrap();
                let head = timeout(WAIT, read_head(&mut stream))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(status_of(&head), 403, "{host}, bypass={bypass}");
            }
            for host in ["2130706433", "0177.0.0.1", "0x7f000001"] {
                proxy.set_resolution_for_test(host, vec!["127.0.0.1".parse().unwrap()]);
                let target = format!("GET http://{host}:9/ HTTP/1.1\r\nHost: {host}:9\r\n\r\n");
                let mut stream = TcpStream::connect(proxy.local_addr()).await.unwrap();
                stream.write_all(target.as_bytes()).await.unwrap();
                let head = timeout(WAIT, read_head(&mut stream))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(status_of(&head), 403, "{host}, bypass={bypass}");
            }
            assert!(timeout(WAIT, proxy.probe_listener())
                .await
                .unwrap()
                .unwrap());
        }
    }

    #[tokio::test]
    async fn websocket_upgrade_to_loopback_is_refused_while_off() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        proxy.set_loopback_allowed(false);
        let request = "GET ws://localhost:9/socket HTTP/1.1\r\nHost: localhost:9\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n";
        let mut stream = TcpStream::connect(proxy.local_addr()).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let head = timeout(WAIT, read_head(&mut stream))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head), 403);
        assert!(headers_of(&head).contains(&"connection: close".to_owned()));
    }

    #[tokio::test]
    async fn refused_loopback_does_not_open_a_direct_socket() {
        let target = TcpListener::bind(loopback()).await.unwrap();
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        proxy.set_loopback_allowed(false);
        let mut client = send_connect(&proxy, &target.local_addr().unwrap().to_string()).await;
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head), 403);
        assert!(timeout(Duration::from_millis(50), target.accept())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn redirected_loopback_request_is_refused_after_switch() {
        let (target, _server) = http_server(|_request: Request<Incoming>| async {
            let mut response = Response::new(Full::new(Bytes::new()));
            *response.status_mut() = StatusCode::FOUND;
            response.headers_mut().insert(
                header::LOCATION,
                HeaderValue::from_static("http://127.0.0.1:9/next"),
            );
            Ok::<_, Infallible>(response)
        })
        .await;
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let mut first = http_client::<Full<Bytes>>(proxy.local_addr()).await;
        let request = Request::builder()
            .uri(format!("http://{target}/"))
            .body(Full::default())
            .unwrap();
        let response = first.send_request(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
        let location = response.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .to_owned();
        response.into_body().collect().await.unwrap();
        proxy.set_loopback_allowed(false);
        let mut redirected = http_client::<Full<Bytes>>(proxy.local_addr()).await;
        let request = Request::builder()
            .uri(location)
            .body(Full::default())
            .unwrap();
        assert_eq!(
            redirected.send_request(request).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn self_target_refuses_at_full_cap_without_a_second_hop() {
        for bypass in [false, true] {
            for form in 0..6 {
                let proxy = if bypass {
                    ConnectProxy::bind_routed_with_loopback_bypass(Vec::new(), loopback())
                        .await
                        .unwrap()
                } else {
                    ConnectProxy::bind(Vec::new(), loopback()).await.unwrap()
                };
                proxy.set_loopback_allowed(false);
                proxy.set_resolution_for_test("onbox.test", vec![proxy.local_addr().ip()]);
                let literal = proxy.local_addr().to_string();
                let name = format!("onbox.test:{}", proxy.local_addr().port());
                let localhost_self = format!("localhost:{}", proxy.local_addr().port());
                let request = match form {
                    0 => format!("CONNECT {literal} HTTP/1.1\r\nHost: {literal}\r\n\r\n"),
                    1 => format!("CONNECT {name} HTTP/1.1\r\nHost: {name}\r\n\r\n"),
                    2 => format!("GET http://{literal}/ HTTP/1.1\r\nHost: {literal}\r\n\r\n"),
                    3 => format!("GET http://{name}/ HTTP/1.1\r\nHost: {name}\r\n\r\n"),
                    4 => format!("GET / HTTP/1.1\r\nHost: {literal}\r\n\r\n"),
                    _ => format!("GET / HTTP/1.1\r\nHost: {localhost_self}\r\n\r\n"),
                };
                let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
                let mut probe = TcpStream::connect(proxy.local_addr()).await.unwrap();
                timeout(WAIT, async {
                    while proxy.accepted_count_for_test() != 2 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                let _held = proxy
                    .try_acquire_permits_for_test(proxy.available_permits_for_test() as u32)
                    .unwrap();
                assert_eq!(proxy.available_permits_for_test(), 0);
                client.write_all(request.as_bytes()).await.unwrap();
                let head = timeout(WAIT, read_head(&mut client))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(status_of(&head), 508, "form={form}, bypass={bypass}");
                assert_eq!(proxy.accepted_count_for_test(), 2);
                let probe_request = format!(
                    "GET {PROBE_PATH} HTTP/1.1\r\nHost: {}\r\nX-Chan-Proxy-Nonce: {}\r\n\r\n",
                    proxy.local_addr(),
                    "0".repeat(64)
                );
                probe.write_all(probe_request.as_bytes()).await.unwrap();
                let head = timeout(WAIT, read_head(&mut probe)).await.unwrap().unwrap();
                assert_eq!(status_of(&head), 200);
                assert_eq!(proxy.accepted_count_for_test(), 2);
            }
        }
    }

    #[tokio::test]
    async fn mapped_tunnel_route_to_loopback_is_refused_while_off() {
        let (tunnel, _peer) = full_route_tunnel().await;
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "mapped".into(),
                mapped(tunnel, vec![host("mapped.chan.invalid", &["127.0.0.1"])]),
            )],
            loopback(),
        )
        .await
        .unwrap();
        proxy.set_loopback_allowed(false);
        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        client
            .write_all(b"CONNECT mapped.chan.invalid:9 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head), 403);
    }

    #[tokio::test]
    async fn probe_request_uses_fresh_nonce_and_no_credentials() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let fake = TcpListener::bind(loopback()).await.unwrap();
        let addr = fake.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut heads = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = fake.accept().await.unwrap();
                heads.push(read_head(&mut stream).await.unwrap());
                stream
                    .write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
            }
            heads
        });
        assert!(!proxy.probe_exchange(addr).await.unwrap());
        assert!(!proxy.probe_exchange(addr).await.unwrap());
        let heads = timeout(WAIT, server).await.unwrap().unwrap();
        let headers: Vec<_> = heads.iter().map(|head| headers_of(head)).collect();
        let nonce = |headers: &Vec<String>| {
            headers
                .iter()
                .find(|h| h.starts_with("x-chan-proxy-nonce: "))
                .unwrap()
                .clone()
        };
        assert_ne!(nonce(&headers[0]), nonce(&headers[1]));
        for (head, headers) in heads.iter().zip(headers.iter()) {
            assert!(head.len() <= 256);
            assert!(headers.iter().all(|h| !h.starts_with("authorization:")
                && !h.starts_with("proxy-authorization:")
                && !h.starts_with("cookie:")));
        }
    }

    #[test]
    fn probe_transcript_vectors_and_rng_failures() {
        let v4: SocketAddr = "127.0.0.1:4660".parse().unwrap();
        let v6: SocketAddr = "[::1]:22136".parse().unwrap();
        assert_eq!(
            probe_endpoint(v4),
            [4, 127, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x12, 0x34]
        );
        assert_eq!(
            probe_endpoint(v6),
            [6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0x56, 0x78]
        );
        let nonce = [0x5a; 32];
        let input = probe_transcript(&nonce, v4, v6);
        assert_eq!(&input[..20], b"chan.proxy.probe.v1\0");
        assert_eq!(&input[20..52], &nonce);
        assert_eq!(&input[52..71], &probe_endpoint(v4));
        assert_eq!(&input[71..90], &probe_endpoint(v6));
        assert_eq!(
            probe_key_with(|_| Err(ring::error::Unspecified))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Other
        );
        assert_eq!(
            probe_nonce_with(|_| Err(ring::error::Unspecified))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Other
        );
    }

    #[tokio::test]
    async fn probe_key_is_instance_local_and_survives_restart() {
        let a = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let b = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let old = a.probe_key.clone();
        let input = probe_transcript(&[0x42; 32], a.local_addr(), b.local_addr());
        let b_tag = hmac::sign(&b.probe_key, &input);
        assert!(hmac::verify(&a.probe_key, &input, b_tag.as_ref()).is_err());
        assert!(!Arc::ptr_eq(&a.probe_key, &b.probe_key));
        timeout(WAIT, a.restart_listener()).await.unwrap().unwrap();
        assert!(Arc::ptr_eq(&old, &a.probe_key));
        assert!(a.probe_listener().await.unwrap());
        assert!(!format!("{a:?}").contains("probe_key"));
    }

    #[test]
    fn probe_response_requires_one_bounded_authenticated_head() {
        let key = probe_key(&SystemRandom::new()).unwrap();
        let nonce = [0x42; 32];
        let server: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let client: SocketAddr = "127.0.0.1:5678".parse().unwrap();
        let tag = hmac::sign(&key, &probe_transcript(&nonce, server, client));
        let good = format!("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\nX-Chan-Proxy-Mac: {}\r\n\r\n", hex_encode(tag.as_ref()));
        let valid = |bytes: &[u8]| probe_response_valid(bytes, &key, &nonce, server, client);
        assert!(valid(good.as_bytes()));
        assert!(!probe_response_valid(
            good.as_bytes(),
            &key,
            &nonce,
            server,
            "127.0.0.1:5679".parse().unwrap()
        ));
        assert!(!probe_response_valid(
            good.as_bytes(),
            &key,
            &[0x43; 32],
            server,
            client
        ));
        for bad in [
            good.replace("200 OK", "403 Forbidden"),
            good.replace("Content-Length: 0", "Content-Length: 1"),
            good.replace("Content-Length: 0\r\n", ""),
            good.replace("Connection: close", "Connection: keep-alive"),
            good.replace("Connection: close\r\n", ""),
            good.replace("X-Chan-Proxy-Mac:", "X-Chan-Proxy-Mac: z"),
            good.replace("\r\n\r\n", "\r\nContent-Length: 0\r\n\r\n"),
            good.replace("\r\n\r\n", "\r\nTransfer-Encoding: chunked\r\n\r\n"),
            good.replace("\r\n", "\n"),
            format!("{good}x"),
        ] {
            assert!(!valid(bad.as_bytes()));
        }
        let padded = format!(
            "{}X-Pad: {}\r\n\r\n",
            &good[..good.len() - 2],
            "x".repeat(512 - good.len() - 9)
        );
        assert_eq!(padded.len(), 512);
        assert!(valid(padded.as_bytes()));
        assert!(!valid(format!("{padded}x").as_bytes()));
    }

    #[tokio::test]
    async fn probe_partial_and_oversized_answers_are_false() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        assert!(proxy.probe_listener().await.unwrap());
        proxy.kill_listener_for_test().await;
        let fake = TcpListener::bind(proxy.local_addr()).await.unwrap();
        let responses: [&[u8]; 4] = [
            b"",
            b"HTTP/1.1 200",
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            &[b'x'; 512],
        ];
        for (i, response) in responses.into_iter().enumerate() {
            let answer = async {
                let (mut incoming, _) = fake.accept().await.unwrap();
                read_head(&mut incoming).await.unwrap();
                incoming.write_all(response).await.unwrap();
            };
            let (result, ()) =
                timeout(WAIT, async { tokio::join!(proxy.probe_listener(), answer) })
                    .await
                    .unwrap();
            if i == 0 {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            } else {
                assert!(!result.unwrap());
            }
        }
        let answer = async {
            let (mut incoming, _) = fake.accept().await.unwrap();
            read_head(&mut incoming).await.unwrap();
            incoming.write_all(&[b'x'; 513]).await.unwrap();
            std::future::pending::<()>().await;
        };
        let (result, _) =
            tokio::join!(timeout(WAIT, proxy.probe_listener()), timeout(WAIT, answer));
        assert!(!result.unwrap().unwrap());
    }

    #[tokio::test]
    async fn probe_cancellation_releases_restart_lock() {
        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        assert!(proxy.probe_listener().await.unwrap());
        proxy.kill_listener_for_test().await;
        let fake = TcpListener::bind(proxy.local_addr()).await.unwrap();
        let pending = tokio::spawn({
            let proxy = Arc::clone(&proxy);
            async move { proxy.probe_listener().await }
        });
        let (mut incoming, _) = timeout(WAIT, fake.accept()).await.unwrap().unwrap();
        read_head(&mut incoming).await.unwrap();
        assert_eq!(
            timeout(WAIT, proxy.probe_listener())
                .await
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        pending.abort();
        let _ = pending.await;
        drop((incoming, fake));
        timeout(WAIT, proxy.restart_listener())
            .await
            .unwrap()
            .unwrap();
        assert!(timeout(WAIT, proxy.probe_listener())
            .await
            .unwrap()
            .unwrap());
    }

    type EventFields = Vec<(String, String)>;

    #[derive(Clone, Default)]
    struct ProxyEvents(Arc<Mutex<Vec<EventFields>>>);

    impl tracing::Subscriber for ProxyEvents {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            struct Fields(Vec<(String, String)>);
            impl tracing::field::Visit for Fields {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
                    self.0.push((field.name().into(), format!("{value:?}")));
                }
            }
            let mut fields = Fields(Vec::new());
            event.record(&mut fields);
            fields
                .0
                .push(("event_target".into(), event.metadata().target().into()));
            self.0.lock().push(fields.0);
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Open a connection to the proxy and send a CONNECT for `target`,
    /// with the headers a browser or reqwest sends along.
    async fn send_connect(proxy: &ConnectProxy, target: &str) -> TcpStream {
        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        let request = format!(
            "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Connection: keep-alive\r\n\
             Proxy-Authorization: Basic Zm9vOmJhcg==\r\nUser-Agent: test\r\n\r\n"
        );
        client.write_all(request.as_bytes()).await.unwrap();
        client
    }

    /// A message head, read one byte at a time up to the blank line so
    /// what follows is left to the test. `None` when the other side
    /// closed before sending one.
    async fn read_head<S: AsyncRead + Unpin>(from: &mut S) -> Option<Vec<u8>> {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match from.read(&mut byte).await {
                Ok(0) | Err(_) => return None,
                Ok(_) => head.push(byte[0]),
            }
            if head.ends_with(b"\r\n\r\n") {
                return Some(head);
            }
            assert!(head.len() < MAX_HEAD, "the head never ended");
        }
    }

    /// The status of a response head; hyper answers in the version the
    /// request spoke.
    fn status_of(head: &[u8]) -> u16 {
        let text = std::str::from_utf8(head).unwrap();
        let line = text.lines().next().unwrap();
        assert!(
            line.starts_with("HTTP/1.1 ") || line.starts_with("HTTP/1.0 "),
            "{line:?}"
        );
        line[9..12].parse().unwrap()
    }

    /// The head's header lines as `name: value`, the name lower-cased
    /// since names are case-insensitive and hyper writes them in lower
    /// case, the value as sent.
    fn headers_of(head: &[u8]) -> Vec<String> {
        std::str::from_utf8(head)
            .unwrap()
            .lines()
            .skip(1)
            .filter(|line| !line.is_empty())
            .map(|line| match line.split_once(':') {
                Some((name, value)) => format!("{}: {}", name.to_ascii_lowercase(), value.trim()),
                None => line.to_owned(),
            })
            .collect()
    }

    /// Send `request` and expect the refusal `status`, after which the
    /// proxy closes the connection.
    async fn expect_refusal(proxy: &ConnectProxy, request: &str, status: u16) {
        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .expect("a refusal carries a status line");
        assert_eq!(
            status_of(&head),
            status,
            "{:?}",
            String::from_utf8_lossy(&head)
        );
        let headers = headers_of(&head);
        assert!(
            headers.contains(&"connection: close".to_owned()),
            "{headers:?}"
        );
        assert!(
            headers.contains(&"content-length: 0".to_owned()),
            "{headers:?}"
        );
        let mut rest = [0u8; 16];
        assert_eq!(
            timeout(WAIT, client.read(&mut rest))
                .await
                .unwrap()
                .unwrap(),
            0,
            "the proxy closes after a refusal"
        );
    }

    /// Exchange a request and a reply through an established connection,
    /// then close the client and see the close reach the other end.
    async fn exchange<S: AsyncReadExt + AsyncWriteExt + Unpin>(
        mut client: TcpStream,
        mut server: S,
    ) {
        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        timeout(WAIT, server.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"ping");
        server.write_all(b"pong").await.unwrap();
        timeout(WAIT, client.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"pong");
        drop(client);
        assert_eq!(
            timeout(WAIT, server.read(&mut buf)).await.unwrap().unwrap(),
            0,
            "the client's close reaches the destination"
        );
    }

    /// A hyper server on loopback answering every request with
    /// `handler`, until the task is dropped.
    async fn http_server<F, Fut, B>(handler: F) -> (SocketAddr, JoinHandle<()>)
    where
        F: Fn(Request<Incoming>) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<Response<B>, Infallible>> + Send + 'static,
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let listener = TcpListener::bind(loopback()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let handler = handler.clone();
                tokio::spawn(async move {
                    let _ = server::Builder::new()
                        .serve_connection(TokioIo::new(socket), service_fn(handler))
                        .await;
                });
            }
        });
        (addr, task)
    }

    /// A hyper client connection to `addr`, its driver spawned.
    async fn http_client<B>(addr: SocketAddr) -> client::SendRequest<B>
    where
        B: Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let socket = TcpStream::connect(addr).await.unwrap();
        let (sender, connection) = client::handshake(TokioIo::new(socket)).await.unwrap();
        tokio::spawn(connection);
        sender
    }

    /// What a test server saw of a request.
    struct Seen {
        method: Method,
        uri: Uri,
        headers: HeaderMap,
    }

    /// A server that records each request and answers 201 with a header
    /// and a body of its own.
    async fn recording_server(
        body: &'static str,
    ) -> (SocketAddr, JoinHandle<()>, mpsc::UnboundedReceiver<Seen>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (addr, task) = http_server(move |request: Request<Incoming>| {
            let tx = tx.clone();
            async move {
                tx.send(Seen {
                    method: request.method().clone(),
                    uri: request.uri().clone(),
                    headers: request.headers().clone(),
                })
                .unwrap();
                let mut response = Response::new(Full::new(Bytes::from_static(body.as_bytes())));
                *response.status_mut() = StatusCode::CREATED;
                response
                    .headers_mut()
                    .insert("x-served-by", HeaderValue::from_static("test server"));
                Ok::<_, Infallible>(response)
            }
        })
        .await;
        (addr, task, rx)
    }

    /// A request body of `chunks` frames of `chunk` bytes each, handed
    /// out one per poll with no length stated, so it travels chunked.
    struct Chunks {
        left: usize,
        chunk: usize,
    }

    impl Body for Chunks {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            if self.left == 0 {
                return Poll::Ready(None);
            }
            self.left -= 1;
            let fill = (self.left % 251) as u8;
            Poll::Ready(Some(Ok(Frame::data(Bytes::from(vec![fill; self.chunk])))))
        }

        fn size_hint(&self) -> SizeHint {
            SizeHint::default()
        }
    }

    #[tokio::test]
    async fn connect_to_a_tunnel_address_goes_through_the_tunnel() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let proxy = ConnectProxy::bind(vec![a], loopback()).await.unwrap();

        let mut client = send_connect(&proxy, &format!("{B_ADDR}:{port}")).await;
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut client), listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let server = server.unwrap();
        assert_eq!(server.peer_addr().ip(), A_ADDR.parse::<IpAddr>().unwrap());
        exchange(client, server).await;
    }

    #[tokio::test]
    async fn connect_to_a_bracketed_ipv6_literal_passes_through() {
        let Pair { a, .. } = pair().await;
        let listener = TcpListener::bind("[::1]:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let proxy = ConnectProxy::bind(vec![a], loopback()).await.unwrap();

        let mut client = send_connect(&proxy, &format!("[::1]:{port}")).await;
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut client), listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let (server, from) = server.unwrap();
        assert!(from.ip().is_loopback(), "{from}");
        exchange(client, server).await;
    }

    #[tokio::test]
    async fn connect_outside_allowed_ips_passes_through_without_a_datagram() {
        let key = StaticSecret::random_from_rng(OsRng);
        let peer = PublicKey::from(&StaticSecret::random_from_rng(OsRng));
        let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let probe_at = probe.local_addr().unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let a =
            Tunnel::start_on(config(key, peer, A_ADDR, B_ADDR, probe_at), udp, probe_at).unwrap();
        let listener = TcpListener::bind(loopback()).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let proxy = ConnectProxy::bind(vec![a], loopback()).await.unwrap();

        let mut client = send_connect(&proxy, &format!("127.0.0.1:{port}")).await;
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut client), listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        exchange(client, server.unwrap().0).await;
        tokio::time::sleep(2 * TICK).await;
        let mut buf = [0u8; 256];
        assert!(
            probe.try_recv_from(&mut buf).is_err(),
            "a pass-through must send nothing to the peer"
        );

        // The control: a destination inside AllowedIPs does reach the
        // endpoint, as the handshake initiation that precedes its SYN.
        let _pending = send_connect(&proxy, &format!("{B_ADDR}:80")).await;
        let (len, _) = timeout(WAIT, probe.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(len, 148, "a handshake initiation");
        assert_eq!(&buf[..4], &[1, 0, 0, 0]);
    }

    #[tokio::test]
    async fn two_tunnels_route_by_destination() {
        let first = pair_at("10.7.0.1", "10.7.0.2").await;
        let second = pair_at("10.8.0.1", "10.8.0.2").await;
        let mut first_listener = first.b.listen(0).unwrap();
        let mut second_listener = second.b.listen(0).unwrap();
        let proxy = ConnectProxy::bind(vec![first.a, second.a], loopback())
            .await
            .unwrap();

        let target = format!("10.8.0.2:{}", second_listener.port());
        let mut client = send_connect(&proxy, &target).await;
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut client), second_listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let server = server.unwrap();
        assert_eq!(
            server.peer_addr().ip(),
            "10.8.0.1".parse::<IpAddr>().unwrap()
        );
        exchange(client, server).await;

        let target = format!("10.7.0.2:{}", first_listener.port());
        let mut client = send_connect(&proxy, &target).await;
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut client), first_listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let server = server.unwrap();
        assert_eq!(
            server.peer_addr().ip(),
            "10.7.0.1".parse::<IpAddr>().unwrap()
        );
        exchange(client, server).await;
    }

    #[tokio::test]
    async fn an_absolute_form_get_is_forwarded_in_origin_form() {
        let (server, _server_task, mut seen) = recording_server("hello from the server").await;
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let mut client = http_client::<Full<Bytes>>(proxy.local_addr()).await;

        let request = Request::builder()
            .method(Method::GET)
            .uri(format!("http://{server}/path/to?q=1"))
            // A Host that is not the target's authority: the proxy sends
            // the authority, as RFC 7230 has it.
            .header(header::HOST, "elsewhere.invalid")
            .header("proxy-connection", "keep-alive")
            .header("proxy-authorization", "Basic Zm9vOmJhcg==")
            .header(header::CONNECTION, "x-hop, keep-alive")
            .header("x-hop", "one hop only")
            .header("x-end-to-end", "kept")
            .body(Full::default())
            .unwrap();
        let response = timeout(WAIT, client.send_request(request))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.headers()["x-served-by"], "test server");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"hello from the server");

        let saw = seen.recv().await.unwrap();
        assert_eq!(saw.method, Method::GET);
        assert_eq!(saw.uri.to_string(), "/path/to?q=1");
        assert!(saw.uri.scheme().is_none() && saw.uri.authority().is_none());
        assert_eq!(saw.headers[header::HOST], server.to_string());
        assert_eq!(saw.headers["x-end-to-end"], "kept");
        for hop in [
            "proxy-connection",
            "proxy-authorization",
            "x-hop",
            "keep-alive",
        ] {
            assert!(!saw.headers.contains_key(hop), "{hop} crossed the hop");
        }
    }

    #[tokio::test]
    async fn two_requests_on_one_connection_reach_their_own_servers() {
        let (first, _first_task, first_seen) = recording_server("first").await;
        let (second, _second_task, second_seen) = recording_server("second").await;
        let servers = [first, second];
        let mut seen = [first_seen, second_seen];
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let mut client = http_client::<Full<Bytes>>(proxy.local_addr()).await;

        for (which, body) in [(0, "first"), (1, "second"), (0, "first")] {
            let server = servers[which];
            let request = Request::builder()
                .uri(format!("http://{server}/{body}"))
                .body(Full::default())
                .unwrap();
            let response = timeout(WAIT, client.send_request(request))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(response.status(), StatusCode::CREATED);
            let got = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(std::str::from_utf8(&got).unwrap(), body);
            let saw = seen[which].recv().await.unwrap();
            assert_eq!(saw.uri.path(), format!("/{body}"));
            assert_eq!(saw.headers[header::HOST], server.to_string());
        }
        assert!(
            client.is_ready(),
            "the client connection to the proxy is still open"
        );
    }

    #[tokio::test]
    async fn a_streamed_post_body_round_trips() {
        let (echo, _echo_task) = http_server(|request: Request<Incoming>| async move {
            assert_eq!(request.method(), Method::POST);
            Ok::<_, Infallible>(Response::new(request.into_body()))
        })
        .await;
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let mut client = http_client::<Chunks>(proxy.local_addr()).await;

        let chunks = 256;
        let chunk = 4096;
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("http://{echo}/upload"))
            .body(Chunks {
                left: chunks,
                chunk,
            })
            .unwrap();
        let response = timeout(WAIT, client.send_request(request))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = timeout(WAIT, response.into_body().collect())
            .await
            .unwrap()
            .unwrap()
            .to_bytes();
        assert_eq!(body.len(), chunks * chunk);
        let expected: Vec<u8> = (0..chunks)
            .flat_map(|i| std::iter::repeat_n(((chunks - 1 - i) % 251) as u8, chunk))
            .collect();
        assert!(body[..] == expected[..], "the echoed body differs");
    }

    /// An absolute-form upgrade with `scheme` in the request target, as a
    /// browser writes one to a proxy, bridged to a server that answers the
    /// handshake by hand.
    async fn upgrade_through_proxy(scheme: &str) {
        let listener = TcpListener::bind(loopback()).await.unwrap();
        let server_at = listener.local_addr().unwrap();
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        let request = format!(
            "GET {scheme}://{server_at}/ws HTTP/1.1\r\nHost: {server_at}\r\nConnection: Upgrade\r\n\
             Upgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        client.write_all(request.as_bytes()).await.unwrap();

        // The server answers the handshake by hand: a 101 and then bytes.
        let (mut server, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        let head = timeout(WAIT, read_head(&mut server))
            .await
            .unwrap()
            .unwrap();
        let text = String::from_utf8(head).unwrap();
        assert!(text.starts_with("GET /ws HTTP/1.1\r\n"), "{text:?}");
        let headers = headers_of(text.as_bytes());
        assert!(
            headers.contains(&"upgrade: websocket".to_owned()),
            "{headers:?}"
        );
        assert!(
            headers.contains(&"connection: upgrade".to_owned()),
            "{headers:?}"
        );
        assert!(
            headers.contains(&"sec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==".to_owned()),
            "{headers:?}"
        );
        server
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                  Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n",
            )
            .await
            .unwrap();

        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head), 101);
        let headers = headers_of(&head);
        assert!(
            headers.contains(&"upgrade: websocket".to_owned()),
            "{headers:?}"
        );
        assert!(
            headers.contains(&"connection: upgrade".to_owned()),
            "{headers:?}"
        );
        assert!(
            headers.contains(&"sec-websocket-accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=".to_owned()),
            "{headers:?}"
        );
        exchange(client, server).await;
    }

    #[tokio::test]
    async fn an_upgrade_is_bridged_end_to_end() {
        upgrade_through_proxy("http").await;
    }

    /// WebKitGTK writes a WebSocket upgrade to a plain origin with the `ws`
    /// scheme in the request target.
    #[tokio::test]
    async fn a_ws_scheme_upgrade_is_bridged_end_to_end() {
        upgrade_through_proxy("ws").await;
    }

    #[tokio::test]
    async fn an_absolute_form_request_to_a_tunnel_address_goes_through_the_tunnel() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let proxy = ConnectProxy::bind(vec![a], loopback()).await.unwrap();
        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        let request =
            format!("GET http://{B_ADDR}:{port}/hello HTTP/1.1\r\nHost: {B_ADDR}:{port}\r\n\r\n");
        client.write_all(request.as_bytes()).await.unwrap();

        // The far end answers a minimal response by hand.
        let mut server = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        assert_eq!(server.peer_addr().ip(), A_ADDR.parse::<IpAddr>().unwrap());
        let head = timeout(WAIT, read_head(&mut server))
            .await
            .unwrap()
            .unwrap();
        let text = String::from_utf8(head).unwrap();
        assert!(text.starts_with("GET /hello HTTP/1.1\r\n"), "{text:?}");
        assert!(
            headers_of(text.as_bytes()).contains(&format!("host: {B_ADDR}:{port}")),
            "{text:?}"
        );
        server
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello")
            .await
            .unwrap();

        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head), 200);
        assert!(
            headers_of(&head).contains(&"content-length: 5".to_owned()),
            "{:?}",
            String::from_utf8_lossy(&head)
        );
        let mut body = [0u8; 5];
        timeout(WAIT, client.read_exact(&mut body))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&body, b"hello");
    }

    #[tokio::test]
    async fn origin_form_and_other_schemes_are_refused_with_400() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        for request in [
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "POST /api HTTP/1.1\r\nHost: 127.0.0.1:1\r\nContent-Length: 0\r\n\r\n",
            "GET https://127.0.0.1:1/ HTTP/1.1\r\nHost: 127.0.0.1:1\r\n\r\n",
            "GET ftp://127.0.0.1:1/ HTTP/1.1\r\nHost: 127.0.0.1:1\r\n\r\n",
            "GET wss://127.0.0.1:1/ HTTP/1.1\r\nHost: 127.0.0.1:1\r\n\r\n",
            "GET http://127.0.0.1:0/ HTTP/1.1\r\nHost: 127.0.0.1:0\r\n\r\n",
            "GET http://127.0.0.1:http/ HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "GET http://::1:1/ HTTP/1.1\r\nHost: [::1]:1\r\n\r\n",
            "GET http://user@127.0.0.1:1/ HTTP/1.1\r\nHost: 127.0.0.1:1\r\n\r\n",
            "OPTIONS * HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        ] {
            expect_refusal(&proxy, request, 400).await;
        }
    }

    #[tokio::test]
    async fn a_forward_to_a_refused_port_answers_502() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let port = {
            let listener = TcpListener::bind(loopback()).await.unwrap();
            listener.local_addr().unwrap().port()
        };
        expect_refusal(
            &proxy,
            &format!("GET http://127.0.0.1:{port}/ HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
            502,
        )
        .await;
    }

    #[tokio::test]
    async fn a_destination_that_closes_before_answering_gives_502() {
        let listener = TcpListener::bind(loopback()).await.unwrap();
        let server_at = listener.local_addr().unwrap();
        let closer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            drop(socket);
        });
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        expect_refusal(
            &proxy,
            &format!("GET http://{server_at}/ HTTP/1.1\r\nHost: {server_at}\r\n\r\n"),
            502,
        )
        .await;
        closer.await.unwrap();
    }

    #[tokio::test]
    async fn bytes_sent_with_a_connect_head_reach_the_destination() {
        let listener = TcpListener::bind(loopback()).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        // A client that does not wait for the 200 before it speaks to the
        // destination; the bytes sit in hyper's buffer until the splice.
        let request =
            format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\nearly");
        client.write_all(request.as_bytes()).await.unwrap();
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut client), listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let (mut server, _) = server.unwrap();
        let mut early = [0u8; 5];
        timeout(WAIT, server.read_exact(&mut early))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&early, b"early");
        exchange(client, server).await;
    }

    #[tokio::test]
    async fn a_malformed_request_is_refused_with_400() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        // A bare IPv6 literal, no port, port 0, an alphabetic port, a
        // version the proxy does not speak, and a non-name host.
        for request in [
            "CONNECT ::1:443 HTTP/1.1\r\n\r\n",
            "CONNECT 127.0.0.1 HTTP/1.1\r\n\r\n",
            "CONNECT 127.0.0.1:0 HTTP/1.1\r\n\r\n",
            "CONNECT 127.0.0.1:https HTTP/1.1\r\n\r\n",
            "CONNECT 127.0.0.1:443 HTTP/2.0\r\n\r\n",
            "CONNECT a/b:443 HTTP/1.1\r\n\r\n",
        ] {
            expect_refusal(&proxy, request, 400).await;
        }
    }

    #[tokio::test]
    async fn an_oversized_head_is_refused_without_a_hang() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        // A head that never ends: past the bound the proxy answers or
        // closes, and either is seen well before the head timeout.
        let head = vec![b'A'; MAX_HEAD + 4096];
        let writer = async {
            // The proxy may close before the whole head is written, in
            // which case the write fails; that is a refusal too.
            let _ = client.write_all(&head).await;
            if let Some(head) = read_head(&mut client).await {
                assert_eq!(status_of(&head), 431);
            }
        };
        timeout(Duration::from_secs(5), writer)
            .await
            .expect("an oversized head is answered or closed");
    }

    #[tokio::test]
    async fn a_refused_connection_answers_502() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        // A port that was just released has nothing listening on it.
        let port = {
            let listener = TcpListener::bind(loopback()).await.unwrap();
            listener.local_addr().unwrap().port()
        };
        let started = std::time::Instant::now();
        expect_refusal(
            &proxy,
            &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
            502,
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// A socket bound but never read by its peer leaves the handshake dark.
    async fn silent_tunnel() -> (Tunnel, UdpSocket) {
        let a_key = StaticSecret::random_from_rng(OsRng);
        let b_key = StaticSecret::random_from_rng(OsRng);
        let a_udp = UdpSocket::bind(loopback()).await.unwrap();
        let silent = UdpSocket::bind(loopback()).await.unwrap();
        let at = silent.local_addr().unwrap();
        let a = Tunnel::start_on(
            config(a_key, PublicKey::from(&b_key), A_ADDR, B_ADDR, at),
            a_udp,
            at,
        )
        .unwrap();
        (a, silent)
    }

    #[tokio::test]
    async fn a_tunnel_without_a_session_refuses_connect_and_forward_after_three_seconds() {
        let (a, _silent) = silent_tunnel().await;
        let proxy = ConnectProxy::bind(vec![a], loopback()).await.unwrap();
        for request in [
            format!("CONNECT {B_ADDR}:80 HTTP/1.1\r\nHost: {B_ADDR}:80\r\n\r\n"),
            format!("GET http://{B_ADDR}:80/ HTTP/1.1\r\nHost: {B_ADDR}:80\r\n\r\n"),
        ] {
            let started = std::time::Instant::now();
            let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
            client.write_all(request.as_bytes()).await.unwrap();
            let head = timeout(Duration::from_secs(5), read_head(&mut client))
                .await
                .expect("a dark tunnel is refused before the outer deadline")
                .unwrap();
            assert_eq!(status_of(&head), 502);
            assert!(started.elapsed() >= Duration::from_secs(3) - TICK);
            assert!(started.elapsed() < Duration::from_secs(5));
        }
    }

    #[tokio::test]
    async fn a_session_established_during_the_wait_connects() {
        let a_key = StaticSecret::random_from_rng(OsRng);
        let b_key = StaticSecret::random_from_rng(OsRng);
        let a_pub = PublicKey::from(&a_key);
        let b_pub = PublicKey::from(&b_key);
        let a_udp = UdpSocket::bind(loopback()).await.unwrap();
        let b_udp = UdpSocket::bind(loopback()).await.unwrap();
        let a_at = a_udp.local_addr().unwrap();
        let b_at = b_udp.local_addr().unwrap();
        let a = Tunnel::start_on(config(a_key, b_pub, A_ADDR, B_ADDR, b_at), a_udp, b_at).unwrap();
        let proxy = ConnectProxy::bind(vec![a], loopback()).await.unwrap();
        let delayed = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let b =
                Tunnel::start_on(config(b_key, a_pub, B_ADDR, A_ADDR, a_at), b_udp, a_at).unwrap();
            let mut listener = b.listen(80).unwrap();
            (b, listener.accept().await.unwrap())
        });
        let mut client = send_connect(&proxy, &format!("{B_ADDR}:80")).await;
        let (head, joined) = timeout(WAIT, async {
            tokio::join!(read_head(&mut client), delayed)
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let (_b, server) = joined.unwrap();
        exchange(client, server).await;
    }

    #[tokio::test]
    async fn a_new_session_keeps_a_pending_connect_past_the_session_deadline() {
        const THIRD_ADDR: &str = "10.7.0.3";
        let a_key = StaticSecret::random_from_rng(OsRng);
        let b_key = StaticSecret::random_from_rng(OsRng);
        let a_pub = PublicKey::from(&a_key);
        let b_pub = PublicKey::from(&b_key);
        let a_udp = UdpSocket::bind(loopback()).await.unwrap();
        let b_udp = UdpSocket::bind(loopback()).await.unwrap();
        let a_at = a_udp.local_addr().unwrap();
        let b_at = b_udp.local_addr().unwrap();
        let mut a_config = config(a_key, b_pub, A_ADDR, B_ADDR, b_at);
        a_config.peer.allowed_ips.push(cidr(THIRD_ADDR));
        let a = Tunnel::start_on(a_config, a_udp, b_at).unwrap();
        let status = a.clone();
        let proxy = ConnectProxy::bind(vec![a], loopback()).await.unwrap();
        let delayed = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Tunnel::start_on(config(b_key, a_pub, B_ADDR, A_ADDR, a_at), b_udp, a_at).unwrap()
        });
        let mut client = send_connect(&proxy, &format!("{THIRD_ADDR}:80")).await;
        let b = delayed.await.unwrap();
        // B discards a SYN for an address it does not own. Its handshake
        // still completes, so the second status read must keep this TCP
        // connect pending under the outer deadline.
        assert!(
            timeout(Duration::from_millis(4500), read_head(&mut client))
                .await
                .is_err(),
            "a live tunnel must not be refused at the session deadline"
        );
        assert!(matches!(
            status.status().handshake,
            crate::HandshakeState::Live(_)
        ));
        drop(client);
        drop(b);
    }

    #[tokio::test]
    async fn a_lost_session_is_refused_after_three_seconds() {
        let events = ProxyEvents::default();
        let dispatch = tracing::Dispatch::new(events.clone());
        let _second = tracing::Dispatch::new(ProxyEvents::default());
        let _subscriber = tracing::dispatcher::set_default(&dispatch);
        let _clock = crate::clock::test_offset_guard();
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(80).unwrap();
        let connecting = tokio::spawn({
            let a = a.clone();
            async move { a.connect(b_port(80)).await.unwrap() }
        });
        let mut server = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        let mut client = timeout(WAIT, connecting).await.unwrap().unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut bytes = [0; 4];
        timeout(WAIT, server.read_exact(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes, b"ping");
        drop(client);
        drop(server);
        drop(listener);
        drop(b);
        crate::clock::advance(Duration::from_secs(181));
        let lost = timeout(WAIT, async {
            loop {
                let status = a.status();
                if let crate::HandshakeState::Lost(age) = status.handshake {
                    break age;
                }
                tokio::time::sleep(TICK).await;
            }
        })
        .await
        .expect("the core drops an expired session");
        assert!(lost >= Duration::from_secs(180));
        let proxy = ConnectProxy::bind(vec![a], loopback()).await.unwrap();
        let started = std::time::Instant::now();
        let mut client = send_connect(&proxy, &format!("{B_ADDR}:80")).await;
        let head = timeout(Duration::from_secs(5), read_head(&mut client))
            .await
            .expect("a lost tunnel is refused before the outer deadline")
            .unwrap();
        assert_eq!(status_of(&head), 502);
        assert!(started.elapsed() >= Duration::from_secs(3) - TICK);
        assert!(started.elapsed() < Duration::from_secs(5));
        let lines = events.0.lock();
        let refusals: Vec<_> = lines
            .iter()
            .filter(|fields| {
                fields.iter().any(|(key, value)| {
                    key == "message"
                        && value
                            .contains("proxy refused a connection through a tunnel with no session")
                })
            })
            .collect();
        assert_eq!(refusals.len(), 1, "{lines:?}");
        for (key, expected) in [
            ("event_target", "chan_wireguard::proxy"),
            ("target", B_ADDR),
            ("route", "tunnel"),
            ("handshake", "Lost("),
        ] {
            assert!(
                refusals[0]
                    .iter()
                    .any(|(field, value)| field == key && value.contains(expected)),
                "{key}: {:?}",
                refusals[0]
            );
        }
        let age = refusals[0]
            .iter()
            .find(|(key, _)| key == "handshake")
            .unwrap()
            .1
            .split_once("Lost(")
            .unwrap()
            .1
            .split_once('s')
            .unwrap()
            .0
            .parse::<f64>()
            .unwrap();
        assert!(age >= 180.0, "{age}");
    }

    #[tokio::test]
    async fn a_mapped_name_without_a_session_gets_the_same_refusal() {
        let (a, _silent) = silent_tunnel().await;
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a, vec![host("gateway.chan.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();
        let started = std::time::Instant::now();
        let mut client = send_connect(&proxy, "gateway.chan.invalid:80").await;
        let head = timeout(Duration::from_secs(5), read_head(&mut client))
            .await
            .expect("a mapped dark tunnel is refused before the outer deadline")
            .unwrap();
        assert_eq!(status_of(&head), 502);
        assert!(started.elapsed() >= SESSION_TIMEOUT - TICK);
    }

    #[tokio::test]
    async fn an_unresolvable_name_answers_502() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        // `.invalid` is reserved never to resolve (RFC 2606).
        expect_refusal(&proxy, "CONNECT nowhere.invalid:443 HTTP/1.0\r\n\r\n", 502).await;
    }

    #[tokio::test]
    async fn bind_refuses_a_non_loopback_address() {
        for bind in ["0.0.0.0:0", "[::]:0", "192.0.2.1:0", "[2001:db8::1]:0"] {
            let err = ConnectProxy::bind(Vec::new(), bind.parse().unwrap())
                .await
                .expect_err(bind);
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bind}");
        }
        // The control: both loopback families bind.
        let v4 = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        assert!(v4.local_addr().ip().is_loopback());
        assert_ne!(v4.local_addr().port(), 0);
        let v6 = ConnectProxy::bind(Vec::new(), "[::1]:0".parse().unwrap())
            .await
            .unwrap();
        assert!(v6.local_addr().ip().is_loopback());
    }

    fn route(tunnel: Tunnel) -> ProxyRoute {
        ProxyRoute {
            tunnel,
            hosts: Vec::new(),
        }
    }

    fn mapped(tunnel: Tunnel, hosts: Vec<HostRoute>) -> ProxyRoute {
        ProxyRoute { tunnel, hosts }
    }

    fn host(name: &str, addresses: &[&str]) -> HostRoute {
        HostRoute {
            name: name.to_owned(),
            addresses: addresses.iter().map(|a| a.parse().unwrap()).collect(),
        }
    }

    /// CONNECT `target` and expect the 200 first, then the tunnel's
    /// listener to hold the connection, from A's tunnel address.
    async fn through_tunnel(proxy: &ConnectProxy, target: &str, listener: &mut crate::Listener) {
        let mut client = send_connect(proxy, target).await;
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .expect("a response head");
        assert_eq!(status_of(&head), 200, "CONNECT {target}");
        let server = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        assert_eq!(
            server.peer_addr().ip(),
            A_ADDR.parse::<IpAddr>().unwrap(),
            "CONNECT {target}"
        );
        exchange(client, server).await;
    }

    // The mapped names below are under `.invalid`, which never resolves
    // (RFC 2606): a request for one that reaches the peer was not looked
    // up, and one that takes the resolver's path is refused with 502.

    #[tokio::test]
    async fn a_mapped_name_goes_through_its_tunnel_without_a_lookup() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a, vec![host("gateway.chan.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();
        for name in ["gateway.chan.invalid", "Gateway.CHAN.Invalid"] {
            through_tunnel(&proxy, &format!("{name}:{port}"), &mut listener).await;
        }
    }

    #[tokio::test]
    async fn a_wildcard_entry_matches_every_label_depth_below_it() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a, vec![host("*.proxy.chan.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();
        for name in [
            "alice--x1.proxy.chan.invalid",
            "a.b.c.proxy.chan.invalid",
            "Alice.PROXY.chan.invalid",
        ] {
            through_tunnel(&proxy, &format!("{name}:{port}"), &mut listener).await;
        }
        // The bare suffix, a name that only ends in the suffix's letters and
        // names with an empty label are not under the wildcard: they take
        // the resolver's path, which `.invalid` fails.
        for name in [
            "proxy.chan.invalid",
            "xproxy.chan.invalid",
            ".proxy.chan.invalid",
            "a..proxy.chan.invalid",
        ] {
            expect_refusal(
                &proxy,
                &format!("CONNECT {name}:{port} HTTP/1.1\r\n\r\n"),
                502,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn an_unmapped_name_still_resolves_on_the_host() {
        let Pair { a, .. } = pair().await;
        let listener = TcpListener::bind(loopback()).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a, vec![host("gateway.chan.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();
        // `localhost` is in no map: it is resolved through the resolver and,
        // being outside every route's AllowedIPs, connected directly.
        proxy.set_resolution_for_test("localhost", vec!["127.0.0.1".parse().unwrap()]);
        let mut client = send_connect(&proxy, &format!("localhost:{port}")).await;
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut client), listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let (server, from) = server.unwrap();
        assert!(from.ip().is_loopback(), "{from}");
        exchange(client, server).await;
    }

    #[tokio::test]
    async fn bind_routed_refuses_an_address_outside_allowed_ips() {
        let Pair { a, b, .. } = pair().await;
        let outside = || {
            mapped(
                a.clone(),
                vec![host("gateway.chan.invalid", &[B_ADDR, "10.9.9.9"])],
            )
        };
        let err = ConnectProxy::bind_routed(vec![("gw".into(), outside())], loopback())
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        assert!(err.to_string().contains("10.9.9.9"), "{err}");

        let proxy = ConnectProxy::bind_routed(vec![("gw".into(), route(a.clone()))], loopback())
            .await
            .unwrap();
        let err = proxy.add_route("other", outside()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        let err = proxy.replace_route("gw", outside()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        assert_eq!(proxy.routes(), 1);
        assert!(
            !proxy.remove_route("other"),
            "a refused add leaves no route"
        );

        // A malformed name is refused the same way, so no entry can stand
        // that no request could match.
        for name in [
            "",
            "*",
            "*.",
            "*chan.invalid",
            "*.*.chan.invalid",
            "gateway.*.invalid",
            "gateway..chan.invalid",
            ".chan.invalid",
            "chan.invalid.",
            "gate way.chan.invalid",
            "gate/way.chan.invalid",
        ] {
            let err = proxy
                .add_route("bad", mapped(a.clone(), vec![host(name, &[B_ADDR])]))
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{name:?}: {err}");
        }
        assert_eq!(proxy.routes(), 1);

        // The control: exact and wildcard entries inside AllowedIPs are
        // taken.
        proxy
            .add_route(
                "good",
                mapped(
                    b,
                    vec![
                        host("gateway.chan.invalid", &[A_ADDR]),
                        host("*.proxy.chan.invalid", &[A_ADDR]),
                    ],
                ),
            )
            .unwrap();
        assert_eq!(proxy.routes(), 2);
    }

    #[tokio::test]
    async fn complete_route_replacement_validates_before_swapping_in_order() {
        let Pair { a, b, .. } = pair().await;
        let proxy = ConnectProxy::bind_routed(vec![("old".into(), route(a.clone()))], loopback())
            .await
            .unwrap();
        let ids = || {
            proxy
                .router
                .table
                .read()
                .routes
                .iter()
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>()
        };
        let duplicate = proxy
            .replace_routes(vec![
                ("same".into(), route(a.clone())),
                ("same".into(), route(b.clone())),
            ])
            .unwrap_err();
        assert_eq!(duplicate.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(ids(), ["old"]);
        let invalid = proxy
            .replace_routes(vec![
                ("first".into(), route(a.clone())),
                (
                    "bad".into(),
                    mapped(a.clone(), vec![host("bad.invalid", &["10.9.9.9"])]),
                ),
            ])
            .unwrap_err();
        assert_eq!(invalid.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            ids(),
            ["old"],
            "a valid prefix must not be published on refusal"
        );
        proxy
            .replace_routes(vec![
                ("second".into(), route(b)),
                ("first".into(), route(a)),
            ])
            .unwrap();
        assert_eq!(ids(), ["second", "first"]);
        proxy.replace_routes(Vec::new()).unwrap();
        assert_eq!(proxy.routes(), 0);
    }

    #[tokio::test]
    async fn a_mapped_name_takes_the_first_address_of_a_family_its_tunnel_has() {
        // A side routes an IPv6 prefix too but holds only an IPv4 address,
        // so a mapped IPv6 address is inside AllowedIPs and of a family A
        // has no address of.
        let a_key = StaticSecret::random_from_rng(OsRng);
        let b_key = StaticSecret::random_from_rng(OsRng);
        let a_pub = PublicKey::from(&a_key);
        let b_pub = PublicKey::from(&b_key);
        let a_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let a_at = a_udp.local_addr().unwrap();
        let b_at = b_udp.local_addr().unwrap();
        let mut a_config = config(a_key, b_pub, A_ADDR, B_ADDR, b_at);
        a_config.peer.allowed_ips.push(crate::config::Cidr {
            addr: "fd00:7::2".parse().unwrap(),
            prefix: 128,
        });
        let a = Tunnel::start_on(a_config, a_udp, b_at).unwrap();
        let b = Tunnel::start_on(config(b_key, a_pub, B_ADDR, A_ADDR, a_at), b_udp, a_at).unwrap();
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let host_listener = TcpListener::bind(loopback()).await.unwrap();
        let host_port = host_listener.local_addr().unwrap().port();
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(
                    a,
                    vec![
                        host("both.chan.invalid", &["fd00:7::2", B_ADDR]),
                        host("localhost", &["fd00:7::2"]),
                    ],
                ),
            )],
            loopback(),
        )
        .await
        .unwrap();

        // The IPv6 address is passed over for the IPv4 one after it.
        through_tunnel(&proxy, &format!("both.chan.invalid:{port}"), &mut listener).await;

        // With no address of a family the tunnel has, a mapped name is
        // refused. `localhost` would resolve on the host and reach the
        // listener there, so the 502 also shows it was never looked up.
        expect_refusal(
            &proxy,
            &format!("CONNECT localhost:{host_port} HTTP/1.1\r\n\r\n"),
            502,
        )
        .await;
        assert!(
            timeout(2 * TICK, host_listener.accept()).await.is_err(),
            "the mapped name never reached the host's own listener"
        );
    }

    /// A port on the host's loopback that nothing listens on, so a
    /// connection there taking the direct path is refused at once.
    async fn released_port() -> u16 {
        let listener = TcpListener::bind(loopback()).await.unwrap();
        listener.local_addr().unwrap().port()
    }

    /// A CONNECT to `127.0.0.1:port`, as a request a refusal is read from.
    fn connect_request(port: u16) -> String {
        format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n")
    }

    // The peer's tunnel address in the live-table tests is 127.0.0.1, so a
    // destination the table does not route takes the direct path to the
    // host's own loopback, where nothing listens on the port: the refusal
    // is immediate and the same on every host, where a private address
    // with no route could hang until the connect deadline.

    #[tokio::test]
    async fn a_route_added_after_bind_carries_the_next_connect() {
        let Pair { a, b, .. } = pair_at(A_ADDR, "127.0.0.1").await;
        let port = released_port().await;
        let mut listener = b.listen(port).unwrap();
        let proxy = ConnectProxy::bind_routed(Vec::new(), loopback())
            .await
            .unwrap();
        assert_eq!(proxy.routes(), 0);
        // With no route the destination is connected directly, and the
        // host refuses it.
        expect_refusal(&proxy, &connect_request(port), 502).await;

        proxy.add_route("gw", route(a.clone())).unwrap();
        assert_eq!(proxy.routes(), 1);
        let mut client = send_connect(&proxy, &format!("127.0.0.1:{port}")).await;
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut client), listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let server = server.unwrap();
        assert_eq!(server.peer_addr().ip(), A_ADDR.parse::<IpAddr>().unwrap());
        exchange(client, server).await;

        // A held id is refused and the table stands.
        let err = proxy.add_route("gw", route(a.clone())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(proxy.routes(), 1);
        let err = ConnectProxy::bind_routed(
            vec![("gw".into(), route(a.clone())), ("gw".into(), route(a))],
            loopback(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
    }

    #[tokio::test]
    async fn a_replaced_route_carries_new_connects_and_old_splices_end_with_their_tunnel() {
        // Two peers at the same tunnel address, told apart by the address
        // each client side connects from.
        let first = pair_at("10.7.0.1", B_ADDR).await;
        let second = pair_at("10.7.0.3", B_ADDR).await;
        let mut first_listener = first.b.listen(0).unwrap();
        let mut second_listener = second.b.listen(0).unwrap();
        let proxy =
            ConnectProxy::bind_routed(vec![("gw".into(), route(first.a.clone()))], loopback())
                .await
                .unwrap();

        let target = format!("{B_ADDR}:{}", first_listener.port());
        let mut old = send_connect(&proxy, &target).await;
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut old), first_listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let mut old_server = server.unwrap();
        assert_eq!(
            old_server.peer_addr().ip(),
            "10.7.0.1".parse::<IpAddr>().unwrap()
        );

        proxy.replace_route("gw", route(second.a.clone())).unwrap();
        assert_eq!(proxy.routes(), 1);
        let target = format!("{B_ADDR}:{}", second_listener.port());
        let mut new = send_connect(&proxy, &target).await;
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut new), second_listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let server = server.unwrap();
        assert_eq!(
            server.peer_addr().ip(),
            "10.7.0.3".parse::<IpAddr>().unwrap()
        );
        exchange(new, server).await;

        // The old splice still moves bytes both ways: the test holds a
        // handle of the first tunnel, so it still runs.
        let mut buf = [0u8; 4];
        old.write_all(b"ping").await.unwrap();
        timeout(WAIT, old_server.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"ping");
        old_server.write_all(b"pong").await.unwrap();
        timeout(WAIT, old.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"pong");

        // Its last handle gone, the first tunnel closes its stack, the
        // splice's tunnel side fails and the proxy closes the client. The
        // far end inside the tunnel is told nothing: a closed tunnel sends
        // no reset.
        drop(first.a);
        let mut rest = [0u8; 8];
        assert_eq!(
            timeout(WAIT, old.read(&mut rest)).await.unwrap().unwrap(),
            0,
            "the client sees the splice end with its tunnel"
        );
    }

    #[tokio::test]
    async fn a_removed_route_falls_back_to_the_direct_path() {
        // A tunnel whose endpoint is a probe socket, so every datagram it
        // sends is seen, routing 127.0.0.1.
        let key = StaticSecret::random_from_rng(OsRng);
        let peer = PublicKey::from(&StaticSecret::random_from_rng(OsRng));
        let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let probe_at = probe.local_addr().unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let tunnel = Tunnel::start_on(
            config(key, peer, A_ADDR, "127.0.0.1", probe_at),
            udp,
            probe_at,
        )
        .unwrap();
        let port = released_port().await;
        let proxy =
            ConnectProxy::bind_routed(vec![("gw".into(), route(tunnel.clone()))], loopback())
                .await
                .unwrap();

        assert!(proxy.remove_route("gw"));
        assert!(!proxy.remove_route("gw"), "the id is gone");
        assert_eq!(proxy.routes(), 0);
        expect_refusal(&proxy, &connect_request(port), 502).await;
        tokio::time::sleep(2 * TICK).await;
        let mut buf = [0u8; 256];
        assert!(
            probe.try_recv_from(&mut buf).is_err(),
            "a removed route sends nothing to its peer"
        );

        // The control: routed, the same destination reaches the endpoint,
        // as the handshake initiation that precedes its SYN.
        proxy.add_route("gw", route(tunnel)).unwrap();
        let _pending = send_connect(&proxy, &format!("127.0.0.1:{port}")).await;
        let (len, _) = timeout(WAIT, probe.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(len, 148, "a handshake initiation");
        assert_eq!(&buf[..4], &[1, 0, 0, 0]);
    }

    #[tokio::test]
    async fn debug_names_the_live_route_count() {
        let Pair { a, b, .. } = pair().await;
        let proxy = ConnectProxy::bind(vec![a, b.clone()], loopback())
            .await
            .unwrap();
        let text = format!("{proxy:?}");
        assert!(text.contains(&proxy.local_addr().to_string()), "{text}");
        assert!(text.contains("routes: 2"), "{text}");
        // `bind` names its routes by their index.
        assert!(proxy.remove_route("1"));
        assert!(format!("{proxy:?}").contains("routes: 1"), "{proxy:?}");
        proxy.add_route("b", route(b)).unwrap();
        assert!(format!("{proxy:?}").contains("routes: 2"), "{proxy:?}");
    }

    #[tokio::test]
    async fn dropping_the_proxy_ends_its_connections() {
        let listener = TcpListener::bind(loopback()).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let at = proxy.local_addr();
        let mut client = send_connect(&proxy, &format!("127.0.0.1:{port}")).await;
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut client), listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let (mut server, _) = server.unwrap();

        drop(proxy);
        let mut buf = [0u8; 8];
        assert_eq!(
            timeout(WAIT, server.read(&mut buf)).await.unwrap().unwrap(),
            0,
            "the destination sees the splice end"
        );
        assert_eq!(
            timeout(WAIT, client.read(&mut buf)).await.unwrap().unwrap(),
            0,
            "the client sees the splice end"
        );
        assert!(
            TcpStream::connect(at).await.is_err(),
            "nothing listens once the proxy is dropped"
        );
    }

    fn protection(hosts: &[&str], addresses: &[&str]) -> ProtectedDestinations {
        ProtectedDestinations {
            hosts: hosts.iter().map(|name| (*name).to_owned()).collect(),
            networks: addresses.iter().map(|address| cidr(address)).collect(),
        }
    }

    async fn ping<
        C: AsyncReadExt + AsyncWriteExt + Unpin,
        S: AsyncReadExt + AsyncWriteExt + Unpin,
    >(
        client: &mut C,
        server: &mut S,
    ) {
        client.write_all(b"ping").await.unwrap();
        let mut bytes = [0; 4];
        timeout(WAIT, server.read_exact(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes, b"ping");
        server.write_all(b"pong").await.unwrap();
        timeout(WAIT, client.read_exact(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes, b"pong");
    }

    async fn ended<S: AsyncReadExt + Unpin>(stream: &mut S) {
        let mut bytes = [0; 32];
        let result = timeout(WAIT, stream.read(&mut bytes))
            .await
            .expect("retired stream must end");
        assert!(
            matches!(result, Ok(0) | Err(_)),
            "retired stream returned {result:?}"
        );
    }

    fn pending_direct(proxy: &ConnectProxy, name: &str) -> (Arc<DirectAttempt>, watch::Sender<()>) {
        let (cancel, _) = watch::channel(false);
        let (ended, completion) = watch::channel(());
        let attempt = Arc::new(DirectAttempt {
            host: Host::Name(name.into()),
            addresses: Mutex::new(Vec::new()),
            connection: Arc::new(ConnectionControl {
                cancel,
                ended: completion,
            }),
        });
        proxy
            .router
            .table
            .write()
            .direct
            .push(Arc::downgrade(&attempt));
        (attempt, ended)
    }

    #[tokio::test]
    async fn protected_names_refuse_without_resolution_and_legacy_mutation_cannot_erase_them() {
        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        proxy
            .replace_protected_routes(
                Vec::new(),
                protection(&["EXACT.invalid", "*.protected.invalid"], &[]),
            )
            .unwrap()
            .wait()
            .await;
        for name in [
            "exact.invalid",
            "EXACT.invalid.",
            "one.protected.invalid",
            "two.one.protected.invalid.",
        ] {
            let (cancel, _) = watch::channel(false);
            let (_ended, completion) = watch::channel(());
            let control = Arc::new(ConnectionControl {
                cancel,
                ended: completion,
            });
            let error = match connect_tracked(
                &proxy.router,
                &Authority {
                    host: Host::Name(name.into()),
                    port: 443,
                },
                &control,
                proxy.local_addr(),
                true,
                &mut OpenAttempt::new(),
            )
            .await
            {
                Err(error) => error,
                Ok(_) => panic!("protected name connected"),
            };
            assert_eq!(
                error.kind(),
                ConnectFailureKind::Io(io::ErrorKind::PermissionDenied)
            );
            assert_eq!(
                error.to_string(),
                "the destination requires a live tunnel route"
            );
            assert!(
                proxy.router.table.read().direct.is_empty(),
                "refusal precedes lookup registration"
            );
        }
        assert!(!proxy
            .router
            .table
            .read()
            .protects_host(&Host::Name("protected.invalid".into())));
        let Pair { a, .. } = pair().await;
        assert_eq!(
            proxy.add_route("gw", route(a.clone())).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            proxy
                .replace_route("gw", route(a.clone()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            proxy
                .replace_routes(vec![("gw".into(), route(a))])
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!proxy.remove_route("gw"));
        assert_eq!(proxy.routes(), 0);
        expect_refusal(&proxy, "CONNECT exact.invalid:443 HTTP/1.1\r\n\r\n", 502).await;
    }

    #[tokio::test]
    async fn protected_publication_retires_direct_connect_but_keeps_unrelated_direct_traffic() {
        let sentinel = TcpListener::bind(loopback()).await.unwrap();
        let port = sentinel.local_addr().unwrap().port();
        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        proxy.set_resolution_for_test("localhost", vec!["127.0.0.1".parse().unwrap()]);
        let mut old = send_connect(&proxy, &format!("localhost:{port}")).await;
        let (mut server, _) = timeout(WAIT, sentinel.accept()).await.unwrap().unwrap();
        assert_eq!(
            status_of(&timeout(WAIT, read_head(&mut old)).await.unwrap().unwrap()),
            200
        );
        ping(&mut old, &mut server).await;
        // The initial ping proves the direct sentinel is reachable and active.

        let mut unrelated = send_connect(&proxy, &format!("127.0.0.1:{port}")).await;
        let (mut other_server, _) = timeout(WAIT, sentinel.accept()).await.unwrap().unwrap();
        assert_eq!(
            status_of(
                &timeout(WAIT, read_head(&mut unrelated))
                    .await
                    .unwrap()
                    .unwrap()
            ),
            200
        );
        let retirement = proxy
            .replace_protected_routes(Vec::new(), protection(&["localhost"], &[]))
            .unwrap();
        // The owned retirement is Send and keeps the proxy alive across spawn.
        timeout(WAIT, tokio::spawn(retirement.wait()))
            .await
            .unwrap()
            .unwrap();
        ended(&mut old).await;
        ended(&mut server).await;
        ping(&mut unrelated, &mut other_server).await;
        expect_refusal(
            &proxy,
            &format!("CONNECT localhost:{port} HTTP/1.1\r\n\r\n"),
            502,
        )
        .await;
        assert!(
            timeout(Duration::from_millis(50), sentinel.accept())
                .await
                .is_err(),
            "denied request reached direct sentinel"
        );
        drop(unrelated);
        drop(other_server);
        proxy
            .replace_protected_routes(Vec::new(), protection(&["localhost"], &["127.0.0.1"]))
            .unwrap()
            .wait()
            .await;
        assert!(proxy
            .router
            .table
            .read()
            .direct
            .iter()
            .all(|entry| entry.strong_count() == 0));
    }

    #[tokio::test]
    async fn protection_revalidates_pending_dns_and_mixed_answers_before_a_direct_dial() {
        let sentinel = TcpListener::bind(loopback()).await.unwrap();
        let direct = sentinel.local_addr().unwrap();
        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        let (late, complete) = pending_direct(&proxy, "late.invalid");
        let retirement = proxy
            .replace_protected_routes(Vec::new(), protection(&["late.invalid"], &[]))
            .unwrap();
        let result = connect_resolved(&proxy.router, late, vec![direct], direct.port()).await;
        assert!(matches!(
            result,
            Err(error) if error.kind() == ConnectFailureKind::Io(io::ErrorKind::PermissionDenied)
        ));
        drop(complete);
        retirement.wait().await;

        proxy
            .replace_protected_routes(Vec::new(), protection(&[], &[B_ADDR]))
            .unwrap()
            .wait()
            .await;
        let (mixed, _complete) = pending_direct(&proxy, "mixed.invalid");
        let result = connect_resolved(
            &proxy.router,
            mixed,
            vec![direct, b_port(direct.port())],
            direct.port(),
        )
        .await;
        assert!(matches!(
            result,
            Err(error) if error.kind() == ConnectFailureKind::Io(io::ErrorKind::PermissionDenied)
        ));
        assert!(timeout(Duration::from_millis(50), sentinel.accept())
            .await
            .is_err());
        assert!(
            proxy
                .router
                .table
                .read()
                .protects_address("::ffff:10.7.0.2".parse().unwrap()),
            "IPv4-mapped IPv6 cannot bypass a protected IPv4 range"
        );

        // A live tunnel still wins over a mixed public/private DNS answer.
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(direct.port()).unwrap();
        proxy
            .replace_protected_routes(vec![("live".into(), route(a))], protection(&[], &[B_ADDR]))
            .unwrap()
            .wait()
            .await;
        let (mixed, _complete) = pending_direct(&proxy, "mixed.invalid");
        let (opened, accepted) = timeout(WAIT, async {
            tokio::join!(
                connect_resolved(
                    &proxy.router,
                    mixed,
                    vec![direct, b_port(direct.port())],
                    direct.port()
                ),
                listener.accept()
            )
        })
        .await
        .unwrap();
        let (mut opened, _, path) = opened.unwrap();
        assert_eq!(path, "tunnel");
        ping(&mut opened, &mut accepted.unwrap()).await;
        assert!(timeout(Duration::from_millis(50), sentinel.accept())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn protected_retirement_stops_cloned_tunnels_and_preserves_healthy_ingress() {
        let first = pair().await;
        let healthy = pair_at("10.8.0.1", "10.8.0.2").await;
        let mut first_listener = first.b.listen(0).unwrap();
        let mut healthy_listener = healthy.b.listen(0).unwrap();
        let old = mapped(first.a.clone(), vec![host("old.invalid", &[B_ADDR])]);
        let live = mapped(healthy.a.clone(), vec![host("live.invalid", &["10.8.0.2"])]);
        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        proxy
            .replace_protected_routes(
                vec![("old".into(), old), ("live".into(), live.clone())],
                protection(&["*.invalid"], &[B_ADDR, "10.8.0.2"]),
            )
            .unwrap()
            .wait()
            .await;
        let mut old_client =
            send_connect(&proxy, &format!("old.invalid:{}", first_listener.port())).await;
        let (head, accepted) = timeout(WAIT, async {
            tokio::join!(read_head(&mut old_client), first_listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let mut old_server = accepted.unwrap();
        ping(&mut old_client, &mut old_server).await;
        let mut live_client = send_connect(
            &proxy,
            &format!("live.invalid.:{}", healthy_listener.port()),
        )
        .await;
        let (head, accepted) = timeout(WAIT, async {
            tokio::join!(read_head(&mut live_client), healthy_listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let mut live_server = accepted.unwrap();
        let retirement = proxy
            .replace_protected_routes(
                vec![("live".into(), live)],
                protection(&["*.invalid"], &[B_ADDR, "10.8.0.2"]),
            )
            .unwrap();
        timeout(WAIT, retirement.wait()).await.unwrap();
        ended(&mut old_client).await;
        assert_eq!(
            first
                .a
                .connect(b_port(first_listener.port()))
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionAborted
        );
        ping(&mut live_client, &mut live_server).await;
        expect_refusal(
            &proxy,
            &format!(
                "CONNECT old.invalid:{} HTTP/1.1\r\n\r\n",
                first_listener.port()
            ),
            502,
        )
        .await;
        let mut fresh =
            send_connect(&proxy, &format!("live.invalid:{}", healthy_listener.port())).await;
        let (head, accepted) = timeout(WAIT, async {
            tokio::join!(read_head(&mut fresh), healthy_listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let accepted = accepted.unwrap();
        assert_eq!(
            accepted.peer_addr().ip(),
            "10.8.0.1".parse::<IpAddr>().unwrap()
        );
        exchange(fresh, accepted).await;
    }

    #[tokio::test]
    async fn invalid_protected_replacement_is_atomic_including_same_instance_map_changes() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let original = mapped(a.clone(), vec![host("old.invalid", &[B_ADDR])]);
        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        proxy
            .replace_protected_routes(
                vec![("old".into(), original.clone())],
                protection(&["*.invalid"], &[]),
            )
            .unwrap()
            .wait()
            .await;
        let changed = mapped(a.clone(), vec![host("new.invalid", &[B_ADDR])]);
        let error = proxy
            .replace_protected_routes(
                vec![("old".into(), changed)],
                ProtectedDestinations::default(),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let invalid = ProtectedDestinations {
            hosts: vec!["bad..name".into()],
            networks: Vec::new(),
        };
        assert_eq!(
            proxy
                .replace_protected_routes(Vec::new(), invalid)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        let invalid = ProtectedDestinations {
            hosts: Vec::new(),
            networks: vec![Cidr {
                addr: B_ADDR.parse().unwrap(),
                prefix: 33,
            }],
        };
        assert_eq!(
            proxy
                .replace_protected_routes(Vec::new(), invalid)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            proxy
                .replace_protected_routes(
                    vec![("same".into(), original.clone()), ("same".into(), original)],
                    ProtectedDestinations::default()
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(proxy.routes(), 1);
        through_tunnel(
            &proxy,
            &format!("old.invalid:{}", listener.port()),
            &mut listener,
        )
        .await;
        expect_refusal(&proxy, "CONNECT new.invalid:443 HTTP/1.1\r\n\r\n", 502).await;
    }

    #[tokio::test]
    async fn protected_publication_closes_plain_streaming_response_and_websocket_upgrade() {
        for upgrade in [false, true] {
            let listener = TcpListener::bind(loopback()).await.unwrap();
            let target = listener.local_addr().unwrap();
            let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
            proxy.set_resolution_for_test("localhost", vec!["127.0.0.1".parse().unwrap()]);
            let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
            let extra = if upgrade {
                "Connection: Upgrade\r\nUpgrade: websocket\r\n"
            } else {
                ""
            };
            client
                .write_all(
                    format!(
                        "GET http://localhost:{}/stream HTTP/1.1\r\nHost: localhost\r\n{extra}\r\n",
                        target.port()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let (mut server, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
            assert!(timeout(WAIT, read_head(&mut server))
                .await
                .unwrap()
                .is_some());
            let answer: &[u8] = if upgrade {
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n"
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n"
            };
            server.write_all(answer).await.unwrap();
            assert_eq!(
                status_of(
                    &timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .unwrap()
                ),
                if upgrade { 101 } else { 200 }
            );
            server.write_all(b"live").await.unwrap();
            let mut bytes = [0; 4];
            timeout(WAIT, client.read_exact(&mut bytes))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&bytes, b"live");
            timeout(
                WAIT,
                proxy
                    .replace_protected_routes(Vec::new(), protection(&["localhost"], &[]))
                    .unwrap()
                    .wait(),
            )
            .await
            .unwrap();
            ended(&mut client).await;
            ended(&mut server).await;
        }
    }

    #[tokio::test]
    async fn protected_address_aliases_preserve_exact_routes_and_ipv6_family_boundaries() {
        let mapped_ip: IpAddr = "::ffff:10.7.0.2".parse().unwrap();
        let ipv4: IpAddr = B_ADDR.parse().unwrap();
        let mapped_network = Cidr {
            addr: mapped_ip,
            prefix: 128,
        };
        assert!(ProtectedDestinations {
            hosts: Vec::new(),
            networks: vec![mapped_network]
        }
        .address(ipv4));
        assert!(protection(&[], &[B_ADDR]).address(mapped_ip));
        let broad_network = Cidr {
            addr: "::".parse().unwrap(),
            prefix: 0,
        };
        assert!(!ProtectedDestinations {
            hosts: Vec::new(),
            networks: vec![broad_network]
        }
        .address(ipv4));

        let make_v6 = |network| {
            let key = StaticSecret::random_from_rng(OsRng);
            let peer = PublicKey::from(&StaticSecret::random_from_rng(OsRng));
            let mut cfg = config(
                key,
                peer,
                "fd00::1",
                B_ADDR,
                "127.0.0.1:51820".parse().unwrap(),
            );
            cfg.addresses[0].prefix = 128;
            cfg.peer.allowed_ips = vec![network];
            Tunnel::start(cfg).unwrap()
        };
        let mapped = make_v6(mapped_network);
        let broad = make_v6(broad_network);
        let Pair { a, .. } = pair().await;
        let mut table = Routing {
            routes: vec![
                ("mapped".into(), route(mapped.clone())),
                ("v4".into(), route(a.clone())),
            ],
            protected: Some(ProtectedDestinations::default()),
            direct: Vec::new(),
            bypass_loopback: false,
        };
        let (selected, address) = table.tunnel_for(ipv4).unwrap();
        assert!(selected.same_instance(&a));
        assert_eq!(address, ipv4);
        let (selected, address) = table.tunnel_for(mapped_ip).unwrap();
        assert!(selected.same_instance(&mapped));
        assert_eq!(address, mapped_ip);
        table.routes.pop();
        let (selected, address) = table.tunnel_for(ipv4).unwrap();
        assert!(selected.same_instance(&mapped));
        assert_eq!(address, mapped_ip);
        table.routes = vec![("broad".into(), route(broad))];
        assert!(
            table.tunnel_for(ipv4).is_none(),
            "IPv6 default route must not capture IPv4 loopback or other IPv4 authorities"
        );

        let listener = TcpListener::bind(loopback()).await.unwrap();
        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        proxy
            .replace_protected_routes(
                Vec::new(),
                ProtectedDestinations {
                    hosts: Vec::new(),
                    networks: vec![Cidr {
                        addr: "::ffff:127.0.0.0".parse().unwrap(),
                        prefix: 120,
                    }],
                },
            )
            .unwrap()
            .wait()
            .await;
        expect_refusal(
            &proxy,
            &format!(
                "CONNECT {} HTTP/1.1\r\n\r\n",
                listener.local_addr().unwrap()
            ),
            502,
        )
        .await;
        assert!(timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err());
        let error = proxy
            .replace_protected_routes(Vec::new(), protection(&["127.0.0.1"], &[]))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("networks"));
        assert!(
            proxy
                .router
                .table
                .read()
                .protects_address("127.0.0.1".parse().unwrap()),
            "invalid replacement must retain protection"
        );
    }

    #[tokio::test]
    async fn protected_publication_cancels_a_real_pending_direct_dial() {
        let sentinel = TcpListener::bind(loopback()).await.unwrap();
        let target = sentinel.local_addr().unwrap();
        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        let (attempt, complete) = pending_direct(&proxy, "dial.invalid");
        let connecting = connect_resolved(&proxy.router, attempt, vec![target], target.port());
        tokio::pin!(connecting);
        // This current-thread runtime cannot process readiness during the first
        // poll. The real socket starts connecting, but no upstream is returned.
        poll_fn(|cx| {
            assert!(connecting.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let (mut server, _) = timeout(WAIT, sentinel.accept()).await.unwrap().unwrap();
        let retirement = proxy
            .replace_protected_routes(Vec::new(), protection(&["dial.invalid"], &[]))
            .unwrap();
        let result = timeout(WAIT, &mut connecting).await.unwrap();
        assert!(matches!(
            result,
            Err(error) if error.kind() == ConnectFailureKind::Io(io::ErrorKind::PermissionDenied)
        ));
        ended(&mut server).await;
        drop(complete);
        timeout(WAIT, retirement.wait()).await.unwrap();
    }

    async fn full_route_tunnel() -> (Tunnel, UdpSocket) {
        let key = StaticSecret::random_from_rng(OsRng);
        let peer = PublicKey::from(&StaticSecret::random_from_rng(OsRng));
        let probe = UdpSocket::bind(loopback()).await.unwrap();
        let address = probe.local_addr().unwrap();
        let mut cfg = config(key, peer, A_ADDR, B_ADDR, address);
        cfg.addresses.push(Cidr {
            addr: "fd00::1".parse().unwrap(),
            prefix: 128,
        });
        cfg.peer.allowed_ips = full_protection().networks;
        let udp = UdpSocket::bind(loopback()).await.unwrap();
        (Tunnel::start_on(cfg, udp, address).unwrap(), probe)
    }

    fn full_protection() -> ProtectedDestinations {
        ProtectedDestinations {
            hosts: vec!["localhost".into()],
            networks: vec![
                Cidr {
                    addr: "0.0.0.0".parse().unwrap(),
                    prefix: 0,
                },
                Cidr {
                    addr: "::".parse().unwrap(),
                    prefix: 0,
                },
            ],
        }
    }

    async fn open_direct_at(
        proxy: &ConnectProxy,
        authority: &str,
        listener: &TcpListener,
    ) -> (TcpStream, TcpStream) {
        let mut client = send_connect(proxy, authority).await;
        let (server, _) = timeout(WAIT, listener.accept())
            .await
            .expect("exact loopback authority must reach local listener")
            .unwrap();
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head), 200);
        (client, server)
    }

    #[tokio::test]
    async fn loopback_bypass_keeps_exact_authorities_local_across_full_route_updates() {
        let (tunnel, probe) = full_route_tunnel().await;
        let routed = mapped(tunnel, vec![host("localhost", &[B_ADDR])]);
        let proxy = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(
                vec![("full".into(), routed.clone())],
                loopback(),
            )
            .await
            .unwrap(),
        );
        proxy.set_resolution_for_test("localhost", vec!["127.0.0.1".parse().unwrap()]);
        let v4 = TcpListener::bind(loopback()).await.unwrap();
        let v6 = TcpListener::bind("[::1]:0").await.unwrap();
        let authorities = [
            v4.local_addr().unwrap().to_string(),
            v6.local_addr().unwrap().to_string(),
            format!("LoCaLhOsT:{}", v4.local_addr().unwrap().port()),
        ];
        let listeners = [&v4, &v6, &v4];
        let mut connected = Vec::new();
        for (authority, listener) in authorities.iter().zip(listeners) {
            let (mut client, mut server) = open_direct_at(&proxy, authority, listener).await;
            ping(&mut client, &mut server).await;
            connected.push((client, server));
        }
        for routes in [vec![("full".into(), routed)], Vec::new()] {
            timeout(
                WAIT,
                proxy
                    .replace_protected_routes(routes, full_protection())
                    .unwrap()
                    .wait(),
            )
            .await
            .unwrap();
            for (client, server) in &mut connected {
                ping(client, server).await;
            }
            for (authority, listener) in authorities.iter().zip(listeners) {
                let (client, server) = open_direct_at(&proxy, authority, listener).await;
                exchange(client, server).await;
            }
        }
        let mut packet = [0; 256];
        assert!(
            probe.try_recv_from(&mut packet).is_err(),
            "loopback bypass must never start a WireGuard handshake"
        );
    }

    #[tokio::test]
    async fn loopback_bypass_is_opt_in_and_existing_constructors_still_deny_loopback() {
        let proxies = [
            Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap()),
            Arc::new(
                ConnectProxy::bind_routed(Vec::new(), loopback())
                    .await
                    .unwrap(),
            ),
        ];
        for proxy in proxies {
            proxy
                .replace_protected_routes(Vec::new(), full_protection())
                .unwrap()
                .wait()
                .await;
            for authority in ["127.0.0.1:80", "[::1]:80", "localhost:80"] {
                expect_refusal(
                    &proxy,
                    &format!("CONNECT {authority} HTTP/1.1\r\n\r\n"),
                    502,
                )
                .await;
            }
        }
    }

    #[tokio::test]
    async fn loopback_bypass_does_not_exempt_other_addresses_or_resolved_and_mapped_names() {
        let sentinel = TcpListener::bind(loopback()).await.unwrap();
        let port = sentinel.local_addr().unwrap().port();
        let proxy = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(Vec::new(), loopback())
                .await
                .unwrap(),
        );
        proxy
            .replace_protected_routes(Vec::new(), full_protection())
            .unwrap()
            .wait()
            .await;
        for authority in [
            format!("localhost.:{port}"),
            format!("127.0.0.2:{port}"),
            format!("[::ffff:127.0.0.1]:{port}"),
        ] {
            expect_refusal(
                &proxy,
                &format!("CONNECT {authority} HTTP/1.1\r\n\r\n"),
                502,
            )
            .await;
        }
        {
            let table = proxy.router.table.read();
            for name in [
                "localhost.",
                "localhost.invalid",
                "nested.localhost",
                "gateway.invalid",
            ] {
                let name = Host::Name(name.into());
                assert!(!table.bypasses_loopback(&name));
                assert!(
                    table
                        .select(&name, &[sentinel.local_addr().unwrap()])
                        .is_err(),
                    "resolving a different name to loopback does not exempt it"
                );
            }
        }
        let (tunnel, probe) = full_route_tunnel().await;
        proxy
            .replace_protected_routes(
                vec![(
                    "mapped".into(),
                    mapped(tunnel, vec![host("gateway.invalid", &["127.0.0.1"])]),
                )],
                full_protection(),
            )
            .unwrap()
            .wait()
            .await;
        expect_refusal(
            &proxy,
            &format!("CONNECT gateway.invalid:{port} HTTP/1.1\r\n\r\n"),
            502,
        )
        .await;
        let mut packet = [0; 256];
        let (len, _) = timeout(WAIT, probe.recv_from(&mut packet))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            len, 148,
            "mapped gateway request must start a WireGuard handshake"
        );
        assert!(
            timeout(Duration::from_millis(50), sentinel.accept())
                .await
                .is_err(),
            "a protected mapped or resolved name reached the direct sentinel"
        );
    }

    #[tokio::test]
    async fn restart_listener_recovers_after_listener_dies_on_same_loopback_addr() {
        let Pair { a, b, .. } = pair().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let local_target = TcpListener::bind(loopback()).await.unwrap();
        let proxy = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(
                vec![("gw".into(), mapped(a, vec![host("gw.invalid", &[B_ADDR])]))],
                loopback(),
            )
            .await
            .unwrap(),
        );
        let addr = proxy.local_addr();
        through_tunnel(
            &proxy,
            &format!("gw.invalid:{}", tunnel_listener.port()),
            &mut tunnel_listener,
        )
        .await;

        proxy.kill_listener_for_test().await;
        assert_eq!(
            TcpStream::connect(addr).await.unwrap_err().kind(),
            io::ErrorKind::ConnectionRefused,
            "dead listener must no longer accept on the bound port"
        );

        let rebound = timeout(WAIT, proxy.restart_listener())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rebound, addr);
        assert_eq!(proxy.local_addr(), addr);
        assert_eq!(proxy.active_listener_tasks_for_test(), 1);

        through_tunnel(
            &proxy,
            &format!("gw.invalid:{}", tunnel_listener.port()),
            &mut tunnel_listener,
        )
        .await;
        let (mut client, mut server) = open_direct_at(
            &proxy,
            &local_target.local_addr().unwrap().to_string(),
            &local_target,
        )
        .await;
        ping(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn protected_destinations_stay_refused_during_failure_failed_restart_and_after_recovery()
    {
        let sentinel = TcpListener::bind(loopback()).await.unwrap();
        let sentinel_addr = sentinel.local_addr().unwrap();
        let Pair { a, b, .. } = pair().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let proxy = Arc::new(
            ConnectProxy::bind_routed(Vec::new(), loopback())
                .await
                .unwrap(),
        );
        let addr = proxy.local_addr();
        proxy
            .replace_protected_routes(
                vec![("gw".into(), mapped(a, vec![host("gw.invalid", &[B_ADDR])]))],
                ProtectedDestinations {
                    hosts: vec!["*.protected.invalid".into(), "gw.invalid".into()],
                    networks: vec![host_cidr(sentinel_addr.ip())],
                },
            )
            .unwrap()
            .wait()
            .await;

        let assert_router_denies = |proxy: &ConnectProxy| {
            let table = proxy.router.table.read();
            assert!(table.protected.is_some());
            assert_eq!(table.routes.len(), 1);
            assert!(matches!(
                table.select(&Host::Name("api.protected.invalid".into()), &[]),
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied
            ));
            assert!(matches!(
                table.select(&Host::Name("resolved.invalid".into()), &[sentinel_addr]),
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied
            ));
            assert!(matches!(
                table.select(&Host::Ip(sentinel_addr.ip()), &[sentinel_addr]),
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied
            ));
            assert!(table.mapped(&Host::Name("gw.invalid".into())).is_some());
        };

        proxy.kill_listener_for_test().await;
        assert_router_denies(&proxy);

        let squatter = TcpListener::bind(addr).await.unwrap();
        let err = timeout(WAIT, proxy.restart_listener())
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        assert_router_denies(&proxy);

        drop(squatter);
        assert_eq!(
            timeout(WAIT, proxy.restart_listener())
                .await
                .unwrap()
                .unwrap(),
            addr
        );
        assert_eq!(proxy.active_listener_tasks_for_test(), 1);
        expect_refusal(
            &proxy,
            &format!("CONNECT {sentinel_addr} HTTP/1.1\r\n\r\n"),
            502,
        )
        .await;
        assert!(timeout(Duration::from_millis(50), sentinel.accept())
            .await
            .is_err());
        assert_router_denies(&proxy);
        assert!(!proxy.remove_route("gw"));
        through_tunnel(
            &proxy,
            &format!("gw.invalid:{}", tunnel_listener.port()),
            &mut tunnel_listener,
        )
        .await;
    }

    #[tokio::test]
    async fn port_collision_reports_error_opens_no_direct_route_and_retries_cleanly() {
        let protected_sentinel = TcpListener::bind("[::1]:0").await.unwrap();
        let protected_addr = protected_sentinel.local_addr().unwrap();
        let local_target = TcpListener::bind(loopback()).await.unwrap();
        let proxy = Arc::new(
            ConnectProxy::bind_routed(Vec::new(), loopback())
                .await
                .unwrap(),
        );
        let addr = proxy.local_addr();
        proxy
            .replace_protected_routes(
                Vec::new(),
                ProtectedDestinations {
                    hosts: vec!["secret.invalid".into()],
                    networks: vec![host_cidr(protected_addr.ip())],
                },
            )
            .unwrap()
            .wait()
            .await;

        let assert_router_denies = |proxy: &ConnectProxy| {
            let table = proxy.router.table.read();
            assert!(table.protected.is_some());
            assert!(matches!(
                table.select(&Host::Name("secret.invalid".into()), &[]),
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied
            ));
            assert!(matches!(
                table.select(&Host::Ip(protected_addr.ip()), &[protected_addr]),
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied
            ));
        };

        let (entered, release) = proxy.pause_next_restart_before_bind_for_test();
        let restart = tokio::spawn({
            let proxy = Arc::clone(&proxy);
            async move { proxy.restart_listener().await }
        });
        timeout(WAIT, entered).await.unwrap().unwrap();
        let squatter = TcpListener::bind(addr).await.unwrap();
        let _ = release.send(());

        let err = timeout(WAIT, restart).await.unwrap().unwrap().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        assert_router_denies(&proxy);
        assert_eq!(proxy.listener_generation_for_test(), 0);
        assert_eq!(proxy.active_listener_tasks_for_test(), 0);

        drop(squatter);
        let rebound = timeout(WAIT, proxy.restart_listener())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rebound, addr);
        assert_eq!(proxy.listener_generation_for_test(), 1);
        expect_refusal(
            &proxy,
            &format!("CONNECT {protected_addr} HTTP/1.1\r\n\r\n"),
            502,
        )
        .await;
        assert!(
            timeout(Duration::from_millis(50), protected_sentinel.accept())
                .await
                .is_err()
        );
        assert_router_denies(&proxy);
        let (mut client, mut server) = open_direct_at(
            &proxy,
            &local_target.local_addr().unwrap().to_string(),
            &local_target,
        )
        .await;
        ping(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn live_accepted_connections_survive_restart_and_failed_rebind_until_proxy_drops() {
        let Pair { a, b, .. } = pair().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let local_target = TcpListener::bind(loopback()).await.unwrap();
        // Keep a handle to tunnel `a` alive so its driver can deliver the TCP
        // FIN after `proxy` drops, verifying the proxy ended the splice itself.
        let proxy = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap(),
        );
        let addr = proxy.local_addr();

        let mut wg_client =
            send_connect(&proxy, &format!("gw.invalid:{}", tunnel_listener.port())).await;
        let (head, wg_server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut wg_client), tunnel_listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let mut wg_server = wg_server.unwrap();
        ping(&mut wg_client, &mut wg_server).await;

        let (mut local_client, mut local_server) = open_direct_at(
            &proxy,
            &local_target.local_addr().unwrap().to_string(),
            &local_target,
        )
        .await;
        ping(&mut local_client, &mut local_server).await;

        let (entered, release) = proxy.pause_next_restart_before_bind_for_test();
        let failed = tokio::spawn({
            let proxy = Arc::clone(&proxy);
            async move { proxy.restart_listener().await }
        });
        timeout(WAIT, entered).await.unwrap().unwrap();
        let squatter = TcpListener::bind(addr).await.unwrap();
        let _ = release.send(());
        assert_eq!(
            timeout(WAIT, failed)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::AddrInUse
        );
        ping(&mut wg_client, &mut wg_server).await;
        ping(&mut local_client, &mut local_server).await;

        drop(squatter);
        assert_eq!(
            timeout(WAIT, proxy.restart_listener())
                .await
                .unwrap()
                .unwrap(),
            addr
        );
        ping(&mut wg_client, &mut wg_server).await;
        ping(&mut local_client, &mut local_server).await;
        through_tunnel(
            &proxy,
            &format!("gw.invalid:{}", tunnel_listener.port()),
            &mut tunnel_listener,
        )
        .await;

        drop(proxy);
        ended(&mut wg_client).await;
        ended(&mut wg_server).await;
        ended(&mut local_client).await;
        ended(&mut local_server).await;
    }

    #[tokio::test]
    async fn concurrent_restarts_and_restart_during_shutdown_have_one_outcome_and_no_leak() {
        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        let addr = proxy.local_addr();
        let before_gen = proxy.listener_generation_for_test();
        let before_binds = proxy.bind_attempts_for_test();
        let (entered, release) = proxy.pause_next_restart_before_bind_for_test();
        let first = tokio::spawn({
            let proxy = Arc::clone(&proxy);
            async move { proxy.restart_listener().await }
        });
        timeout(WAIT, entered).await.unwrap().unwrap();
        let second = tokio::spawn({
            let proxy = Arc::clone(&proxy);
            async move { proxy.restart_listener().await }
        });
        proxy.wait_restart_waiters_for_test(1).await;
        let _ = release.send(());
        let (r1, r2) = timeout(WAIT, async { tokio::join!(first, second) })
            .await
            .unwrap();
        assert_eq!(r1.unwrap().unwrap(), addr);
        assert_eq!(r2.unwrap().unwrap(), addr);
        assert_eq!(proxy.active_listener_tasks_for_test(), 1);
        assert_eq!(proxy.listener_generation_for_test(), before_gen + 1);
        assert_eq!(proxy.bind_attempts_for_test(), before_binds + 1);
        let target = TcpListener::bind(loopback()).await.unwrap();
        let (mut c, mut s) =
            open_direct_at(&proxy, &target.local_addr().unwrap().to_string(), &target).await;
        ping(&mut c, &mut s).await;
        drop((c, s, proxy));

        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        let addr = proxy.local_addr();
        let (entered, release) = proxy.pause_next_restart_before_bind_for_test();
        let racing = tokio::spawn({
            let proxy = Arc::clone(&proxy);
            async move { proxy.restart_listener().await }
        });
        timeout(WAIT, entered).await.unwrap().unwrap();
        proxy.shut_down_for_test();
        let _ = release.send(());
        let err = timeout(WAIT, racing).await.unwrap().unwrap().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(
            timeout(WAIT, proxy.restart_listener())
                .await
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionAborted
        );
        proxy.wait_all_tasks_stopped_for_test().await;
        assert_eq!(proxy.active_listener_tasks_for_test(), 0);
        let _rebound = TcpListener::bind(addr).await.unwrap();

        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        let addr = proxy.local_addr();
        let (entered, _release) = proxy.pause_next_restart_before_bind_for_test();
        let cancelled = tokio::spawn({
            let proxy = Arc::clone(&proxy);
            async move { proxy.restart_listener().await }
        });
        timeout(WAIT, entered).await.unwrap().unwrap();
        cancelled.abort();
        let _ = cancelled.await;
        assert_eq!(
            timeout(WAIT, proxy.restart_listener())
                .await
                .unwrap()
                .unwrap(),
            addr
        );
        let (entered, _release) = proxy.pause_next_restart_before_bind_for_test();
        let cancelled = tokio::spawn({
            let proxy = Arc::clone(&proxy);
            async move { proxy.restart_listener().await }
        });
        timeout(WAIT, entered).await.unwrap().unwrap();
        cancelled.abort();
        let _ = cancelled.await;
        let stopped = proxy.stopped_watcher_for_test();
        drop(proxy);
        timeout(WAIT, stopped).await.unwrap();
        let _rebound = TcpListener::bind(addr).await.unwrap();
    }

    #[tokio::test]
    async fn restart_listener_when_healthy_is_idempotent() {
        let Pair { a, b, .. } = pair().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let protected_sentinel = TcpListener::bind("[::1]:0").await.unwrap();
        let protected_addr = protected_sentinel.local_addr().unwrap();
        let local_target = TcpListener::bind(loopback()).await.unwrap();
        let proxy = Arc::new(
            ConnectProxy::bind_routed(Vec::new(), loopback())
                .await
                .unwrap(),
        );
        let addr = proxy.local_addr();
        proxy
            .replace_protected_routes(
                vec![("gw".into(), mapped(a, vec![host("gw.invalid", &[B_ADDR])]))],
                ProtectedDestinations {
                    hosts: vec!["blocked.invalid".into()],
                    networks: vec![host_cidr(protected_addr.ip())],
                },
            )
            .unwrap()
            .wait()
            .await;

        for expected_gen in 1..=2 {
            assert_eq!(
                timeout(WAIT, proxy.restart_listener())
                    .await
                    .unwrap()
                    .unwrap(),
                addr
            );
            assert_eq!(proxy.local_addr(), addr);
            assert_eq!(proxy.routes(), 1);
            assert_eq!(proxy.listener_generation_for_test(), expected_gen);
            assert_eq!(proxy.active_listener_tasks_for_test(), 1);
            expect_refusal(
                &proxy,
                &format!("CONNECT {protected_addr} HTTP/1.1\r\n\r\n"),
                502,
            )
            .await;
            assert!(
                timeout(Duration::from_millis(50), protected_sentinel.accept())
                    .await
                    .is_err()
            );
            {
                let table = proxy.router.table.read();
                assert!(table.protected.is_some());
                assert!(matches!(
                    table.select(&Host::Name("blocked.invalid".into()), &[]),
                    Err(error) if error.kind() == io::ErrorKind::PermissionDenied
                ));
                assert!(matches!(
                    table.select(&Host::Ip(protected_addr.ip()), &[protected_addr]),
                    Err(error) if error.kind() == io::ErrorKind::PermissionDenied
                ));
            }
            assert!(!proxy.remove_route("gw"));
            through_tunnel(
                &proxy,
                &format!("gw.invalid:{}", tunnel_listener.port()),
                &mut tunnel_listener,
            )
            .await;
            let (mut client, mut server) = open_direct_at(
                &proxy,
                &local_target.local_addr().unwrap().to_string(),
                &local_target,
            )
            .await;
            ping(&mut client, &mut server).await;
        }
    }

    // Current-thread runtime keeps the aborted listener task from finishing
    // before the first poll returns Pending.
    #[tokio::test(flavor = "current_thread")]
    async fn restart_listener_dropped_mid_await_still_rebinds_cleanly() {
        let target = TcpListener::bind(loopback()).await.unwrap();
        let target_addr = target.local_addr().unwrap().to_string();
        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        let addr = proxy.local_addr();
        proxy.wait_accept_entries_for_test(1).await;

        let mut cancelled = Box::pin(proxy.restart_listener());
        let first_poll = poll_fn(|cx| Poll::Ready(cancelled.as_mut().poll(cx))).await;
        assert!(
            first_poll.is_pending(),
            "first poll must suspend while awaiting the aborted listener task"
        );
        drop(cancelled);

        let rebound = timeout(WAIT, proxy.restart_listener())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rebound, addr);
        assert_eq!(proxy.active_listener_tasks_for_test(), 1);
        assert_eq!(proxy.listener_generation_for_test(), 1);
        assert!(proxy.state.lock().stopping.is_empty());

        let (mut client, mut server) = open_direct_at(&proxy, &target_addr, &target).await;
        ping(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn restart_listener_binds_at_max_connections_and_resumes_accept_when_one_ends() {
        let target = TcpListener::bind(loopback()).await.unwrap();
        let target_addr = target.local_addr().unwrap().to_string();
        let proxy = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(Vec::new(), loopback())
                .await
                .unwrap(),
        );
        let addr = proxy.local_addr();

        proxy.wait_accept_entries_for_test(1).await;
        let (mut c1, mut s1) = open_direct_at(&proxy, &target_addr, &target).await;
        ping(&mut c1, &mut s1).await;
        proxy.wait_accept_entries_for_test(2).await;

        let held = proxy
            .try_acquire_permits_for_test((MAX_CONNECTIONS - 2) as u32)
            .expect("remaining connection permits must be available");
        assert_eq!(
            proxy.available_permits_for_test(),
            0,
            "listener must hold one permit before accept so only the remaining permits stay free"
        );

        let (mut c2, mut s2) = open_direct_at(&proxy, &target_addr, &target).await;
        ping(&mut c2, &mut s2).await;
        assert_eq!(proxy.available_permits_for_test(), 0);

        let before_gen = proxy.listener_generation_for_test();
        let before_binds = proxy.bind_attempts_for_test();
        let rebound = timeout(WAIT, proxy.restart_listener())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rebound, addr);
        assert_eq!(proxy.listener_generation_for_test(), before_gen + 1);
        assert_eq!(proxy.bind_attempts_for_test(), before_binds + 1);
        assert_eq!(proxy.active_listener_tasks_for_test(), 1);
        ping(&mut c1, &mut s1).await;
        ping(&mut c2, &mut s2).await;

        let accepted_before = proxy.accepted_count_for_test();
        let mut c3 = send_connect(&proxy, &target_addr).await;
        assert!(
            timeout(Duration::from_millis(50), target.accept())
                .await
                .is_err(),
            "overflow connection must wait while all MAX_CONNECTIONS permits are held"
        );
        assert_eq!(
            proxy.accepted_count_for_test(),
            accepted_before,
            "listener must acquire a permit before calling accept"
        );

        drop(c1);
        ended(&mut s1).await;
        drop(s1);

        let (mut s3, _) = timeout(WAIT, target.accept()).await.unwrap().unwrap();
        let head = timeout(WAIT, read_head(&mut c3)).await.unwrap().unwrap();
        assert_eq!(status_of(&head), 200);
        ping(&mut c3, &mut s3).await;
        ping(&mut c2, &mut s2).await;

        drop((c2, s2, c3, s3, held));
        let all = timeout(
            WAIT,
            proxy.acquire_permits_for_test((MAX_CONNECTIONS - 1) as u32),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(proxy.available_permits_for_test(), 0);
        drop(all);
        assert_eq!(proxy.available_permits_for_test(), MAX_CONNECTIONS - 1);
    }

    #[tokio::test]
    async fn connection_accepted_before_restart_keeps_and_frees_its_permit() {
        let target = TcpListener::bind(loopback()).await.unwrap();
        let target_addr = target.local_addr().unwrap().to_string();
        let proxy = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(Vec::new(), loopback())
                .await
                .unwrap(),
        );
        let addr = proxy.local_addr();

        proxy.wait_accept_entries_for_test(1).await;
        assert_eq!(
            proxy.available_permits_for_test(),
            MAX_CONNECTIONS - 1,
            "idle listener holds one permit before accept"
        );

        let (mut c1, mut s1) = open_direct_at(&proxy, &target_addr, &target).await;
        ping(&mut c1, &mut s1).await;
        proxy.wait_accept_entries_for_test(2).await;
        assert_eq!(
            proxy.available_permits_for_test(),
            MAX_CONNECTIONS - 2,
            "live connection and idle listener each hold one permit"
        );

        let (entered, release) = proxy.pause_next_restart_before_bind_for_test();
        let failed = tokio::spawn({
            let proxy = Arc::clone(&proxy);
            async move { proxy.restart_listener().await }
        });
        timeout(WAIT, entered).await.unwrap().unwrap();
        let squatter = TcpListener::bind(addr).await.unwrap();
        let _ = release.send(());
        assert_eq!(
            timeout(WAIT, failed)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::AddrInUse
        );
        assert_eq!(
            proxy.available_permits_for_test(),
            MAX_CONNECTIONS - 1,
            "stopped listener releases its waiting permit while the live connection keeps its own"
        );
        ping(&mut c1, &mut s1).await;

        drop(squatter);
        let entries_before = proxy.accept_entries_for_test();
        assert_eq!(
            timeout(WAIT, proxy.restart_listener())
                .await
                .unwrap()
                .unwrap(),
            addr
        );
        proxy.wait_accept_entries_for_test(entries_before + 1).await;
        assert_eq!(
            proxy.available_permits_for_test(),
            MAX_CONNECTIONS - 2,
            "surviving connection keeps its permit across restart alongside the new listener"
        );
        ping(&mut c1, &mut s1).await;

        drop(c1);
        ended(&mut s1).await;
        drop(s1);

        let guard = timeout(
            WAIT,
            proxy.acquire_permits_for_test((MAX_CONNECTIONS - 1) as u32),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(proxy.available_permits_for_test(), 0);
        drop(guard);
        assert_eq!(
            proxy.available_permits_for_test(),
            MAX_CONNECTIONS - 1,
            "ending the pre-restart connection returns its permit"
        );

        let (mut c2, mut s2) = open_direct_at(&proxy, &target_addr, &target).await;
        ping(&mut c2, &mut s2).await;
    }

    /// Loopback UDP relay between two tunnels so tests can blackhole every
    /// datagram without FIN, RST, or local socket errors, then restore the link.
    struct UdpRelay {
        online: Arc<std::sync::atomic::AtomicBool>,
        dropped_from_a: watch::Sender<usize>,
        task: JoinHandle<()>,
    }

    impl UdpRelay {
        async fn start() -> (Tunnel, Tunnel, Self) {
            let a_key = StaticSecret::random_from_rng(OsRng);
            let b_key = StaticSecret::random_from_rng(OsRng);
            let a_pub = PublicKey::from(&a_key);
            let b_pub = PublicKey::from(&b_key);
            let a_udp = UdpSocket::bind(loopback()).await.unwrap();
            let b_udp = UdpSocket::bind(loopback()).await.unwrap();
            let relay_a = UdpSocket::bind(loopback()).await.unwrap();
            let relay_b = UdpSocket::bind(loopback()).await.unwrap();
            let a_at = a_udp.local_addr().unwrap();
            let b_at = b_udp.local_addr().unwrap();
            let relay_a_at = relay_a.local_addr().unwrap();
            let relay_b_at = relay_b.local_addr().unwrap();

            let a = Tunnel::start_on(
                config(a_key, b_pub, A_ADDR, B_ADDR, relay_a_at),
                a_udp,
                relay_a_at,
            )
            .unwrap();
            let b = Tunnel::start_on(
                config(b_key, a_pub, B_ADDR, A_ADDR, relay_b_at),
                b_udp,
                relay_b_at,
            )
            .unwrap();

            let online = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let (dropped_from_a, _) = watch::channel(0usize);
            let task = tokio::spawn({
                let online = Arc::clone(&online);
                let dropped_from_a = dropped_from_a.clone();
                async move {
                    let mut buf_a = vec![0u8; 65535];
                    let mut buf_b = vec![0u8; 65535];
                    loop {
                        tokio::select! {
                            res = relay_a.recv_from(&mut buf_a) => {
                                let Ok((n, _)) = res else { break };
                                if online.load(Ordering::SeqCst) {
                                    let _ = relay_b.send_to(&buf_a[..n], b_at).await;
                                } else {
                                    dropped_from_a.send_modify(|count| *count += 1);
                                }
                            }
                            res = relay_b.recv_from(&mut buf_b) => {
                                let Ok((n, _)) = res else { break };
                                if online.load(Ordering::SeqCst) {
                                    let _ = relay_a.send_to(&buf_b[..n], a_at).await;
                                }
                            }
                        }
                    }
                }
            });

            (
                a,
                b,
                Self {
                    online,
                    dropped_from_a,
                    task,
                },
            )
        }

        fn set_online(&self, online: bool) {
            self.online.store(online, Ordering::SeqCst);
        }

        fn dropped_from_a(&self) -> usize {
            *self.dropped_from_a.borrow()
        }

        async fn wait_dropped_from_a_past(&self, before: usize) {
            let mut rx = self.dropped_from_a.subscribe();
            timeout(WAIT, async {
                while *rx.borrow_and_update() <= before {
                    rx.changed().await.expect("relay dropped watch open");
                }
            })
            .await
            .expect("expected blackholed keepalive probe datagrams from proxy tunnel");
        }
    }

    impl Drop for UdpRelay {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn wait_rx_bytes_past(tunnel: &Tunnel, before: u64) {
        timeout(WAIT, async {
            while tunnel.status().rx_bytes <= before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("expected tunnel peer ACK");
        crate::stack::kick_and_wait_poll_for_test().await;
    }

    /// Exchange ping/pong over a tunnelled connection and flush the trailing
    /// delayed ACK so both TCP stacks settle into idle before clock advances.
    async fn settled_ping<S: AsyncReadExt + AsyncWriteExt + Unpin>(
        client: &mut TcpStream,
        server: &mut S,
        peer_tunnel: &Tunnel,
    ) {
        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        timeout(WAIT, server.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"ping");
        let peer_rx_before_reply = peer_tunnel.status().rx_bytes;
        server.write_all(b"pong").await.unwrap();
        timeout(WAIT, client.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"pong");
        crate::stack::advance_and_poll_for_test(Duration::from_millis(50)).await;
        wait_rx_bytes_past(peer_tunnel, peer_rx_before_reply).await;
    }

    async fn wait_keepalive_exchange(a: &Tunnel, tx_before: u64, rx_before: u64) {
        timeout(WAIT, async {
            loop {
                let status = a.status();
                if status.tx_bytes > tx_before && status.rx_bytes > rx_before {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("expected tunnel keepalive probe and ACK exchange");
        // Ensure `a`'s smoltcp stack has processed the inbound ACK and
        // refreshed `remote_last_ts` before any further clock advance.
        crate::stack::kick_and_wait_poll_for_test().await;
    }

    #[tokio::test]
    async fn accepted_and_direct_sockets_set_tcp_keepalive_options() {
        let Pair { a, b, .. } = pair().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let target = TcpListener::bind(loopback()).await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let proxy = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap(),
        );

        let (mut client, mut server) =
            open_direct_at(&proxy, &target_addr.to_string(), &target).await;
        ping(&mut client, &mut server).await;
        drop((client, server));

        let accepted = proxy.accepted_keepalives_for_test();
        assert_eq!(accepted.len(), 1);
        assert!(
            accepted[0].enabled,
            "accepted loopback socket must enable SO_KEEPALIVE"
        );
        #[cfg(not(windows))]
        {
            assert_eq!(accepted[0].time, Duration::from_secs(60));
            assert_eq!(accepted[0].interval, Duration::from_secs(10));
        }
        assert_eq!(accepted[0].retries, 3);

        let direct = proxy.direct_keepalives_for_test();
        assert_eq!(direct.len(), 1);
        assert!(
            direct[0].enabled,
            "direct upstream socket must enable SO_KEEPALIVE"
        );
        #[cfg(not(windows))]
        {
            assert_eq!(direct[0].time, Duration::from_secs(60));
            assert_eq!(direct[0].interval, Duration::from_secs(60));
        }
        assert_eq!(direct[0].retries, 4);

        // Also pin `connect_resolved` directly.
        let (attempt, _complete) = pending_direct(&proxy, "direct.invalid");
        let (opened, accepted_target) = timeout(WAIT, async {
            tokio::join!(
                connect_resolved(
                    &proxy.router,
                    attempt,
                    vec![target_addr],
                    target_addr.port()
                ),
                target.accept()
            )
        })
        .await
        .unwrap();
        let (mut opened, _, path) = opened.unwrap();
        let (mut direct_server, _) = accepted_target.unwrap();
        assert_eq!(path, "direct");
        ping(&mut opened, &mut direct_server).await;
        drop((opened, direct_server));

        let direct = proxy.direct_keepalives_for_test();
        assert_eq!(direct.len(), 2);
        assert!(direct[1].enabled);
        #[cfg(not(windows))]
        {
            assert_eq!(direct[1].time, Duration::from_secs(60));
            assert_eq!(direct[1].interval, Duration::from_secs(60));
        }
        assert_eq!(direct[1].retries, 4);

        // Tunnel streams opened by the proxy get smoltcp 60 s keepalive / 300 s timeout.
        through_tunnel(
            &proxy,
            &format!("gw.invalid:{}", tunnel_listener.port()),
            &mut tunnel_listener,
        )
        .await;
        let tunnel = proxy.tunnel_keepalives_for_test();
        assert_eq!(tunnel.len(), 1);
        assert_eq!(
            tunnel[0],
            (
                Some(Duration::from_secs(60)),
                Some(Duration::from_secs(300)),
            )
        );

        // Direct `Tunnel::connect` outside the proxy keeps its default (no keepalive/timeout).
        let (raw_client, _raw_server) = timeout(WAIT, async {
            tokio::try_join!(
                a.connect(b_port(tunnel_listener.port())),
                tunnel_listener.accept()
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(raw_client.keepalive_for_test(), (None, None));
    }

    #[tokio::test]
    async fn quiet_live_tunnel_stream_survives_several_keepalive_periods() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let Pair { a, b, .. } = pair().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();

        let mut client =
            send_connect(&proxy, &format!("gw.invalid:{}", tunnel_listener.port())).await;
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut client), tunnel_listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let mut server = server.unwrap();
        settled_ping(&mut client, &mut server, &b).await;

        // Advance through six 61 s quiet periods (366 s > 300 s reap timeout) with
        // no application data in either direction.
        for _ in 0..6 {
            let status = a.status();
            crate::stack::advance_polled_for_test(Duration::from_secs(61)).await;
            wait_keepalive_exchange(&a, status.tx_bytes, status.rx_bytes).await;
        }

        // Application traffic still flows both ways with no spurious bytes injected.
        ping(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn tunnel_stream_survives_three_minute_outage_and_recovers() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let (a, b, relay) = UdpRelay::start().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();

        let mut client =
            send_connect(&proxy, &format!("gw.invalid:{}", tunnel_listener.port())).await;
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut client), tunnel_listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let mut server = server.unwrap();
        settled_ping(&mut client, &mut server, &b).await;

        // Blackhole the tunnel for over 3 simulated minutes (183 s < 300 s reap).
        relay.set_online(false);
        for _ in 0..3 {
            let dropped_before = relay.dropped_from_a();
            crate::stack::advance_polled_for_test(Duration::from_secs(61)).await;
            relay.wait_dropped_from_a_past(dropped_before).await;
        }

        // Bring the tunnel back and verify the stream is still usable both ways.
        relay.set_online(true);
        settled_ping(&mut client, &mut server, &b).await;

        // Advance two more quiet periods past the original 5-minute mark to confirm
        // recovery reset the timeout window cleanly.
        for _ in 0..2 {
            let status = a.status();
            crate::stack::advance_polled_for_test(Duration::from_secs(61)).await;
            wait_keepalive_exchange(&a, status.tx_bytes, status.rx_bytes).await;
        }
        ping(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn vanished_tunnel_peers_free_max_connections_slots_for_waiting_connection() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let (a, b, relay) = UdpRelay::start().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let tunnel_port = tunnel_listener.port();
        let waiting_target = TcpListener::bind(loopback()).await.unwrap();
        let waiting_addr = waiting_target.local_addr().unwrap().to_string();
        let proxy = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap(),
        );

        proxy.wait_accept_entries_for_test(1).await;

        // 1. CONNECT splice.
        let mut c_connect = send_connect(&proxy, &format!("gw.invalid:{tunnel_port}")).await;
        let (head, s_connect) = timeout(WAIT, async {
            tokio::join!(read_head(&mut c_connect), tunnel_listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let mut s_connect = s_connect.unwrap();
        settled_ping(&mut c_connect, &mut s_connect, &b).await;

        // 2. HTTP 101 upgrade splice.
        let mut c_upgrade = TcpStream::connect(proxy.local_addr()).await.unwrap();
        c_upgrade
            .write_all(
                format!(
                    "GET http://gw.invalid:{tunnel_port}/ws HTTP/1.1\r\n\
                     Host: gw.invalid:{tunnel_port}\r\n\
                     Connection: Upgrade\r\nUpgrade: websocket\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut s_upgrade = timeout(WAIT, tunnel_listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert!(timeout(WAIT, read_head(&mut s_upgrade))
            .await
            .unwrap()
            .is_some());
        s_upgrade
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
            )
            .await
            .unwrap();
        let upgrade_head = timeout(WAIT, read_head(&mut c_upgrade))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&upgrade_head), 101);
        settled_ping(&mut c_upgrade, &mut s_upgrade, &b).await;

        // 3. Forward awaiting a response head.
        let a_rx_before_head = a.status().rx_bytes;
        let mut c_fwd_head = TcpStream::connect(proxy.local_addr()).await.unwrap();
        c_fwd_head
            .write_all(
                format!(
                    "GET http://gw.invalid:{tunnel_port}/hang HTTP/1.1\r\n\
                     Host: gw.invalid:{tunnel_port}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut s_fwd_head = timeout(WAIT, tunnel_listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert!(timeout(WAIT, read_head(&mut s_fwd_head))
            .await
            .unwrap()
            .is_some());
        crate::stack::advance_and_poll_for_test(Duration::from_millis(50)).await;
        wait_rx_bytes_past(&a, a_rx_before_head).await;

        // Hold the remaining MAX_CONNECTIONS - 4 permits while the listener
        // already holds 1 permit for connection 4.
        proxy.wait_accept_entries_for_test(4).await;
        let held = proxy
            .try_acquire_permits_for_test((MAX_CONNECTIONS - 4) as u32)
            .expect("remaining connection permits must be available");
        assert_eq!(proxy.available_permits_for_test(), 0);

        // 4. Forward streaming a response body (takes the last permit).
        let mut c_fwd_body = TcpStream::connect(proxy.local_addr()).await.unwrap();
        c_fwd_body
            .write_all(
                format!(
                    "GET http://gw.invalid:{tunnel_port}/stream HTTP/1.1\r\n\
                     Host: gw.invalid:{tunnel_port}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut s_fwd_body = timeout(WAIT, tunnel_listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert!(timeout(WAIT, read_head(&mut s_fwd_body))
            .await
            .unwrap()
            .is_some());
        let b_rx_before_body = b.status().rx_bytes;
        s_fwd_body
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\nhi")
            .await
            .unwrap();
        let body_head = timeout(WAIT, read_head(&mut c_fwd_body))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&body_head), 200);
        let mut prefix = [0u8; 2];
        timeout(WAIT, c_fwd_body.read_exact(&mut prefix))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&prefix, b"hi");
        assert_eq!(proxy.available_permits_for_test(), 0);

        // Flush the final delayed ACK, then blackhole the peer with no FIN and no RST.
        crate::stack::advance_and_poll_for_test(Duration::from_millis(50)).await;
        wait_rx_bytes_past(&b, b_rx_before_body).await;
        relay.set_online(false);

        let accepted_before = proxy.accepted_count_for_test();
        let mut waiting_client = send_connect(&proxy, &waiting_addr).await;

        // Through 4 simulated minutes (240 s < 300 s), no vanished slot is reaped yet
        // and the waiting connection stays queued in the kernel listen backlog.
        for _ in 0..4 {
            crate::stack::advance_polled_for_test(Duration::from_secs(60)).await;
        }
        assert_eq!(proxy.available_permits_for_test(), 0);
        assert_eq!(proxy.accepted_count_for_test(), accepted_before);
        assert!(
            timeout(Duration::from_millis(50), waiting_target.accept())
                .await
                .is_err(),
            "waiting connection must remain blocked until the 5-minute reap fires"
        );

        // Advance past the 5-minute reap (305 s total): all four vanished slots end
        // and the waiting connection is accepted and served.
        crate::stack::advance_polled_for_test(Duration::from_secs(65)).await;

        ended(&mut c_connect).await;
        ended(&mut c_upgrade).await;
        let fwd_head_resp = timeout(WAIT, read_head(&mut c_fwd_head))
            .await
            .unwrap()
            .expect("awaited forward must receive 502 once upstream reaps");
        assert_eq!(status_of(&fwd_head_resp), 502);
        ended(&mut c_fwd_head).await;
        ended(&mut c_fwd_body).await;

        let (mut waiting_server, _) = timeout(WAIT, waiting_target.accept())
            .await
            .unwrap()
            .unwrap();
        let waiting_head = timeout(WAIT, read_head(&mut waiting_client))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&waiting_head), 200);
        ping(&mut waiting_client, &mut waiting_server).await;

        drop((
            waiting_client,
            waiting_server,
            held,
            s_connect,
            s_upgrade,
            s_fwd_head,
            s_fwd_body,
        ));
        let all = timeout(
            WAIT,
            proxy.acquire_permits_for_test((MAX_CONNECTIONS - 1) as u32),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(proxy.available_permits_for_test(), 0);
        drop(all);
        assert_eq!(proxy.available_permits_for_test(), MAX_CONNECTIONS - 1);
    }

    async fn open_tunnel_connect_pair(
        proxy: &ConnectProxy,
        tunnel_listener: &mut crate::Listener,
        peer_tunnel: &Tunnel,
    ) -> (TcpStream, crate::Stream) {
        let mut client =
            send_connect(proxy, &format!("gw.invalid:{}", tunnel_listener.port())).await;
        let (head, server) = timeout(WAIT, async {
            tokio::join!(read_head(&mut client), tunnel_listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        let mut server = server.unwrap();
        settled_ping(&mut client, &mut server, peer_tunnel).await;
        (client, server)
    }

    #[tokio::test]
    async fn clock_jump_ten_minutes_preserves_live_tunnel_stream() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let Pair { a, b, .. } = pair().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();

        let (mut client, mut server) =
            open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

        // One 10-minute jump with no polls in between must not abort the live stream.
        crate::stack::advance_and_poll_for_test(Duration::from_secs(600)).await;

        // At least one keepalive probe is sent and answered after the jump.
        let status = a.status();
        crate::stack::advance_polled_for_test(Duration::from_secs(61)).await;
        wait_keepalive_exchange(&a, status.tx_bytes, status.rx_bytes).await;

        ping(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn clock_jump_three_hours_preserves_live_tunnel_stream() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let Pair { a, b, .. } = pair().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();

        let (mut client, mut server) =
            open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

        // One 3-hour jump with no polls in between must not abort the live stream.
        crate::stack::advance_and_poll_for_test(Duration::from_secs(3 * 3600)).await;

        let status = a.status();
        crate::stack::advance_polled_for_test(Duration::from_secs(61)).await;
        wait_keepalive_exchange(&a, status.tx_bytes, status.rx_bytes).await;

        ping(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn clock_jump_ten_minutes_with_vanished_peer_frees_slot_only_after_unanswered_probes() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let (a, b, relay) = UdpRelay::start().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let waiting_target = TcpListener::bind(loopback()).await.unwrap();
        let waiting_addr = waiting_target.local_addr().unwrap().to_string();
        let proxy = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap(),
        );

        proxy.wait_accept_entries_for_test(1).await;
        let (mut c1, _s1) = open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;
        proxy.wait_accept_entries_for_test(2).await;
        let held = proxy
            .try_acquire_permits_for_test((MAX_CONNECTIONS - 2) as u32)
            .expect("remaining connection permits must be available");
        assert_eq!(proxy.available_permits_for_test(), 0);
        let (mut c2, _s2) = open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;
        assert_eq!(proxy.available_permits_for_test(), 0);

        relay.set_online(false);
        let accepted_before = proxy.accepted_count_for_test();
        let mut waiting_client = send_connect(&proxy, &waiting_addr).await;

        // A 10-minute jump in one step must not abort the vanished streams yet.
        crate::stack::advance_and_poll_for_test(Duration::from_secs(600)).await;
        assert_eq!(
            proxy.available_permits_for_test(),
            0,
            "vanished streams must not abort immediately at a clock jump"
        );
        assert_eq!(proxy.accepted_count_for_test(), accepted_before);
        assert!(
            timeout(Duration::from_millis(50), waiting_target.accept())
                .await
                .is_err(),
            "waiting connection must stay blocked immediately after the jump"
        );

        // Advance 4 minutes of polled time after the jump: probes leave and go
        // unanswered, and the slots remain held until the 5-minute mark.
        for _ in 0..4 {
            let dropped_before = relay.dropped_from_a();
            crate::stack::advance_polled_for_test(Duration::from_secs(60)).await;
            relay.wait_dropped_from_a_past(dropped_before).await;
        }
        assert_eq!(proxy.available_permits_for_test(), 0);
        assert_eq!(proxy.accepted_count_for_test(), accepted_before);
        assert!(timeout(Duration::from_millis(50), waiting_target.accept())
            .await
            .is_err());

        // Past 5 minutes of polled time after the jump, the unanswered probes
        // reap both slots and the waiting connection is served.
        crate::stack::advance_polled_for_test(Duration::from_secs(65)).await;
        ended(&mut c1).await;
        ended(&mut c2).await;

        let (mut waiting_server, _) = timeout(WAIT, waiting_target.accept())
            .await
            .unwrap()
            .unwrap();
        let waiting_head = timeout(WAIT, read_head(&mut waiting_client))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&waiting_head), 200);
        ping(&mut waiting_client, &mut waiting_server).await;

        drop((waiting_client, waiting_server, held));
        let all = timeout(
            WAIT,
            proxy.acquire_permits_for_test((MAX_CONNECTIONS - 1) as u32),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(proxy.available_permits_for_test(), 0);
        drop(all);
        assert_eq!(proxy.available_permits_for_test(), MAX_CONNECTIONS - 1);
    }

    #[tokio::test]
    async fn vanished_peer_frees_slot_under_real_driver_poll_schedule_after_jump() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let (a, b, relay) = UdpRelay::start().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let waiting_target = TcpListener::bind(loopback()).await.unwrap();
        let waiting_addr = waiting_target.local_addr().unwrap().to_string();
        let proxy = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap(),
        );

        proxy.wait_accept_entries_for_test(1).await;
        let (mut c1, _s1) = open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;
        proxy.wait_accept_entries_for_test(2).await;
        let held = proxy
            .try_acquire_permits_for_test((MAX_CONNECTIONS - 2) as u32)
            .expect("remaining connection permits must be available");
        assert_eq!(proxy.available_permits_for_test(), 0);
        let (mut c2, _s2) = open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;
        assert_eq!(proxy.available_permits_for_test(), 0);

        relay.set_online(false);
        let accepted_before = proxy.accepted_count_for_test();
        let mut waiting_client = send_connect(&proxy, &waiting_addr).await;

        // First a 10-minute freeze jump: must not abort on wake.
        crate::stack::advance_and_poll_for_test(Duration::from_secs(600)).await;
        assert_eq!(proxy.available_permits_for_test(), 0);
        assert_eq!(proxy.accepted_count_for_test(), accepted_before);

        // Drive polls at the driver's normal 250 ms tick cadence for 4 minutes
        // (960 ticks = 240 s): probes leave, slots stay held until 5 minutes.
        let dropped_after_jump = relay.dropped_from_a();
        crate::stack::advance_polled_for_test(Duration::from_secs(240)).await;
        relay.wait_dropped_from_a_past(dropped_after_jump + 3).await;
        assert_eq!(proxy.available_permits_for_test(), 0);
        assert_eq!(proxy.accepted_count_for_test(), accepted_before);
        assert!(timeout(Duration::from_millis(50), waiting_target.accept())
            .await
            .is_err());

        // Continue at the same 250 ms poll cadence past 5 minutes (+260 ticks = +65 s).
        crate::stack::advance_polled_for_test(Duration::from_secs(65)).await;
        ended(&mut c1).await;
        ended(&mut c2).await;

        let (mut waiting_server, _) = timeout(WAIT, waiting_target.accept())
            .await
            .unwrap()
            .unwrap();
        let waiting_head = timeout(WAIT, read_head(&mut waiting_client))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&waiting_head), 200);
        ping(&mut waiting_client, &mut waiting_server).await;

        drop((waiting_client, waiting_server, held));
        let all = timeout(
            WAIT,
            proxy.acquire_permits_for_test((MAX_CONNECTIONS - 1) as u32),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(proxy.available_permits_for_test(), 0);
        drop(all);
        assert_eq!(proxy.available_permits_for_test(), MAX_CONNECTIONS - 1);
    }

    #[tokio::test]
    async fn two_back_to_back_clock_jumps_preserve_live_tunnel_stream() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let Pair { a, b, .. } = pair().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();

        let (mut client, mut server) =
            open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

        // Two successive multi-minute/multi-hour jumps with no traffic or ACK between.
        crate::stack::advance_and_poll_for_test(Duration::from_secs(600)).await;
        crate::stack::advance_and_poll_for_test(Duration::from_secs(3 * 3600)).await;

        let status = a.status();
        crate::stack::advance_polled_for_test(Duration::from_secs(61)).await;
        wait_keepalive_exchange(&a, status.tx_bytes, status.rx_bytes).await;

        ping(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn clock_jump_with_data_in_flight_retransmits_and_delivers() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let (a, b, relay) = UdpRelay::start().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();

        let (mut client, mut server) =
            open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

        // Drop the initial transmission so payload sits unacknowledged in flight.
        let dropped_before = relay.dropped_from_a();
        relay.set_online(false);
        client.write_all(b"retransmit-me").await.unwrap();
        relay.wait_dropped_from_a_past(dropped_before).await;

        // Restore the tunnel and jump the clock by 10 minutes in one step:
        // smoltcp must retransmit rather than abort the connection.
        relay.set_online(true);
        crate::stack::advance_and_poll_for_test(Duration::from_secs(600)).await;

        let mut got = [0u8; 13];
        timeout(WAIT, server.read_exact(&mut got))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&got, b"retransmit-me");

        server.write_all(b"delivered").await.unwrap();
        let mut reply = [0u8; 9];
        timeout(WAIT, client.read_exact(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&reply, b"delivered");
    }

    #[tokio::test]
    async fn many_sub_threshold_freezes_with_short_wake_preserve_live_stream() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let Pair { a, b, .. } = pair().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();

        let (mut client, mut server) =
            open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

        let before = a.status();
        // Twenty 70 s freezes (each just under 75 s) with a two-poll awake
        // window between them advance the stack clock by 20 * (2 s + 0.25 s)
        // = 45 s (< 60 s keepalive interval), so frozen time does not trigger
        // premature keepalive probes.
        for _ in 0..20 {
            crate::stack::advance_and_poll_for_test(Duration::from_secs(70)).await;
            crate::stack::advance_and_poll_for_test(TICK).await;
        }
        assert_eq!(
            a.status().tx_bytes,
            before.tx_bytes,
            "twenty 70 s freezes must count as capped polled time (< 60 s), not emit premature keepalive probes"
        );

        // Ten more identical freeze+wake cycles push capped polled time past
        // 60 s (30 * 2.25 s = 67.5 s), where a keepalive probe and its answer
        // complete during the awake window and the stream carries data after.
        for _ in 0..10 {
            crate::stack::advance_and_poll_for_test(Duration::from_secs(70)).await;
            crate::stack::advance_and_poll_for_test(TICK).await;
        }
        wait_keepalive_exchange(&a, before.tx_bytes, before.rx_bytes).await;
        ping(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn many_sub_threshold_freezes_without_answer_abort_only_after_polled_timeout() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();

        // Leg 1: twenty 70 s freezes with a single-poll wake (no answer
        // returning during the freeze cycles) do not abort a live stream;
        // once the device stays awake, data still flows both ways.
        {
            let (a, b, relay) = UdpRelay::start().await;
            let mut tunnel_listener = b.listen(0).unwrap();
            let proxy = ConnectProxy::bind_routed(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap();

            let (mut client, mut server) =
                open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

            relay.set_online(false);
            for _ in 0..20 {
                crate::stack::advance_and_poll_for_test(Duration::from_secs(70)).await;
            }
            let mut probe_buf = [0u8; 1];
            assert!(
                timeout(Duration::from_millis(50), client.read(&mut probe_buf))
                    .await
                    .is_err(),
                "twenty 70 s single-poll freezes must not abort the stream"
            );

            relay.set_online(true);
            ping(&mut client, &mut server).await;
        }

        // Leg 2: continuing single-poll 70 s freezes with no answer keeps the
        // stream open through 145 cycles (290 s of capped polled time) and
        // aborts it at 150 cycles (150 * 2 s = 300 s of polled time).
        {
            let (a, b, relay) = UdpRelay::start().await;
            let mut tunnel_listener = b.listen(0).unwrap();
            let proxy = ConnectProxy::bind_routed(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap();

            let (mut client, _server) =
                open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

            let dropped_before = relay.dropped_from_a();
            relay.set_online(false);
            for _ in 0..20 {
                crate::stack::advance_and_poll_for_test(Duration::from_secs(70)).await;
            }
            let mut probe_buf = [0u8; 1];
            assert!(
                timeout(Duration::from_millis(50), client.read(&mut probe_buf))
                    .await
                    .is_err(),
                "stream must stay open after 20 single-poll 70 s freezes"
            );

            for _ in 0..125 {
                crate::stack::advance_and_poll_for_test(Duration::from_secs(70)).await;
            }
            relay.wait_dropped_from_a_past(dropped_before + 3).await;
            assert!(
                timeout(Duration::from_millis(50), client.read(&mut probe_buf))
                    .await
                    .is_err(),
                "stream must stay open at 145 cycles (290 s of capped polled time)"
            );

            for _ in 0..5 {
                crate::stack::advance_and_poll_for_test(Duration::from_secs(70)).await;
            }
            ended(&mut client).await;
        }
    }

    #[tokio::test]
    async fn vanished_peer_under_many_sub_threshold_freezes_reaps_after_polled_timeout() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let (a, b, relay) = UdpRelay::start().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let waiting_target = TcpListener::bind(loopback()).await.unwrap();
        let waiting_addr = waiting_target.local_addr().unwrap().to_string();
        let proxy = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap(),
        );

        proxy.wait_accept_entries_for_test(1).await;
        let (mut c1, _s1) = open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;
        proxy.wait_accept_entries_for_test(2).await;
        let held = proxy
            .try_acquire_permits_for_test((MAX_CONNECTIONS - 2) as u32)
            .expect("remaining connection permits must be available");
        assert_eq!(proxy.available_permits_for_test(), 0);
        let (mut c2, _s2) = open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;
        assert_eq!(proxy.available_permits_for_test(), 0);

        let dropped_before = relay.dropped_from_a();
        relay.set_online(false);
        let accepted_before = proxy.accepted_count_for_test();
        let mut waiting_client = send_connect(&proxy, &waiting_addr).await;

        // Twenty 70 s freezes advance only 40 s of capped polled time: vanished
        // peers are not prematurely reaped by frozen time.
        for _ in 0..20 {
            crate::stack::advance_and_poll_for_test(Duration::from_secs(70)).await;
        }
        assert_eq!(
            proxy.available_permits_for_test(),
            0,
            "twenty 70 s freezes must not prematurely reap vanished slots"
        );
        assert_eq!(proxy.accepted_count_for_test(), accepted_before);
        assert!(timeout(Duration::from_millis(50), waiting_target.accept())
            .await
            .is_err());

        // Through 145 cycles (290 s of capped polled time), keepalive probes
        // leave into the blackhole and the slots stay held.
        for _ in 0..125 {
            crate::stack::advance_and_poll_for_test(Duration::from_secs(70)).await;
        }
        relay.wait_dropped_from_a_past(dropped_before + 3).await;
        assert_eq!(proxy.available_permits_for_test(), 0);
        assert_eq!(proxy.accepted_count_for_test(), accepted_before);
        assert!(timeout(Duration::from_millis(50), waiting_target.accept())
            .await
            .is_err());

        // Reaching 150 cycles (300 s of capped polled time) reaps both vanished
        // streams and frees their slots for the waiting connection.
        for _ in 0..5 {
            crate::stack::advance_and_poll_for_test(Duration::from_secs(70)).await;
        }
        ended(&mut c1).await;
        ended(&mut c2).await;

        let (mut waiting_server, _) = timeout(WAIT, waiting_target.accept())
            .await
            .unwrap()
            .unwrap();
        let waiting_head = timeout(WAIT, read_head(&mut waiting_client))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&waiting_head), 200);
        ping(&mut waiting_client, &mut waiting_server).await;

        drop((waiting_client, waiting_server, held));
        let all = timeout(
            WAIT,
            proxy.acquire_permits_for_test((MAX_CONNECTIONS - 1) as u32),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(proxy.available_permits_for_test(), 0);
        drop(all);
        assert_eq!(proxy.available_permits_for_test(), MAX_CONNECTIONS - 1);
    }

    #[tokio::test]
    async fn short_freeze_with_data_in_flight_retransmits_without_abort() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let (a, b, relay) = UdpRelay::start().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();

        let (mut client, mut server) =
            open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

        // Exercise both ends of a 3 to 10 s freeze (1.5x and 5x the 2 s cap)
        // with unacknowledged payload in flight.
        for (freeze, payload, reply_payload) in [
            (
                Duration::from_secs(3),
                b"retransmit-3s".as_slice(),
                b"reply-3s".as_slice(),
            ),
            (
                Duration::from_secs(10),
                b"retransmit-10".as_slice(),
                b"reply-10".as_slice(),
            ),
        ] {
            let dropped_before = relay.dropped_from_a();
            relay.set_online(false);
            client.write_all(payload).await.unwrap();
            relay.wait_dropped_from_a_past(dropped_before).await;

            // Wake across the freeze: the 2 s cap exceeds smoltcp's 1 s RTO so
            // retransmission runs on the wake poll without aborting or resetting.
            relay.set_online(true);
            crate::stack::advance_and_poll_for_test(freeze).await;

            let mut got = vec![0u8; payload.len()];
            timeout(WAIT, server.read_exact(&mut got))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(got.as_slice(), payload);

            server.write_all(reply_payload).await.unwrap();
            let mut reply = vec![0u8; reply_payload.len()];
            timeout(WAIT, client.read_exact(&mut reply))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(reply.as_slice(), reply_payload);
            crate::stack::advance_and_poll_for_test(Duration::from_millis(50)).await;
        }

        ping(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn slow_polls_under_load_scale_timers_predictably_and_preserve_live_peer() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();

        // Leg A: polls 3 s apart exceed the 2 s cap by 1.5x, so keepalive
        // shifts from 60 s to ~90 s wall time (30 polls) and a live peer
        // survives past both 300 s and 450 s of simulated wall time.
        {
            let Pair { a, b, .. } = pair().await;
            let mut tunnel_listener = b.listen(0).unwrap();
            let proxy = ConnectProxy::bind_routed(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap();

            let (mut client, mut server) =
                open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

            let before = a.status();
            // 20 polls of 3 s = 60 s simulated wall time, 40 s stack time (< 60 s).
            for _ in 0..20 {
                crate::stack::advance_and_poll_for_test(Duration::from_secs(3)).await;
            }
            assert_eq!(
                a.status().tx_bytes,
                before.tx_bytes,
                "at 3 s polls (1.5x stretch over 2 s cap), keepalive must not fire at 60 s wall time"
            );

            // 11 more polls of 3 s = 93 s wall time, 62 s stack time (>= 60 s).
            for _ in 0..11 {
                crate::stack::advance_and_poll_for_test(Duration::from_secs(3)).await;
            }
            wait_keepalive_exchange(&a, before.tx_bytes, before.rx_bytes).await;

            // Five more stretched keepalive intervals (total 558 s wall time >
            // 450 s stretched abort): live peer survives and carries data.
            for _ in 0..5 {
                let status = a.status();
                for _ in 0..31 {
                    crate::stack::advance_and_poll_for_test(Duration::from_secs(3)).await;
                }
                wait_keepalive_exchange(&a, status.tx_bytes, status.rx_bytes).await;
            }
            ping(&mut client, &mut server).await;
        }

        // Leg B: under 3 s polls (1.5x stretch), a vanished peer's abort
        // shifts from 300 s to ~450 s wall time (150 polls).
        {
            let (a, b, relay) = UdpRelay::start().await;
            let mut tunnel_listener = b.listen(0).unwrap();
            let proxy = ConnectProxy::bind_routed(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap();

            let (mut client, _server) =
                open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;
            relay.set_online(false);

            // 105 polls of 3 s = 315 s wall time (> 300 s), 210 s stack time.
            for _ in 0..105 {
                crate::stack::advance_and_poll_for_test(Duration::from_secs(3)).await;
            }
            let mut probe_buf = [0u8; 1];
            assert!(
                timeout(Duration::from_millis(50), client.read(&mut probe_buf))
                    .await
                    .is_err(),
                "under 3 s polls (1.5x stretch), vanished stream must stay open at 315 s wall time"
            );

            // 40 more polls = 145 polls (435 s wall time, 290 s stack time).
            for _ in 0..40 {
                crate::stack::advance_and_poll_for_test(Duration::from_secs(3)).await;
            }
            assert!(
                timeout(Duration::from_millis(50), client.read(&mut probe_buf))
                    .await
                    .is_err(),
                "under 3 s polls, vanished stream must stay open at 435 s wall time"
            );

            // 6 more polls = 151 polls (453 s wall time, 302 s stack time >= 300 s).
            for _ in 0..6 {
                crate::stack::advance_and_poll_for_test(Duration::from_secs(3)).await;
            }
            ended(&mut client).await;
        }

        // Leg C: polls 1 s apart stay below the 2 s cap (1x factor), so
        // keepalive fires at ~60 s and abort fires at ~300 s unstretched.
        {
            let (a, b, relay) = UdpRelay::start().await;
            let mut tunnel_listener = b.listen(0).unwrap();
            let proxy = ConnectProxy::bind_routed(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap();

            let (mut client, _server) =
                open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;
            let dropped_before = relay.dropped_from_a();
            relay.set_online(false);

            for _ in 0..61 {
                crate::stack::advance_and_poll_for_test(Duration::from_secs(1)).await;
            }
            relay.wait_dropped_from_a_past(dropped_before).await;

            for _ in 0..234 {
                crate::stack::advance_and_poll_for_test(Duration::from_secs(1)).await;
            }
            let mut probe_buf = [0u8; 1];
            assert!(
                timeout(Duration::from_millis(50), client.read(&mut probe_buf))
                    .await
                    .is_err(),
                "at 1 s polls (1x factor), vanished stream must stay open at 295 s"
            );

            for _ in 0..6 {
                crate::stack::advance_and_poll_for_test(Duration::from_secs(1)).await;
            }
            ended(&mut client).await;
        }
    }

    #[tokio::test]
    async fn keepalive_applies_across_allowed_paths_and_refused_switch_opens_nothing() {
        let assert_client_ka = |snap: SocketKeepaliveSnapshot| {
            assert!(snap.enabled, "accepted socket must enable SO_KEEPALIVE");
            #[cfg(not(windows))]
            {
                assert_eq!(snap.time, Duration::from_secs(60));
                assert_eq!(snap.interval, Duration::from_secs(10));
            }
            assert_eq!(snap.retries, 3);
        };
        let assert_direct_ka = |snap: SocketKeepaliveSnapshot| {
            assert!(
                snap.enabled,
                "direct/bypass upstream socket must enable SO_KEEPALIVE"
            );
            #[cfg(not(windows))]
            {
                assert_eq!(snap.time, Duration::from_secs(60));
                assert_eq!(snap.interval, Duration::from_secs(60));
            }
            assert_eq!(snap.retries, 4);
        };

        let Pair { a, b, .. } = pair().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let target = TcpListener::bind(loopback()).await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let (http_target, _http_server, mut seen) = recording_server("ok").await;

        // 1. Ordinary routed proxy (no bypass): accepted + direct + mapped while on,
        //    then refused requests while off open nothing and set no upstream keepalive.
        let direct_proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();
        direct_proxy.set_resolution_for_test("direct.test", vec![target_addr.ip()]);

        let (mut client, mut upstream) = open_direct_at(
            &direct_proxy,
            &format!("direct.test:{}", target_addr.port()),
            &target,
        )
        .await;
        ping(&mut client, &mut upstream).await;
        drop((client, upstream));

        let accepted = direct_proxy.accepted_keepalives_for_test();
        assert_eq!(accepted.len(), 1);
        assert_client_ka(accepted[0]);
        let direct = direct_proxy.direct_keepalives_for_test();
        assert_eq!(direct.len(), 1);
        assert_direct_ka(direct[0]);
        assert!(direct_proxy.tunnel_keepalives_for_test().is_empty());

        through_tunnel(
            &direct_proxy,
            &format!("gw.invalid:{}", tunnel_listener.port()),
            &mut tunnel_listener,
        )
        .await;
        assert_eq!(direct_proxy.accepted_keepalives_for_test().len(), 2);
        assert_client_ka(direct_proxy.accepted_keepalives_for_test()[1]);
        assert_eq!(direct_proxy.direct_keepalives_for_test().len(), 1);
        assert_eq!(
            direct_proxy.tunnel_keepalives_for_test(),
            vec![(
                Some(Duration::from_secs(60)),
                Some(Duration::from_secs(300)),
            )]
        );

        let mut keepalive_http = http_client::<Full<Bytes>>(direct_proxy.local_addr()).await;
        let http_request = || {
            Request::builder()
                .uri(format!("http://{http_target}/"))
                .body(Full::default())
                .unwrap()
        };
        let first = keepalive_http.send_request(http_request()).await.unwrap();
        assert_eq!(first.status(), StatusCode::CREATED);
        first.into_body().collect().await.unwrap();
        seen.recv().await.unwrap();
        assert_eq!(direct_proxy.accepted_keepalives_for_test().len(), 3);
        assert_client_ka(direct_proxy.accepted_keepalives_for_test()[2]);
        assert_eq!(direct_proxy.direct_keepalives_for_test().len(), 2);
        assert_direct_ka(direct_proxy.direct_keepalives_for_test()[1]);

        direct_proxy.set_loopback_allowed(false);
        let refused_http = keepalive_http.send_request(http_request()).await.unwrap();
        assert_eq!(refused_http.status(), StatusCode::FORBIDDEN);
        assert!(seen.try_recv().is_err());
        assert_eq!(direct_proxy.accepted_keepalives_for_test().len(), 3);
        assert_eq!(direct_proxy.direct_keepalives_for_test().len(), 2);
        assert_eq!(direct_proxy.tunnel_keepalives_for_test().len(), 1);

        let mut refused_direct = send_connect(
            &direct_proxy,
            &format!("direct.test:{}", target_addr.port()),
        )
        .await;
        let head = timeout(WAIT, read_head(&mut refused_direct))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head), 403);
        assert!(timeout(Duration::from_millis(50), target.accept())
            .await
            .is_err());
        assert_eq!(direct_proxy.direct_keepalives_for_test().len(), 2);
        assert_eq!(direct_proxy.tunnel_keepalives_for_test().len(), 1);

        // 2. Loopback-bypass proxy with a 0.0.0.0/0 tunnel route: bypass + mapped
        //    get keepalives while on; refused bypass and mapped-to-loopback requests
        //    while off open neither direct sockets nor tunnel streams.
        let (loopback_tunnel, loopback_peer) = full_route_tunnel().await;
        let bypass_proxy = ConnectProxy::bind_routed_with_loopback_bypass(
            vec![
                (
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                ),
                (
                    "all".into(),
                    mapped(
                        loopback_tunnel,
                        vec![host("loopback.mapped.invalid", &["127.0.0.1"])],
                    ),
                ),
            ],
            loopback(),
        )
        .await
        .unwrap();

        let (mut client, mut upstream) =
            open_direct_at(&bypass_proxy, &target_addr.to_string(), &target).await;
        ping(&mut client, &mut upstream).await;
        drop((client, upstream));

        let accepted = bypass_proxy.accepted_keepalives_for_test();
        assert_eq!(accepted.len(), 1);
        assert_client_ka(accepted[0]);
        let direct = bypass_proxy.direct_keepalives_for_test();
        assert_eq!(direct.len(), 1);
        assert_direct_ka(direct[0]);
        assert!(bypass_proxy.tunnel_keepalives_for_test().is_empty());

        through_tunnel(
            &bypass_proxy,
            &format!("gw.invalid:{}", tunnel_listener.port()),
            &mut tunnel_listener,
        )
        .await;
        assert_eq!(bypass_proxy.accepted_keepalives_for_test().len(), 2);
        assert_client_ka(bypass_proxy.accepted_keepalives_for_test()[1]);
        assert_eq!(bypass_proxy.direct_keepalives_for_test().len(), 1);
        assert_eq!(
            bypass_proxy.tunnel_keepalives_for_test(),
            vec![(
                Some(Duration::from_secs(60)),
                Some(Duration::from_secs(300)),
            )]
        );

        bypass_proxy.set_loopback_allowed(false);
        for authority in [
            target_addr.to_string(),
            format!("localhost:{}", target_addr.port()),
            "loopback.mapped.invalid:9".to_owned(),
        ] {
            let mut client = send_connect(&bypass_proxy, &authority).await;
            let head = timeout(WAIT, read_head(&mut client))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(status_of(&head), 403, "{authority}");
        }
        assert!(timeout(Duration::from_millis(50), target.accept())
            .await
            .is_err());
        let mut udp_buf = [0u8; 64];
        assert!(
            timeout(Duration::from_millis(50), loopback_peer.recv(&mut udp_buf))
                .await
                .is_err(),
            "refused mapped loopback request must not initiate a tunnel dial"
        );
        assert_eq!(bypass_proxy.direct_keepalives_for_test().len(), 1);
        assert_eq!(bypass_proxy.tunnel_keepalives_for_test().len(), 1);
    }

    async fn send_raw_status(proxy: &ConnectProxy, request: &str) -> u16 {
        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .expect("proxy response timed out")
            .expect("proxy closed before response head");
        status_of(&head)
    }

    #[tokio::test]
    async fn mapped_name_never_triggers_host_lookup_or_hijack() {
        let Pair { a, b, .. } = pair().await;
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a.clone(), vec![host("mapped.test", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();
        let own_port = proxy.local_addr().port();
        let mut own_port_listener = b.listen(own_port).unwrap();
        let mut other_listener = b.listen(0).unwrap();
        let other_port = other_listener.port();

        // Even when the host resolver answers a non-tunnel address, mapped
        // requests never ask the host resolver in either switch mode or on the
        // proxy's own port.
        proxy.set_resolution_for_test("mapped.test", vec!["127.0.0.2".parse().unwrap()]);
        through_tunnel(
            &proxy,
            &format!("mapped.test:{other_port}"),
            &mut other_listener,
        )
        .await;
        assert_eq!(proxy.lookups_for_test("mapped.test"), 0);

        through_tunnel(
            &proxy,
            &format!("mapped.test:{own_port}"),
            &mut own_port_listener,
        )
        .await;
        assert_eq!(proxy.lookups_for_test("mapped.test"), 0);

        proxy.set_loopback_allowed(false);
        through_tunnel(
            &proxy,
            &format!("mapped.test:{other_port}"),
            &mut other_listener,
        )
        .await;
        assert_eq!(proxy.lookups_for_test("mapped.test"), 0);

        // Hostile or local host-resolver answers (loopback, 0.0.0.0, listener
        // address) must never refuse a tunnel route mapped to B_ADDR.
        let hostile_ips: [IpAddr; 3] = [
            "127.0.0.1".parse().unwrap(),
            "0.0.0.0".parse().unwrap(),
            proxy.local_addr().ip(),
        ];
        for ip in hostile_ips {
            proxy.set_resolution_for_test("mapped.test", vec![ip]);
            proxy.set_loopback_allowed(false);
            through_tunnel(
                &proxy,
                &format!("mapped.test:{other_port}"),
                &mut other_listener,
            )
            .await;
            through_tunnel(
                &proxy,
                &format!("mapped.test:{own_port}"),
                &mut own_port_listener,
            )
            .await;
            proxy.set_loopback_allowed(true);
            through_tunnel(
                &proxy,
                &format!("mapped.test:{own_port}"),
                &mut own_port_listener,
            )
            .await;
            assert_eq!(proxy.lookups_for_test("mapped.test"), 0, "ip={ip}");
        }

        // A host resolver that never answers must not delay a tunnel request.
        proxy.set_resolution_pending_for_test("mapped.test");
        for allowed in [true, false] {
            proxy.set_loopback_allowed(allowed);
            through_tunnel(
                &proxy,
                &format!("mapped.test:{other_port}"),
                &mut other_listener,
            )
            .await;
            through_tunnel(
                &proxy,
                &format!("mapped.test:{own_port}"),
                &mut own_port_listener,
            )
            .await;
        }
        assert_eq!(proxy.total_lookups_for_test(), 0);

        // A route mapped to loopback is still judged by its configured
        // addresses directly in destination_policy with zero host lookups.
        let (full_tunnel, _peer) = full_route_tunnel().await;
        let loopback_mapped = ConnectProxy::bind_routed(
            vec![(
                "loop".into(),
                mapped(full_tunnel, vec![host("mapped-loop.test", &["127.0.0.1"])]),
            )],
            loopback(),
        )
        .await
        .unwrap();
        loopback_mapped.set_resolution_pending_for_test("mapped-loop.test");
        let err = destination_policy_tracked(
            &loopback_mapped.router,
            &Authority {
                host: Host::Name("mapped-loop.test".into()),
                port: 9,
            },
            loopback_mapped.local_addr(),
            false,
            &mut OpenAttempt::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ConnectFailure::LoopbackDisabled), "{err:?}");
        let err = destination_policy_tracked(
            &loopback_mapped.router,
            &Authority {
                host: Host::Name("mapped-loop.test".into()),
                port: loopback_mapped.local_addr().port(),
            },
            loopback_mapped.local_addr(),
            true,
            &mut OpenAttempt::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ConnectFailure::SelfTarget), "{err:?}");
        assert_eq!(loopback_mapped.total_lookups_for_test(), 0);
    }

    #[tokio::test]
    async fn protected_name_is_refused_before_dns_in_all_modes() {
        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        proxy
            .replace_protected_routes(
                Vec::new(),
                protection(&["prot.test", "*.sub.prot.test"], &[]),
            )
            .unwrap()
            .wait()
            .await;
        proxy.set_resolution_for_test("prot.test", vec!["127.0.0.1".parse().unwrap()]);
        proxy.set_resolution_pending_for_test("a.sub.prot.test");
        let own_port = proxy.local_addr().port();

        for allowed in [true, false] {
            proxy.set_loopback_allowed(allowed);
            for port in [9u16, own_port] {
                for name in ["prot.test", "prot.test.", "a.sub.prot.test"] {
                    for request in [
                        format!("CONNECT {name}:{port} HTTP/1.1\r\nHost: {name}:{port}\r\n\r\n"),
                        format!(
                            "GET http://{name}:{port}/ HTTP/1.1\r\nHost: {name}:{port}\r\n\r\n"
                        ),
                    ] {
                        assert_eq!(
                            send_raw_status(&proxy, &request).await,
                            502,
                            "allowed={allowed}, port={port}, name={name}"
                        );
                    }
                }
            }
        }
        assert_eq!(
            proxy.total_lookups_for_test(),
            0,
            "protected names must never trigger host DNS"
        );

        // When the loopback bypass exempts `localhost`, it is still allowed
        // while the switch is on and refused with 403 (and no lookup) while off.
        let target = TcpListener::bind(loopback()).await.unwrap();
        let target_port = target.local_addr().unwrap().port();
        let bypass = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(Vec::new(), loopback())
                .await
                .unwrap(),
        );
        bypass
            .replace_protected_routes(Vec::new(), protection(&["localhost"], &[]))
            .unwrap()
            .wait()
            .await;
        bypass.set_resolution_for_test("localhost", vec!["127.0.0.1".parse().unwrap()]);
        let (mut client, mut server) =
            open_direct_at(&bypass, &format!("localhost:{target_port}"), &target).await;
        ping(&mut client, &mut server).await;
        assert_eq!(bypass.lookups_for_test("localhost"), 1);

        bypass.set_loopback_allowed(false);
        assert_eq!(
            send_raw_status(
                &bypass,
                &format!("CONNECT localhost:{target_port} HTTP/1.1\r\nHost: localhost:{target_port}\r\n\r\n"),
            )
            .await,
            403
        );
        assert_eq!(bypass.lookups_for_test("localhost"), 1);
    }

    #[tokio::test]
    async fn literal_localhost_is_refused_before_dns_even_when_resolver_fails() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        proxy.set_resolution_error_for_test("localhost", io::ErrorKind::NotFound);
        proxy.set_resolution_error_for_test("localhost.", io::ErrorKind::NotFound);
        let own_port = proxy.local_addr().port();

        proxy.set_loopback_allowed(false);
        for name in ["localhost", "LOCALHOST", "LocalHost."] {
            for request in [
                format!("CONNECT {name}:9 HTTP/1.1\r\nHost: {name}:9\r\n\r\n"),
                format!("GET http://{name}:9/ HTTP/1.1\r\nHost: {name}:9\r\n\r\n"),
            ] {
                assert_eq!(
                    send_raw_status(&proxy, &request).await,
                    403,
                    "failing resolver must not turn 403 into 502 for {name}"
                );
            }
        }

        for allowed in [true, false] {
            proxy.set_loopback_allowed(allowed);
            for name in ["localhost", "LOCALHOST", "LocalHost."] {
                for request in [
                    format!(
                        "CONNECT {name}:{own_port} HTTP/1.1\r\nHost: {name}:{own_port}\r\n\r\n"
                    ),
                    format!(
                        "GET http://{name}:{own_port}/ HTTP/1.1\r\nHost: {name}:{own_port}\r\n\r\n"
                    ),
                ] {
                    assert_eq!(
                        send_raw_status(&proxy, &request).await,
                        508,
                        "allowed={allowed}, name={name}"
                    );
                }
            }
        }
        assert_eq!(proxy.total_lookups_for_test(), 0);
    }

    #[tokio::test]
    async fn origin_form_and_options_star_judge_literal_host_without_lookup() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let own_port = proxy.local_addr().port();
        proxy.set_resolution_for_test("origin.test", vec!["127.0.0.1".parse().unwrap()]);
        proxy.set_resolution_for_test("own.test", vec![proxy.local_addr().ip()]);
        proxy.set_resolution_pending_for_test("hang.test");
        proxy.set_resolution_error_for_test("localhost", io::ErrorKind::NotFound);
        proxy.set_resolution_error_for_test("localhost.", io::ErrorKind::NotFound);

        for allowed in [true, false] {
            proxy.set_loopback_allowed(allowed);
            for target in ["GET / HTTP/1.1", "OPTIONS * HTTP/1.1"] {
                for host in [
                    "origin.test:9".to_owned(),
                    format!("own.test:{own_port}"),
                    "hang.test:9".to_owned(),
                    format!("hang.test:{own_port}"),
                ] {
                    let request = format!("{target}\r\nHost: {host}\r\n\r\n");
                    assert_eq!(
                        send_raw_status(&proxy, &request).await,
                        400,
                        "allowed={allowed}, request={request:?}"
                    );
                }
                for host in [
                    proxy.local_addr().to_string(),
                    format!("0.0.0.0:{own_port}"),
                    format!("[::]:{own_port}"),
                    format!("[::ffff:127.0.0.1]:{own_port}"),
                    format!("localhost:{own_port}"),
                    format!("LocalHost.:{own_port}"),
                ] {
                    let request = format!("{target}\r\nHost: {host}\r\n\r\n");
                    assert_eq!(
                        send_raw_status(&proxy, &request).await,
                        508,
                        "allowed={allowed}, request={request:?}"
                    );
                }
                for host in [
                    "127.0.0.1:9",
                    "[::1]:9",
                    "0.0.0.0:9",
                    "localhost:9",
                    "LocalHost.:9",
                ] {
                    let request = format!("{target}\r\nHost: {host}\r\n\r\n");
                    let expected = if allowed { 400 } else { 403 };
                    assert_eq!(
                        send_raw_status(&proxy, &request).await,
                        expected,
                        "allowed={allowed}, request={request:?}"
                    );
                }
            }
        }
        assert_eq!(proxy.total_lookups_for_test(), 0);
    }

    #[tokio::test]
    async fn route_and_policy_transitions_between_steps_never_bypass_checks() {
        let target = TcpListener::bind(loopback()).await.unwrap();
        let target_port = target.local_addr().unwrap().port();

        // 1. Mapped -> Unmapped between policy and select (resolves to loopback, switch off).
        {
            let Pair { a, .. } = pair().await;
            let proxy = ConnectProxy::bind_routed(
                vec![("gw".into(), mapped(a, vec![host("trans.test", &[B_ADDR])]))],
                loopback(),
            )
            .await
            .unwrap();
            proxy.set_loopback_allowed(false);
            proxy.set_resolution_for_test("trans.test", vec!["127.0.0.1".parse().unwrap()]);

            let (entered, release) = proxy.pause_next_connect_after_policy_for_test();
            let req = tokio::spawn({
                let addr = proxy.local_addr();
                async move {
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client
                        .write_all(
                            format!("CONNECT trans.test:{target_port} HTTP/1.1\r\n\r\n").as_bytes(),
                        )
                        .await
                        .unwrap();
                    let head = timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .unwrap();
                    status_of(&head)
                }
            });
            timeout(WAIT, entered).await.unwrap().unwrap();
            assert_eq!(proxy.lookups_for_test("trans.test"), 0);
            assert!(proxy.remove_route("gw"));
            release.send(()).unwrap();
            assert_eq!(timeout(WAIT, req).await.unwrap().unwrap(), 403);
            assert_eq!(proxy.lookups_for_test("trans.test"), 1);
            assert!(timeout(Duration::from_millis(50), target.accept())
                .await
                .is_err());
        }

        // 2. Mapped -> Unmapped between policy and select (resolves to own addr on own port).
        {
            let Pair { a, .. } = pair().await;
            let proxy = ConnectProxy::bind_routed(
                vec![(
                    "gw".into(),
                    mapped(a, vec![host("own-trans.test", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap();
            let own_port = proxy.local_addr().port();
            proxy.set_resolution_for_test("own-trans.test", vec![proxy.local_addr().ip()]);

            let (entered, release) = proxy.pause_next_connect_after_policy_for_test();
            let req = tokio::spawn({
                let addr = proxy.local_addr();
                async move {
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client
                        .write_all(
                            format!("CONNECT own-trans.test:{own_port} HTTP/1.1\r\n\r\n")
                                .as_bytes(),
                        )
                        .await
                        .unwrap();
                    let head = timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .unwrap();
                    status_of(&head)
                }
            });
            timeout(WAIT, entered).await.unwrap().unwrap();
            assert!(proxy.remove_route("gw"));
            release.send(()).unwrap();
            assert_eq!(timeout(WAIT, req).await.unwrap().unwrap(), 508);
            assert_eq!(proxy.lookups_for_test("own-trans.test"), 1);
        }

        // 3. Mapped `localhost` -> Unmapped between policy and select with failing resolver.
        {
            let Pair { a, .. } = pair().await;
            let proxy = ConnectProxy::bind_routed(
                vec![("gw".into(), mapped(a, vec![host("localhost", &[B_ADDR])]))],
                loopback(),
            )
            .await
            .unwrap();
            proxy.set_loopback_allowed(false);
            proxy.set_resolution_error_for_test("localhost", io::ErrorKind::NotFound);

            let (entered, release) = proxy.pause_next_connect_after_policy_for_test();
            let req = tokio::spawn({
                let addr = proxy.local_addr();
                async move {
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client
                        .write_all(
                            format!("CONNECT localhost:{target_port} HTTP/1.1\r\n\r\n").as_bytes(),
                        )
                        .await
                        .unwrap();
                    let head = timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .unwrap();
                    status_of(&head)
                }
            });
            timeout(WAIT, entered).await.unwrap().unwrap();
            assert!(proxy.remove_route("gw"));
            release.send(()).unwrap();
            assert_eq!(timeout(WAIT, req).await.unwrap().unwrap(), 403);
            assert_eq!(proxy.lookups_for_test("localhost"), 0);
        }

        // 4. Protected -> Unprotected between policy and select (resolves to loopback, switch off).
        {
            let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
            proxy
                .replace_protected_routes(Vec::new(), protection(&["unprot.test"], &[]))
                .unwrap()
                .wait()
                .await;
            proxy.set_loopback_allowed(false);
            proxy.set_resolution_for_test("unprot.test", vec!["127.0.0.1".parse().unwrap()]);

            let (entered, release) = proxy.pause_next_connect_after_policy_for_test();
            let req = tokio::spawn({
                let addr = proxy.local_addr();
                async move {
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client
                        .write_all(
                            format!("CONNECT unprot.test:{target_port} HTTP/1.1\r\n\r\n")
                                .as_bytes(),
                        )
                        .await
                        .unwrap();
                    let head = timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .unwrap();
                    status_of(&head)
                }
            });
            timeout(WAIT, entered).await.unwrap().unwrap();
            assert_eq!(proxy.lookups_for_test("unprot.test"), 0);
            proxy
                .replace_protected_routes(Vec::new(), ProtectedDestinations::default())
                .unwrap()
                .wait()
                .await;
            release.send(()).unwrap();
            assert_eq!(timeout(WAIT, req).await.unwrap().unwrap(), 403);
            assert_eq!(proxy.lookups_for_test("unprot.test"), 1);
            assert!(timeout(Duration::from_millis(50), target.accept())
                .await
                .is_err());
        }

        // 5. Unmapped -> Mapped-to-loopback between policy and select (kills s-no-recheck-in-connect).
        {
            let (full_tunnel, peer) = full_route_tunnel().await;
            let proxy = ConnectProxy::bind_routed(Vec::new(), loopback())
                .await
                .unwrap();
            proxy.set_loopback_allowed(false);
            proxy.set_resolution_for_test("now-mapped.test", vec![B_ADDR.parse().unwrap()]);

            let (entered, release) = proxy.pause_next_connect_after_policy_for_test();
            let req = tokio::spawn({
                let addr = proxy.local_addr();
                async move {
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client
                        .write_all(b"CONNECT now-mapped.test:9 HTTP/1.1\r\n\r\n")
                        .await
                        .unwrap();
                    let head = timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .unwrap();
                    status_of(&head)
                }
            });
            timeout(WAIT, entered).await.unwrap().unwrap();
            proxy
                .add_route(
                    "loop",
                    mapped(full_tunnel, vec![host("now-mapped.test", &["127.0.0.1"])]),
                )
                .unwrap();
            release.send(()).unwrap();
            assert_eq!(timeout(WAIT, req).await.unwrap().unwrap(), 403);
            let mut buf = [0u8; 64];
            assert!(timeout(Duration::from_millis(50), peer.recv(&mut buf))
                .await
                .is_err());
        }

        // 6. Mapped (safe) -> Mapped (loopback) between policy and select.
        {
            let Pair { a, .. } = pair().await;
            let (full_tunnel, peer) = full_route_tunnel().await;
            let proxy = ConnectProxy::bind_routed(
                vec![("gw".into(), mapped(a, vec![host("swap.test", &[B_ADDR])]))],
                loopback(),
            )
            .await
            .unwrap();
            proxy.set_loopback_allowed(false);
            proxy.set_resolution_pending_for_test("swap.test");

            let (entered, release) = proxy.pause_next_connect_after_policy_for_test();
            let req = tokio::spawn({
                let addr = proxy.local_addr();
                async move {
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client
                        .write_all(b"CONNECT swap.test:9 HTTP/1.1\r\n\r\n")
                        .await
                        .unwrap();
                    let head = timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .unwrap();
                    status_of(&head)
                }
            });
            timeout(WAIT, entered).await.unwrap().unwrap();
            proxy
                .replace_route(
                    "gw",
                    mapped(full_tunnel, vec![host("swap.test", &["127.0.0.1"])]),
                )
                .unwrap();
            release.send(()).unwrap();
            assert_eq!(timeout(WAIT, req).await.unwrap().unwrap(), 403);
            assert_eq!(proxy.lookups_for_test("swap.test"), 0);
            let mut buf = [0u8; 64];
            assert!(timeout(Duration::from_millis(50), peer.recv(&mut buf))
                .await
                .is_err());
        }

        // 7. Mapped -> Protected and Unmapped -> Protected between policy and select.
        {
            let Pair { a, .. } = pair().await;
            let proxy = Arc::new(
                ConnectProxy::bind_routed(
                    vec![(
                        "gw".into(),
                        mapped(a, vec![host("to-prot.test", &[B_ADDR])]),
                    )],
                    loopback(),
                )
                .await
                .unwrap(),
            );
            proxy.set_loopback_allowed(false);
            proxy.set_resolution_pending_for_test("to-prot.test");

            let (entered, release) = proxy.pause_next_connect_after_policy_for_test();
            let req = tokio::spawn({
                let addr = proxy.local_addr();
                async move {
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client
                        .write_all(b"CONNECT to-prot.test:9 HTTP/1.1\r\n\r\n")
                        .await
                        .unwrap();
                    let head = timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .unwrap();
                    status_of(&head)
                }
            });
            timeout(WAIT, entered).await.unwrap().unwrap();
            proxy
                .replace_protected_routes(Vec::new(), protection(&["to-prot.test"], &[]))
                .unwrap()
                .wait()
                .await;
            release.send(()).unwrap();
            assert_eq!(timeout(WAIT, req).await.unwrap().unwrap(), 502);
            assert_eq!(proxy.lookups_for_test("to-prot.test"), 0);

            proxy.set_loopback_allowed(true);
            proxy.set_resolution_for_test(
                "unmapped-to-prot.test",
                vec!["127.0.0.1".parse().unwrap()],
            );
            let (entered, release) = proxy.pause_next_connect_after_policy_for_test();
            let req = tokio::spawn({
                let addr = proxy.local_addr();
                async move {
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client
                        .write_all(
                            format!("CONNECT unmapped-to-prot.test:{target_port} HTTP/1.1\r\n\r\n")
                                .as_bytes(),
                        )
                        .await
                        .unwrap();
                    let head = timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .unwrap();
                    status_of(&head)
                }
            });
            timeout(WAIT, entered).await.unwrap().unwrap();
            proxy
                .replace_protected_routes(
                    Vec::new(),
                    protection(&["to-prot.test", "unmapped-to-prot.test"], &[]),
                )
                .unwrap()
                .wait()
                .await;
            release.send(()).unwrap();
            assert_eq!(timeout(WAIT, req).await.unwrap().unwrap(), 502);
            assert!(timeout(Duration::from_millis(50), target.accept())
                .await
                .is_err());
        }

        // 8. Protected -> Mapped (safe connects; loopback refuses 403), both with zero lookups.
        {
            let Pair { a, b, .. } = pair().await;
            let mut listener = b.listen(0).unwrap();
            let port = listener.port();
            let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
            proxy
                .replace_protected_routes(Vec::new(), protection(&["prot-map.test"], &[]))
                .unwrap()
                .wait()
                .await;
            proxy.set_loopback_allowed(false);
            proxy.set_resolution_pending_for_test("prot-map.test");

            let (entered, release) = proxy.pause_next_connect_after_policy_for_test();
            let req = tokio::spawn({
                let addr = proxy.local_addr();
                async move {
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client
                        .write_all(
                            format!("CONNECT prot-map.test:{port} HTTP/1.1\r\n\r\n").as_bytes(),
                        )
                        .await
                        .unwrap();
                    let head = timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .unwrap();
                    (status_of(&head), client)
                }
            });
            timeout(WAIT, entered).await.unwrap().unwrap();
            proxy
                .replace_protected_routes(
                    vec![(
                        "gw".into(),
                        mapped(a, vec![host("prot-map.test", &[B_ADDR])]),
                    )],
                    protection(&["prot-map.test"], &[]),
                )
                .unwrap()
                .wait()
                .await;
            release.send(()).unwrap();
            let (req_res, accepted) = timeout(WAIT, async { tokio::join!(req, listener.accept()) })
                .await
                .unwrap();
            let (status, client) = req_res.unwrap();
            assert_eq!(status, 200);
            exchange(client, accepted.unwrap()).await;
            assert_eq!(proxy.lookups_for_test("prot-map.test"), 0);

            let (full_tunnel, peer) = full_route_tunnel().await;
            proxy
                .replace_protected_routes(Vec::new(), protection(&["prot-map.test"], &[]))
                .unwrap()
                .wait()
                .await;
            let (entered, release) = proxy.pause_next_connect_after_policy_for_test();
            let req = tokio::spawn({
                let addr = proxy.local_addr();
                async move {
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client
                        .write_all(b"CONNECT prot-map.test:9 HTTP/1.1\r\n\r\n")
                        .await
                        .unwrap();
                    let head = timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .unwrap();
                    status_of(&head)
                }
            });
            timeout(WAIT, entered).await.unwrap().unwrap();
            proxy
                .replace_protected_routes(
                    vec![(
                        "loop".into(),
                        mapped(full_tunnel, vec![host("prot-map.test", &["127.0.0.1"])]),
                    )],
                    protection(&["prot-map.test"], &[]),
                )
                .unwrap()
                .wait()
                .await;
            release.send(()).unwrap();
            assert_eq!(timeout(WAIT, req).await.unwrap().unwrap(), 403);
            assert_eq!(proxy.lookups_for_test("prot-map.test"), 0);
            let mut buf = [0u8; 64];
            assert!(timeout(Duration::from_millis(50), peer.recv(&mut buf))
                .await
                .is_err());
        }

        // 9. Unmapped -> Mapped-to-loopback between select and connect_resolved_checked
        //    (kills s-no-recheck-in-resolved).
        {
            let (full_tunnel, peer) = full_route_tunnel().await;
            let proxy = ConnectProxy::bind_routed(Vec::new(), loopback())
                .await
                .unwrap();
            proxy.set_loopback_allowed(false);
            proxy.set_resolution_for_test("late-map.test", vec![B_ADDR.parse().unwrap()]);

            let (entered, release) = proxy.pause_next_connect_before_resolved_for_test();
            let req = tokio::spawn({
                let addr = proxy.local_addr();
                async move {
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client
                        .write_all(b"CONNECT late-map.test:9 HTTP/1.1\r\n\r\n")
                        .await
                        .unwrap();
                    let head = timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .unwrap();
                    status_of(&head)
                }
            });
            timeout(WAIT, entered).await.unwrap().unwrap();
            proxy
                .add_route(
                    "loop",
                    mapped(full_tunnel, vec![host("late-map.test", &["127.0.0.1"])]),
                )
                .unwrap();
            release.send(()).unwrap();
            assert_eq!(timeout(WAIT, req).await.unwrap().unwrap(), 403);
            let mut buf = [0u8; 64];
            assert!(timeout(Duration::from_millis(50), peer.recv(&mut buf))
                .await
                .is_err());
        }

        // 10a. Unmapped -> Host protected between select and connect_resolved_checked:
        //      DirectAttempt was registered at select, so publication cancels
        //      the connection immediately and retirement completes.
        {
            let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
            proxy.set_resolution_for_test("late-prot.test", vec!["127.0.0.1".parse().unwrap()]);

            let (entered, release) = proxy.pause_next_connect_before_resolved_for_test();
            let req = tokio::spawn({
                let addr = proxy.local_addr();
                async move {
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client
                        .write_all(
                            format!("CONNECT late-prot.test:{target_port} HTTP/1.1\r\n\r\n")
                                .as_bytes(),
                        )
                        .await
                        .unwrap();
                    timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .map(|head| status_of(&head))
                }
            });
            timeout(WAIT, entered).await.unwrap().unwrap();
            let retirement = proxy
                .replace_protected_routes(Vec::new(), protection(&["late-prot.test"], &[]))
                .unwrap();
            let _ = release.send(());
            assert_eq!(timeout(WAIT, req).await.unwrap().unwrap(), None);
            timeout(WAIT, retirement.wait()).await.unwrap();
            assert!(timeout(Duration::from_millis(50), target.accept())
                .await
                .is_err());
        }

        // 10b. Unmapped -> Resolved address protected between select and
        //      connect_resolved_checked: connect_resolved_checked catches the
        //      protected resolved IP and answers 502 without dialing the sentinel.
        {
            let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
            proxy.set_resolution_for_test("late-ip-prot.test", vec!["127.0.0.1".parse().unwrap()]);

            let (entered, release) = proxy.pause_next_connect_before_resolved_for_test();
            let req = tokio::spawn({
                let addr = proxy.local_addr();
                async move {
                    let mut client = TcpStream::connect(addr).await.unwrap();
                    client
                        .write_all(
                            format!("CONNECT late-ip-prot.test:{target_port} HTTP/1.1\r\n\r\n")
                                .as_bytes(),
                        )
                        .await
                        .unwrap();
                    let head = timeout(WAIT, read_head(&mut client))
                        .await
                        .unwrap()
                        .unwrap();
                    status_of(&head)
                }
            });
            timeout(WAIT, entered).await.unwrap().unwrap();
            let retirement = proxy
                .replace_protected_routes(Vec::new(), protection(&[], &["127.0.0.1"]))
                .unwrap();
            release.send(()).unwrap();
            assert_eq!(timeout(WAIT, req).await.unwrap().unwrap(), 502);
            timeout(WAIT, retirement.wait()).await.unwrap();
            assert!(timeout(Duration::from_millis(50), target.accept())
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn self_target_refuses_unspecified_and_ipv4_mapped_own_addresses() {
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let port = proxy.local_addr().port();
        for allowed in [true, false] {
            proxy.set_loopback_allowed(allowed);
            for host in ["0.0.0.0", "[::]", "[::ffff:127.0.0.1]"] {
                let accepted_before = proxy.accepted_count_for_test();
                let request =
                    format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n");
                assert_eq!(
                    send_raw_status(&proxy, &request).await,
                    508,
                    "allowed={allowed}, host={host}"
                );
                assert_eq!(
                    proxy.accepted_count_for_test(),
                    accepted_before + 1,
                    "self-target must not open a second hop for {host}"
                );
            }
        }
    }

    #[tokio::test]
    async fn mixed_address_resolution_refuses_loopback_regardless_of_order() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let proxy = Arc::new(
            ConnectProxy::bind_routed(vec![("gw".into(), route(a))], loopback())
                .await
                .unwrap(),
        );
        proxy.set_loopback_allowed(false);
        proxy.set_resolution_for_test(
            "second-loop.test",
            vec![B_ADDR.parse().unwrap(), "127.0.0.1".parse().unwrap()],
        );
        proxy.set_resolution_for_test(
            "first-loop.test",
            vec!["127.0.0.1".parse().unwrap(), B_ADDR.parse().unwrap()],
        );
        for name in ["second-loop.test", "first-loop.test"] {
            let request = format!("CONNECT {name}:{port} HTTP/1.1\r\nHost: {name}:{port}\r\n\r\n");
            assert_eq!(send_raw_status(&proxy, &request).await, 403, "{name}");
        }
        assert!(
            timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "refused mixed resolution must not open a tunnel connection"
        );

        // ConnectFailure::kind distinguishes self-target, loopback, and
        // protected refusals in unit assertions.
        assert_eq!(
            ConnectFailure::SelfTarget.kind(),
            ConnectFailureKind::SelfTarget
        );
        assert_eq!(
            ConnectFailure::LoopbackDisabled.kind(),
            ConnectFailureKind::LoopbackDisabled
        );
        assert_eq!(
            ConnectFailure::from(protected_destination()).kind(),
            ConnectFailureKind::Io(io::ErrorKind::PermissionDenied)
        );
    }

    #[tokio::test]
    async fn checked_name_reuses_single_resolution_without_second_lookup() {
        // Direct path on the proxy's own port resolves once and reuses that answer.
        let direct_proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let own_port = direct_proxy.local_addr().port();
        // macOS needs an alias for 127.0.0.2; ::1 is distinct from the IPv4 listener.
        direct_proxy.set_resolution_for_test("once-direct.test", vec!["::1".parse().unwrap()]);
        let status = send_raw_status(
            &direct_proxy,
            &format!(
                "CONNECT once-direct.test:{own_port} HTTP/1.1\r\nHost: once-direct.test:{own_port}\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 502);
        assert_eq!(direct_proxy.lookups_for_test("once-direct.test"), 1);

        // Tunnel path with switch off: mutating the resolver after policy must
        // not trigger a second lookup or change the already checked answer.
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let proxy = ConnectProxy::bind_routed(vec![("gw".into(), route(a))], loopback())
            .await
            .unwrap();
        proxy.set_loopback_allowed(false);
        proxy.set_resolution_for_test("once-tunnel.test", vec![B_ADDR.parse().unwrap()]);

        let (entered, release) = proxy.pause_next_connect_after_policy_for_test();
        let req = tokio::spawn({
            let addr = proxy.local_addr();
            async move {
                let mut client = TcpStream::connect(addr).await.unwrap();
                client
                    .write_all(
                        format!(
                            "CONNECT once-tunnel.test:{port} HTTP/1.1\r\nHost: once-tunnel.test:{port}\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                let head = timeout(WAIT, read_head(&mut client))
                    .await
                    .unwrap()
                    .unwrap();
                (status_of(&head), client)
            }
        });
        timeout(WAIT, entered).await.unwrap().unwrap();
        assert_eq!(proxy.lookups_for_test("once-tunnel.test"), 1);
        proxy.set_resolution_for_test("once-tunnel.test", vec!["127.0.0.1".parse().unwrap()]);
        release.send(()).unwrap();

        let (req_res, accepted) = timeout(WAIT, async { tokio::join!(req, listener.accept()) })
            .await
            .unwrap();
        let (status, client) = req_res.unwrap();
        assert_eq!(status, 200);
        assert_eq!(proxy.lookups_for_test("once-tunnel.test"), 1);
        exchange(client, accepted.unwrap()).await;
    }

    #[tokio::test]
    async fn restart_listener_preserves_loopback_switch_probe_and_keepalive() {
        let target = TcpListener::bind(loopback()).await.unwrap();
        let authority = target.local_addr().unwrap().to_string();
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();

        proxy.set_loopback_allowed(false);
        timeout(WAIT, proxy.restart_listener())
            .await
            .unwrap()
            .unwrap();
        assert!(timeout(WAIT, proxy.probe_listener())
            .await
            .unwrap()
            .unwrap());
        let refused = send_raw_status(
            &proxy,
            &format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n"),
        )
        .await;
        assert_eq!(refused, 403);
        assert!(timeout(Duration::from_millis(50), target.accept())
            .await
            .is_err());

        proxy.set_loopback_allowed(true);
        timeout(WAIT, proxy.restart_listener())
            .await
            .unwrap()
            .unwrap();
        let (mut client, mut upstream) = open_direct_at(&proxy, &authority, &target).await;
        ping(&mut client, &mut upstream).await;
        let accepted = proxy.accepted_keepalives_for_test();
        assert!(accepted.len() >= 3, "{accepted:?}");
        assert!(accepted
            .iter()
            .all(|snap| snap.enabled && snap.retries == 3));
        assert_eq!(proxy.direct_keepalives_for_test().len(), 1);
    }

    #[tokio::test]
    async fn tunnel_outage_starting_before_probe_survives_under_three_minutes_and_aborts_past_it() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let quiet_before = 59u64;

        // 175 s outage starting 59 s after the last segment (< 180 s worst-case
        // guarantee): probe 4 fires at 240 s after the path returns and keeps
        // the stream alive past the 300 s mark.
        {
            let (a, b, relay) = UdpRelay::start().await;
            let mut tunnel_listener = b.listen(0).unwrap();
            let proxy = ConnectProxy::bind_routed(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap();
            let (mut client, mut server) =
                open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

            crate::stack::advance_polled_for_test(Duration::from_secs(quiet_before)).await;
            let dropped_before = relay.dropped_from_a();
            relay.set_online(false);
            crate::stack::advance_polled_for_test(Duration::from_secs(175)).await;
            assert!(relay.dropped_from_a() - dropped_before >= 3);

            let status = a.status();
            relay.set_online(true);
            crate::stack::advance_polled_for_test(Duration::from_secs(7)).await;
            wait_keepalive_exchange(&a, status.tx_bytes, status.rx_bytes).await;
            crate::stack::advance_polled_for_test(Duration::from_secs(60)).await;
            ping(&mut client, &mut server).await;
        }

        // 185 s outage starting 59 s after the last segment (> 180 s worst-case
        // guarantee): all four probes (60, 120, 180, 240 s) are lost before the
        // path returns, so the 300 s timeout aborts the stream.
        {
            let (a, b, relay) = UdpRelay::start().await;
            let mut tunnel_listener = b.listen(0).unwrap();
            let proxy = ConnectProxy::bind_routed(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap();
            let (mut client, _server) =
                open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

            crate::stack::advance_polled_for_test(Duration::from_secs(quiet_before)).await;
            let dropped_before = relay.dropped_from_a();
            relay.set_online(false);
            crate::stack::advance_polled_for_test(Duration::from_secs(185)).await;
            assert!(relay.dropped_from_a() - dropped_before >= 4);

            relay.set_online(true);
            crate::stack::advance_polled_for_test(Duration::from_secs(301 - quiet_before - 185))
                .await;
            ended(&mut client).await;
        }
    }

    #[tokio::test]
    async fn backed_off_retransmission_waits_remaining_polled_rto_after_freeze() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let (a, b, relay) = UdpRelay::start().await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();
        let (mut client, mut server) =
            open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

        let dropped_before = relay.dropped_from_a();
        relay.set_online(false);
        client.write_all(b"backed-off").await.unwrap();
        relay.wait_dropped_from_a_past(dropped_before).await;
        // Twenty seconds of polled time backs off smoltcp's RTO past 2 s.
        crate::stack::advance_polled_for_test(Duration::from_secs(20)).await;
        assert!(relay.dropped_from_a() - dropped_before >= 4);

        relay.set_online(true);
        // A 600 s freeze advances the stack clock by only 2 s on wake, so a
        // backed-off retransmission does not fire on the wake poll.
        crate::stack::advance_and_poll_for_test(Duration::from_secs(600)).await;
        let mut got = [0u8; 10];
        let mut read_fut = Box::pin(server.read_exact(&mut got));
        assert!(
            timeout(Duration::from_millis(200), &mut read_fut)
                .await
                .is_err(),
            "a backed-off RTO (> 2 s remaining) must not fire on the wake poll"
        );

        let mut waited = 0u64;
        let mut delivered = false;
        while waited < 60 {
            crate::stack::advance_polled_for_test(Duration::from_secs(1)).await;
            waited += 1;
            if let Ok(result) = timeout(Duration::from_millis(50), &mut read_fut).await {
                result.unwrap();
                delivered = true;
                break;
            }
        }
        if !delivered {
            timeout(WAIT, &mut read_fut).await.unwrap().unwrap();
        }
        assert!(
            (1..=60).contains(&waited),
            "backed-off segment must retransmit within smoltcp's 60 s max RTO (waited={waited} s)"
        );
        assert_eq!(&got, b"backed-off");
    }

    #[derive(Clone, Debug)]
    struct OutcomeEvent {
        level: String,
        target: String,
        message: String,
        fields: Vec<(String, String)>,
    }

    impl OutcomeEvent {
        fn field(&self, name: &str) -> Option<&str> {
            self.fields
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        }
    }

    #[derive(Clone, Default)]
    struct OutcomeEvents(Arc<Mutex<Vec<OutcomeEvent>>>);

    impl OutcomeEvents {
        fn snapshot(&self) -> Vec<OutcomeEvent> {
            self.0.lock().clone()
        }

        fn clear(&self) {
            self.0.lock().clear();
        }

        fn by_message(&self, message: &str) -> Vec<OutcomeEvent> {
            self.0
                .lock()
                .iter()
                .filter(|event| event.message == message)
                .cloned()
                .collect()
        }

        fn warns_on_proxy(&self) -> Vec<OutcomeEvent> {
            self.0
                .lock()
                .iter()
                .filter(|event| event.target == "chan_wireguard::proxy" && event.level == "WARN")
                .cloned()
                .collect()
        }
    }

    impl tracing::Subscriber for OutcomeEvents {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            struct Visitor {
                message: String,
                fields: Vec<(String, String)>,
            }
            impl tracing::field::Visit for Visitor {
                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    if field.name() == "message" {
                        self.message = value.to_owned();
                    } else {
                        self.fields.push((field.name().into(), value.to_owned()));
                    }
                }

                fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                    self.fields.push((field.name().into(), value.to_string()));
                }

                fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
                    self.fields.push((field.name().into(), value.to_string()));
                }

                fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
                    self.fields.push((field.name().into(), value.to_string()));
                }

                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
                    let rendered = format!("{value:?}");
                    if field.name() == "message" {
                        self.message = rendered;
                    } else {
                        self.fields.push((field.name().into(), rendered));
                    }
                }
            }
            let mut visitor = Visitor {
                message: String::new(),
                fields: Vec::new(),
            };
            event.record(&mut visitor);
            self.0.lock().push(OutcomeEvent {
                level: event.metadata().level().to_string(),
                target: event.metadata().target().to_owned(),
                message: visitor.message,
                fields: visitor.fields,
            });
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    fn capture_outcomes() -> (
        OutcomeEvents,
        tracing::Dispatch,
        tracing::dispatcher::DefaultGuard,
    ) {
        let events = OutcomeEvents::default();
        let dispatch = tracing::Dispatch::new(events.clone());
        // Register a second dispatcher so tracing-core queries interest on
        // every callsite even after parallel tests already touched it.
        let second = tracing::Dispatch::new(OutcomeEvents::default());
        let guard = tracing::dispatcher::set_default(&dispatch);
        (events, second, guard)
    }

    fn assert_outcome_privacy(event: &OutcomeEvent, forbidden: &[&str], allowed_keys: &[&str]) {
        assert_eq!(event.target, "chan_wireguard::proxy", "{event:?}");
        for (key, value) in &event.fields {
            assert!(
                allowed_keys.contains(&key.as_str()),
                "unexpected field {key:?}={value:?} in {event:?}"
            );
            for bad in forbidden {
                assert!(
                    !key.contains(bad) && !value.contains(bad),
                    "forbidden token {bad:?} leaked into field {key:?}={value:?} of {event:?}"
                );
            }
        }
        for bad in forbidden {
            assert!(
                !event.message.contains(bad),
                "forbidden token {bad:?} leaked into message of {event:?}"
            );
        }
    }

    const WARN_ALLOWED_KEYS: &[&str] = &[
        "seq",
        "route",
        "stage",
        "status",
        "error",
        "elapsed_ms",
        "local_handshake",
        "active_connections",
        "suppressed",
    ];

    const SUCCEEDED_ALLOWED_KEYS: &[&str] = &[
        "seq",
        "route",
        "status",
        "elapsed_ms",
        "local_handshake",
        "active_connections",
    ];

    const SUMMARY_ALLOWED_KEYS: &[&str] = &[
        "ok",
        "policy",
        "resolve",
        "session_wait",
        "syn_reset",
        "tunnel_closed",
        "dial",
        "deadline",
        "head",
        "local",
        "dropped",
        "suppressed",
        "active_connections",
        "max_ok_ms",
    ];

    async fn wait_active_connections(proxy: &ConnectProxy, expected: usize) {
        timeout(WAIT, async {
            while proxy.active_connections_for_test() != expected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("proxy active_connections did not reach expected value");
    }

    async fn wait_connections_finished(proxy: &ConnectProxy, target: u64) {
        timeout(WAIT, async {
            while proxy.connections_finished_for_test() < target {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("proxy connections_finished did not advance");
    }

    async fn wait_summary_ticks(proxy: &ConnectProxy, target: u64) {
        timeout(WAIT, async {
            while proxy.summary_ticks_for_test() < target {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("proxy summary_ticks did not reach target");
    }

    async fn wait_pair_live(a: &Tunnel, b: &Tunnel) {
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let (c, s) = timeout(WAIT, async {
            tokio::join!(a.connect(b_port(port)), listener.accept())
        })
        .await
        .unwrap();
        drop(c.unwrap());
        drop(s.unwrap());
        drop(listener);
        timeout(WAIT, async {
            while !matches!(a.status().handshake, crate::HandshakeState::Live(_)) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("tunnel handshake must become Live");
    }

    async fn unused_loopback_port() -> u16 {
        let bound = TcpListener::bind(loopback()).await.unwrap();
        let port = bound.local_addr().unwrap().port();
        drop(bound);
        port
    }

    async fn raw_request_status(proxy: &ConnectProxy, request: &str) -> (SocketAddr, u16) {
        let finished_before = proxy.connections_finished_for_test();
        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        let peer = client.local_addr().unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .expect("proxy must return a response head");
        let status = status_of(&head);
        drop(client);
        wait_connections_finished(proxy, finished_before + 1).await;
        (peer, status)
    }

    /// Pin every failure stage, every route label, every `local_handshake`
    /// state, and confirm that no address, host name, request text, or error
    /// `Display` string appears in any field of the emitted events.
    // Current-thread so the thread-local tracing subscriber captures every
    // spawned proxy task without cross-thread gaps.
    #[tokio::test(flavor = "current_thread")]
    async fn outcome_logs_cover_every_stage_route_handshake_and_omit_addresses() {
        let (events, _second, _guard) = capture_outcomes();

        // 1. Live tunnel pair for mapped, address, syn-reset, local, deadline,
        //    and tunnel-closed stages.
        let Pair { a, b, .. } = pair().await;
        wait_pair_live(&a, &b).await;

        let proxy = Arc::new(
            ConnectProxy::bind_routed_with_loopback_bypass(
                vec![(
                    "gw".into(),
                    mapped(
                        a.clone(),
                        vec![
                            host("mapped-secret.example.test", &[B_ADDR]),
                            host("empty-family.example.test", &[]),
                        ],
                    ),
                )],
                loopback(),
            )
            .await
            .unwrap(),
        );
        let proxy_addr = proxy.local_addr().to_string();
        let base_forbidden = [
            "127.0.0.1",
            "::1",
            A_ADDR,
            B_ADDR,
            "0.0.0.0",
            proxy_addr.as_str(),
            "mapped-secret.example.test",
            "empty-family.example.test",
            "secret-resolve.example.test",
            "secret-empty.example.test",
            "secret-pending.example.test",
            "protected-secret.example.test",
            "secret-req-path",
            "secret-garbage-token",
            "Zm9vOmJhcg==",
            "test resolver failed",
            "unconfigured test resolution",
            "the mapped name has no address",
            "the tunnel has no",
            "the destination requires",
            "the tunnel is closed",
            "outside the peer's allowed IPs",
            "connection refused",
            "Connection refused",
        ];

        let assert_single_fail = |events: &OutcomeEvents,
                                  peer: SocketAddr,
                                  route: &str,
                                  stage: &str,
                                  status: u16,
                                  error: &str,
                                  handshake: &str| {
            let fails = events.by_message("proxy open failed");
            assert_eq!(fails.len(), 1, "stage={stage}: {:?}", events.snapshot());
            let ev = &fails[0];
            assert_eq!(ev.level, "WARN");
            assert_eq!(ev.target, "chan_wireguard::proxy");
            assert_eq!(ev.field("route"), Some(route), "{ev:?}");
            assert_eq!(ev.field("stage"), Some(stage), "{ev:?}");
            assert_eq!(
                ev.field("status"),
                Some(status.to_string().as_str()),
                "{ev:?}"
            );
            assert_eq!(ev.field("error"), Some(error), "{ev:?}");
            assert_eq!(ev.field("local_handshake"), Some(handshake), "{ev:?}");
            assert!(
                ev.field("seq")
                    .and_then(|s| s.parse::<u64>().ok())
                    .is_some(),
                "{ev:?}"
            );
            assert!(
                ev.field("elapsed_ms")
                    .and_then(|s| s.parse::<u64>().ok())
                    .is_some(),
                "{ev:?}"
            );
            assert!(
                ev.field("active_connections")
                    .and_then(|s| s.parse::<usize>().ok())
                    .is_some_and(|n| n >= 1),
                "{ev:?}"
            );
            assert!(ev.field("suppressed").is_none(), "{ev:?}");
            let peer_str = peer.to_string();
            let mut forbidden: Vec<&str> = base_forbidden.to_vec();
            forbidden.push(peer_str.as_str());
            assert_outcome_privacy(ev, &forbidden, WARN_ALLOWED_KEYS);
        };

        // Stage: head (bad CONNECT authority -> 400).
        events.clear();
        let (peer, status) =
            raw_request_status(&proxy, "CONNECT badhost HTTP/1.1\r\nHost: badhost\r\n\r\n").await;
        assert_eq!(status, 400);
        assert_single_fail(&events, peer, "none", "head", 400, "none", "not_sampled");

        // Stage: head (origin-form forward -> 400).
        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            "GET /secret-req-path HTTP/1.1\r\nHost: example.invalid\r\n\r\n",
        )
        .await;
        assert_eq!(status, 400);
        assert_single_fail(&events, peer, "none", "head", 400, "none", "not_sampled");

        // Stage: head (hyper parse error -> 400).
        events.clear();
        let (peer, status) = raw_request_status(&proxy, "secret-garbage-token\r\n\r\n").await;
        assert_eq!(status, 400);
        assert_single_fail(&events, peer, "none", "head", 400, "none", "not_sampled");

        // Stage: head (hyper head over 64 KiB -> 431).
        events.clear();
        let mut huge_client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        let peer = huge_client.local_addr().unwrap();
        let mut huge = b"GET http://127.0.0.1:80/secret-req-path HTTP/1.1\r\nX-Big: ".to_vec();
        huge.extend(std::iter::repeat_n(b'a', MAX_HEAD + 4096));
        let _ = huge_client.write_all(&huge).await;
        let head = timeout(WAIT, read_head(&mut huge_client))
            .await
            .unwrap()
            .expect("oversized head must answer 431");
        let status = status_of(&head);
        drop(huge_client);
        wait_active_connections(&proxy, 0).await;
        assert_eq!(status, 431);
        assert_single_fail(&events, peer, "none", "head", 431, "none", "not_sampled");

        // Stage: head (forwarded upstream closes before sending a response head -> 502).
        events.clear();
        let eof_listener = TcpListener::bind(loopback()).await.unwrap();
        let eof_addr = eof_listener.local_addr().unwrap();
        let eof_task = tokio::spawn(async move {
            let (sock, _) = eof_listener.accept().await.unwrap();
            drop(sock);
        });
        let (peer, status) = raw_request_status(
            &proxy,
            &format!("GET http://{eof_addr}/secret-req-path HTTP/1.1\r\nHost: {eof_addr}\r\n\r\n"),
        )
        .await;
        eof_task.await.unwrap();
        assert_eq!(status, 502);
        let fails = events.by_message("proxy open failed");
        assert_eq!(fails.len(), 1, "{:?}", events.snapshot());
        assert_eq!(fails[0].field("route"), Some("loopback"));
        assert_eq!(fails[0].field("stage"), Some("head"));
        assert_eq!(fails[0].field("status"), Some("502"));
        assert_eq!(fails[0].field("local_handshake"), Some("not_sampled"));
        assert_outcome_privacy(&fails[0], &base_forbidden, WARN_ALLOWED_KEYS);
        let _ = peer;

        // Stage: policy (self-target -> 508; origin-form -> 508; loopback disabled -> 403).
        proxy.advance_rate_limit_clock_for_test(Duration::from_secs(11));
        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            &format!("CONNECT {proxy_addr} HTTP/1.1\r\nHost: {proxy_addr}\r\n\r\n"),
        )
        .await;
        assert_eq!(status, 508);
        assert_single_fail(
            &events,
            peer,
            "loopback",
            "policy",
            508,
            "none",
            "not_sampled",
        );

        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            &format!("GET /secret-req-path HTTP/1.1\r\nHost: {proxy_addr}\r\n\r\n"),
        )
        .await;
        assert_eq!(status, 508);
        assert_single_fail(&events, peer, "none", "policy", 508, "none", "not_sampled");

        proxy.set_loopback_allowed(false);
        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            "CONNECT 127.0.0.1:80 HTTP/1.1\r\nHost: 127.0.0.1:80\r\n\r\n",
        )
        .await;
        assert_eq!(status, 403);
        assert_single_fail(
            &events,
            peer,
            "loopback",
            "policy",
            403,
            "none",
            "not_sampled",
        );
        proxy.set_loopback_allowed(true);

        // Stage: resolve (resolver error with host name in Display -> 502; empty -> 502).
        proxy.set_resolution_error_for_test("secret-resolve.example.test", io::ErrorKind::NotFound);
        proxy.set_resolution_for_test("secret-empty.example.test", Vec::new());
        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            "CONNECT secret-resolve.example.test:443 HTTP/1.1\r\nHost: secret-resolve.example.test:443\r\n\r\n",
        )
        .await;
        assert_eq!(status, 502);
        assert_single_fail(
            &events,
            peer,
            "none",
            "resolve",
            502,
            "NotFound",
            "not_sampled",
        );

        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            "CONNECT secret-empty.example.test:443 HTTP/1.1\r\nHost: secret-empty.example.test:443\r\n\r\n",
        )
        .await;
        assert_eq!(status, 502);
        assert_single_fail(
            &events,
            peer,
            "none",
            "resolve",
            502,
            "NotFound",
            "not_sampled",
        );

        // Stage: dial (loopback bypass -> route="loopback"; plain proxy -> route="direct").
        let dead_port = unused_loopback_port().await;
        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            &format!(
                "CONNECT 127.0.0.1:{dead_port} HTTP/1.1\r\nHost: 127.0.0.1:{dead_port}\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 502);
        assert_single_fail(
            &events,
            peer,
            "loopback",
            "dial",
            502,
            "ConnectionRefused",
            "not_sampled",
        );

        let direct_proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        events.clear();
        let (peer, status) = raw_request_status(
            &direct_proxy,
            &format!(
                "CONNECT 127.0.0.1:{dead_port} HTTP/1.1\r\nHost: 127.0.0.1:{dead_port}\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 502);
        assert_single_fail(
            &events,
            peer,
            "direct",
            "dial",
            502,
            "ConnectionRefused",
            "not_sampled",
        );
        drop(direct_proxy);

        // Stage: syn-reset (mapped + address on live tunnel, nothing listening on port 81).
        proxy.advance_rate_limit_clock_for_test(Duration::from_secs(11));
        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            "CONNECT mapped-secret.example.test:81 HTTP/1.1\r\nHost: mapped-secret.example.test:81\r\n\r\n",
        )
        .await;
        assert_eq!(status, 502);
        assert_single_fail(
            &events,
            peer,
            "mapped",
            "syn-reset",
            502,
            "ConnectionRefused",
            "live",
        );

        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            &format!("CONNECT {B_ADDR}:81 HTTP/1.1\r\nHost: {B_ADDR}:81\r\n\r\n"),
        )
        .await;
        assert_eq!(status, 502);
        assert_single_fail(
            &events,
            peer,
            "address",
            "syn-reset",
            502,
            "ConnectionRefused",
            "live",
        );

        // Stage: local (mapped host with no matching tunnel address family -> AddrNotAvailable).
        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            "CONNECT empty-family.example.test:80 HTTP/1.1\r\nHost: empty-family.example.test:80\r\n\r\n",
        )
        .await;
        assert_eq!(status, 502);
        assert_single_fail(
            &events,
            peer,
            "mapped",
            "local",
            502,
            "AddrNotAvailable",
            "live",
        );

        // Stage: policy on protected route (route="protected", error=PermissionDenied, status=502).
        proxy
            .replace_protected_routes(
                vec![(
                    "gw".into(),
                    mapped(
                        a.clone(),
                        vec![
                            host("mapped-secret.example.test", &[B_ADDR]),
                            host("empty-family.example.test", &[]),
                        ],
                    ),
                )],
                protection(&["protected-secret.example.test"], &[]),
            )
            .unwrap()
            .wait()
            .await;
        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            "CONNECT protected-secret.example.test:443 HTTP/1.1\r\nHost: protected-secret.example.test:443\r\n\r\n",
        )
        .await;
        assert_eq!(status, 502);
        assert_single_fail(
            &events,
            peer,
            "protected",
            "policy",
            502,
            "PermissionDenied",
            "not_sampled",
        );

        // Stage: deadline on live tunnel with peer vanished -> 504, route="mapped", local_handshake="live".
        drop(b);
        proxy.set_connect_timeout_for_test(Duration::from_millis(80));
        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            "CONNECT mapped-secret.example.test:80 HTTP/1.1\r\nHost: mapped-secret.example.test:80\r\n\r\n",
        )
        .await;
        assert_eq!(status, 504);
        assert_single_fail(&events, peer, "mapped", "deadline", 504, "none", "live");
        let deadline_ms: u64 = events.by_message("proxy open failed")[0]
            .field("elapsed_ms")
            .unwrap()
            .parse()
            .unwrap();
        assert!(deadline_ms >= 50, "deadline_ms={deadline_ms}");

        // Stage: deadline on pending host DNS -> 504, route="none", local_handshake="not_sampled".
        proxy.set_resolution_pending_for_test("secret-pending.example.test");
        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            "CONNECT secret-pending.example.test:443 HTTP/1.1\r\nHost: secret-pending.example.test:443\r\n\r\n",
        )
        .await;
        assert_eq!(status, 504);
        assert_single_fail(
            &events,
            peer,
            "none",
            "deadline",
            504,
            "none",
            "not_sampled",
        );

        // Stage: tunnel-closed (shut down live tunnel -> ConnectionAborted).
        a.shut_down();
        a.stopped().await;
        events.clear();
        let (peer, status) = raw_request_status(
            &proxy,
            "CONNECT mapped-secret.example.test:80 HTTP/1.1\r\nHost: mapped-secret.example.test:80\r\n\r\n",
        )
        .await;
        assert_eq!(status, 502);
        assert_single_fail(
            &events,
            peer,
            "mapped",
            "tunnel-closed",
            502,
            "ConnectionAborted",
            "live",
        );
        drop(proxy);

        // Stage: session-wait with local_handshake="never".
        let (silent, _silent_sock) = silent_tunnel().await;
        let silent_proxy = ConnectProxy::bind_routed(
            vec![(
                "silent".into(),
                mapped(silent, vec![host("mapped-secret.example.test", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();
        silent_proxy.set_session_timeout_for_test(Duration::from_millis(60));
        events.clear();
        let (peer, status) = raw_request_status(
            &silent_proxy,
            "CONNECT mapped-secret.example.test:80 HTTP/1.1\r\nHost: mapped-secret.example.test:80\r\n\r\n",
        )
        .await;
        assert_eq!(status, 502);
        assert_single_fail(
            &events,
            peer,
            "mapped",
            "session-wait",
            502,
            "TimedOut",
            "never",
        );
        drop(silent_proxy);

        // Stage: session-wait with local_handshake="lost".
        let _clock = crate::clock::test_offset_guard();
        let Pair { a: a2, b: b2, .. } = pair().await;
        wait_pair_live(&a2, &b2).await;
        drop(b2);
        crate::clock::advance(Duration::from_secs(181));
        timeout(WAIT, async {
            while !matches!(a2.status().handshake, crate::HandshakeState::Lost(_)) {
                tokio::time::sleep(TICK).await;
            }
        })
        .await
        .expect("expired session must transition to Lost");
        let lost_proxy = ConnectProxy::bind(vec![a2], loopback()).await.unwrap();
        lost_proxy.set_session_timeout_for_test(Duration::from_millis(60));
        events.clear();
        let (peer, status) = raw_request_status(
            &lost_proxy,
            &format!("CONNECT {B_ADDR}:80 HTTP/1.1\r\nHost: {B_ADDR}:80\r\n\r\n"),
        )
        .await;
        assert_eq!(status, 502);
        assert_single_fail(
            &events,
            peer,
            "address",
            "session-wait",
            502,
            "TimedOut",
            "lost",
        );
    }

    /// A written 200 CONNECT emits zero warn events and one debug event after
    /// hyper writes the 200; when the client resets the socket before hyper
    /// writes the 200, zero 200 debug events are emitted and a drop-before-answer
    /// warn is recorded instead.
    #[tokio::test(flavor = "current_thread")]
    async fn outcome_connect_200_logs_debug_only_after_write_and_warns_on_write_failure() {
        let (events, _second, _guard) = capture_outcomes();
        let Pair { a, b, .. } = pair().await;
        wait_pair_live(&a, &b).await;
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();

        let proxy = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a.clone(), vec![host("mapped-ok.example.test", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();
        let proxy_addr = proxy.local_addr().to_string();
        let forbidden = [
            "127.0.0.1",
            "::1",
            A_ADDR,
            B_ADDR,
            proxy_addr.as_str(),
            "mapped-ok.example.test",
            "Zm9vOmJhcg==",
        ];

        // Part A: normal 200 CONNECT paused at hyper's socket write proves 0
        // "proxy open succeeded" events before the write, then exactly 1 debug
        // event (and 0 warns) after the write, with "CONNECT established" kept.
        events.clear();
        let (write_entered, write_release) = proxy.pause_next_client_write_for_test();
        let mut client = send_connect(&proxy, &format!("mapped-ok.example.test:{port}")).await;
        let ((), server) = timeout(WAIT, async {
            tokio::join!(async { write_entered.await.unwrap() }, listener.accept())
        })
        .await
        .unwrap();
        let mut server = server.unwrap();
        // `connect()` has already returned `Ok(200)` and hyper is poised at
        // `poll_write`: the 200 outcome must NOT have been logged yet.
        assert!(
            events.by_message("proxy open succeeded").is_empty(),
            "200 must not be logged before hyper writes it: {:?}",
            events.snapshot()
        );
        let _ = write_release.send(());
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .expect("200 head");
        assert_eq!(status_of(&head), 200);
        ping(&mut client, &mut server).await;
        drop(client);
        drop(server);
        wait_active_connections(&proxy, 0).await;

        assert!(
            events.warns_on_proxy().is_empty(),
            "200 CONNECT must produce zero warns: {:?}",
            events.snapshot()
        );
        let ok_events = events.by_message("proxy open succeeded");
        assert_eq!(ok_events.len(), 1, "{:?}", events.snapshot());
        assert_eq!(ok_events[0].level, "DEBUG");
        assert_eq!(ok_events[0].field("route"), Some("mapped"));
        assert_eq!(ok_events[0].field("status"), Some("200"));
        assert_eq!(ok_events[0].field("local_handshake"), Some("live"));
        assert!(ok_events[0]
            .field("elapsed_ms")
            .and_then(|s| s.parse::<u64>().ok())
            .is_some());
        assert!(ok_events[0]
            .field("seq")
            .and_then(|s| s.parse::<u64>().ok())
            .is_some());
        assert!(ok_events[0]
            .field("active_connections")
            .and_then(|s| s.parse::<usize>().ok())
            .is_some_and(|n| n >= 1));
        assert_outcome_privacy(&ok_events[0], &forbidden, SUCCEEDED_ALLOWED_KEYS);
        assert_eq!(
            events.by_message("CONNECT established").len(),
            1,
            "existing debug line must stay intact"
        );

        // Part B: hyper's write of 200 fails with BrokenPipe -> `OnUpgrade`
        // resolves with `Err`: zero 200 debug events must be recorded, and one
        // drop-before-answer warn must fire instead.
        events.clear();
        let finished_before = proxy.connections_finished_for_test();
        proxy.fail_next_client_write_for_test(io::ErrorKind::BrokenPipe);
        let fail_client = send_connect(&proxy, &format!("mapped-ok.example.test:{port}")).await;
        let accepted = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        drop(accepted);
        wait_connections_finished(&proxy, finished_before + 1).await;
        drop(fail_client);

        assert!(
            events.by_message("proxy open succeeded").is_empty(),
            "200 must not be logged when hyper fails to write it: {:?}",
            events.snapshot()
        );
        let drops = events.by_message("proxy request ended before an answer");
        assert_eq!(drops.len(), 1, "{:?}", events.snapshot());
        assert_eq!(drops[0].level, "WARN");
        assert_eq!(drops[0].field("route"), Some("mapped"));
        assert_eq!(drops[0].field("stage"), Some("head"));
        assert_eq!(drops[0].field("status"), Some("0"));
        assert_eq!(drops[0].field("local_handshake"), Some("live"));
        assert_outcome_privacy(&drops[0], &forbidden, WARN_ALLOWED_KEYS);

        // Part C: forwarded 200 and forwarded origin 404 produce zero warns.
        let origin = TcpListener::bind(loopback()).await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let origin_task = tokio::spawn(async move {
            for response in [
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ] {
                let (mut sock, _) = origin.accept().await.unwrap();
                let _ = read_head(&mut sock).await;
                sock.write_all(response.as_bytes()).await.unwrap();
            }
        });
        events.clear();
        let (_, s200) = raw_request_status(
            &proxy,
            &format!("GET http://{origin_addr}/ok HTTP/1.1\r\nHost: {origin_addr}\r\n\r\n"),
        )
        .await;
        assert_eq!(s200, 200);
        let (_, s404) = raw_request_status(
            &proxy,
            &format!("GET http://{origin_addr}/missing HTTP/1.1\r\nHost: {origin_addr}\r\n\r\n"),
        )
        .await;
        assert_eq!(s404, 404);
        origin_task.await.unwrap();
        assert!(
            events.warns_on_proxy().is_empty(),
            "relayed forwarded responses must not warn: {:?}",
            events.snapshot()
        );
        let fwd_ok = events.by_message("proxy open succeeded");
        assert_eq!(fwd_ok.len(), 2, "{:?}", events.snapshot());
        assert_eq!(fwd_ok[0].field("status"), Some("200"));
        assert_eq!(fwd_ok[1].field("status"), Some("404"));
    }

    /// A connection cancelled mid-open or closed with an incomplete request head
    /// logs "proxy request ended before an answer" without leaking any address;
    /// an idle EOF and a local listener probe emit no outcome events.
    #[tokio::test(flavor = "current_thread")]
    async fn outcome_drop_before_answer_logs_on_cancel_and_incomplete_head() {
        let (events, _second, _guard) = capture_outcomes();
        let sentinel = TcpListener::bind(loopback()).await.unwrap();
        let sentinel_port = sentinel.local_addr().unwrap().port();
        let proxy = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        proxy.set_resolution_for_test(
            "cancel-secret.example.test",
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        );
        let proxy_addr = proxy.local_addr().to_string();
        let forbidden = [
            "127.0.0.1",
            "::1",
            proxy_addr.as_str(),
            "cancel-secret.example.test",
            "partial-secret.example.test",
        ];

        // Part A: publication cancels an in-flight direct attempt before an answer.
        events.clear();
        let (entered, release) = proxy.pause_next_connect_before_resolved_for_test();
        let mut client = send_connect(
            &proxy,
            &format!("cancel-secret.example.test:{sentinel_port}"),
        )
        .await;
        timeout(WAIT, entered).await.unwrap().unwrap();
        let retirement = proxy
            .replace_protected_routes(Vec::new(), protection(&["cancel-secret.example.test"], &[]))
            .unwrap();
        let _ = release.send(());
        retirement.wait().await;
        assert!(timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .is_none());
        drop(client);
        wait_active_connections(&proxy, 0).await;

        let drops = events.by_message("proxy request ended before an answer");
        assert_eq!(drops.len(), 1, "{:?}", events.snapshot());
        assert_eq!(drops[0].level, "WARN");
        assert_eq!(drops[0].field("status"), Some("0"));
        assert_eq!(drops[0].field("local_handshake"), Some("not_sampled"));
        assert_outcome_privacy(&drops[0], &forbidden, WARN_ALLOWED_KEYS);

        // Part B: incomplete HTTP head followed by EOF.
        events.clear();
        let finished_before = proxy.connections_finished_for_test();
        let mut partial = TcpStream::connect(proxy.local_addr()).await.unwrap();
        partial
            .write_all(b"CONNECT partial-secret.example.test:443 HTTP/1.1\r\nHost: partial")
            .await
            .unwrap();
        drop(partial);
        wait_connections_finished(&proxy, finished_before + 1).await;

        let drops = events.by_message("proxy request ended before an answer");
        assert_eq!(drops.len(), 1, "{:?}", events.snapshot());
        assert_eq!(drops[0].level, "WARN");
        assert_eq!(drops[0].field("route"), Some("none"));
        assert_eq!(drops[0].field("stage"), Some("head"));
        assert_eq!(drops[0].field("status"), Some("0"));
        assert_outcome_privacy(&drops[0], &forbidden, WARN_ALLOWED_KEYS);

        // Part C: clean idle EOF with zero bytes and local probe emit nothing.
        events.clear();
        let finished_before = proxy.connections_finished_for_test();
        let idle = TcpStream::connect(proxy.local_addr()).await.unwrap();
        drop(idle);
        wait_connections_finished(&proxy, finished_before + 1).await;
        assert!(timeout(WAIT, proxy.probe_listener())
            .await
            .unwrap()
            .unwrap());
        wait_active_connections(&proxy, 0).await;
        assert!(
            events.warns_on_proxy().is_empty(),
            "idle EOF and probe must not warn: {:?}",
            events.snapshot()
        );
        assert!(events.by_message("proxy open succeeded").is_empty());
    }

    /// The per-proxy warn rate limit emits at most 8 warn lines per 10 s window,
    /// counts suppressed events, reports `suppressed = n` on the next allowed
    /// line after the window, and keeps one `seq` per client connection.
    #[tokio::test(flavor = "current_thread")]
    async fn outcome_warn_rate_limit_caps_burst_and_reports_suppressed() {
        let (events, _second, _guard) = capture_outcomes();
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();

        // 12 failing CONNECT requests in one 10 s window -> 8 emitted, 4 suppressed.
        for _ in 0..12 {
            let (_, status) =
                raw_request_status(&proxy, "CONNECT badhost HTTP/1.1\r\nHost: badhost\r\n\r\n")
                    .await;
            assert_eq!(status, 400);
        }
        let burst = events.by_message("proxy open failed");
        assert_eq!(burst.len(), 8, "rate limit must cap burst at 8: {burst:?}");
        assert!(burst.iter().all(|ev| ev.field("suppressed").is_none()));
        let distinct_seqs: std::collections::HashSet<&str> =
            burst.iter().filter_map(|ev| ev.field("seq")).collect();
        assert_eq!(
            distinct_seqs.len(),
            8,
            "separate connections must receive distinct random seq values"
        );

        // Still inside the same 10 s window -> 13th failure is also suppressed (total 5).
        proxy.advance_rate_limit_clock_for_test(Duration::from_millis(8_000));
        let (_, status) =
            raw_request_status(&proxy, "CONNECT badhost HTTP/1.1\r\nHost: badhost\r\n\r\n").await;
        assert_eq!(status, 400);
        assert_eq!(events.by_message("proxy open failed").len(), 8);

        // Cross the 10 s window -> next allowed line carries suppressed = 5.
        proxy.advance_rate_limit_clock_for_test(Duration::from_millis(2_500));
        let (_, status) =
            raw_request_status(&proxy, "CONNECT badhost HTTP/1.1\r\nHost: badhost\r\n\r\n").await;
        assert_eq!(status, 400);
        let after = events.by_message("proxy open failed");
        assert_eq!(after.len(), 9, "{after:?}");
        assert_eq!(after[8].field("suppressed"), Some("5"), "{:?}", after[8]);

        // Following allowed line in the new window omits `suppressed`.
        let (_, status) =
            raw_request_status(&proxy, "CONNECT badhost HTTP/1.1\r\nHost: badhost\r\n\r\n").await;
        assert_eq!(status, 400);
        let after2 = events.by_message("proxy open failed");
        assert_eq!(after2.len(), 10, "{after2:?}");
        assert!(after2[9].field("suppressed").is_none(), "{:?}", after2[9]);

        // Two requests on one keep-alive connection share the same `seq`.
        let origin = TcpListener::bind(loopback()).await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let origin_task = tokio::spawn(async move {
            let (mut sock, _) = origin.accept().await.unwrap();
            let _ = read_head(&mut sock).await;
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        });
        events.clear();
        let mut keepalive = TcpStream::connect(proxy.local_addr()).await.unwrap();
        let ok_req = format!(
            "GET http://{origin_addr}/one HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: keep-alive\r\n\r\n"
        );
        keepalive.write_all(ok_req.as_bytes()).await.unwrap();
        let head1 = timeout(WAIT, read_head(&mut keepalive))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head1), 200);
        let mut body = [0u8; 2];
        timeout(WAIT, keepalive.read_exact(&mut body))
            .await
            .unwrap()
            .unwrap();
        keepalive
            .write_all(b"CONNECT badhost HTTP/1.1\r\nHost: badhost\r\n\r\n")
            .await
            .unwrap();
        let head2 = timeout(WAIT, read_head(&mut keepalive))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head2), 400);
        drop(keepalive);
        origin_task.await.unwrap();
        wait_active_connections(&proxy, 0).await;

        let ok_seq = events.by_message("proxy open succeeded")[0]
            .field("seq")
            .unwrap()
            .to_owned();
        let fail_seq = events.by_message("proxy open failed")[0]
            .field("seq")
            .unwrap()
            .to_owned();
        assert_eq!(
            ok_seq, fail_seq,
            "requests on one client connection must share one seq"
        );
    }

    /// The supervisor's per-minute summary stays silent when idle (including
    /// across local probes), logs exact counts after activity, goes silent again
    /// when idle, survives `restart_listener`, and still runs while the accept
    /// task waits at `MAX_CONNECTIONS`.
    #[tokio::test(flavor = "current_thread")]
    async fn outcome_minute_summary_logs_only_after_activity_and_survives_restart_and_cap() {
        assert_eq!(SUMMARY_INTERVAL, Duration::from_secs(60));
        let (events, _second, _guard) = capture_outcomes();
        let Pair { a, b, .. } = pair().await;
        wait_pair_live(&a, &b).await;
        let mut tunnel_listener = b.listen(0).unwrap();
        let tunnel_port = tunnel_listener.port();

        // 1. Idle proxy (short 40 ms interval) emits zero summaries across
        //    multiple ticks and across local probes.
        let idle_proxy = ConnectProxy::bind_routed_with_summary_interval_for_test(
            Vec::new(),
            loopback(),
            false,
            Duration::from_millis(40),
        )
        .await
        .unwrap();
        assert!(timeout(WAIT, idle_proxy.probe_listener())
            .await
            .unwrap()
            .unwrap());
        wait_summary_ticks(&idle_proxy, 3).await;
        assert!(
            events
                .by_message("proxy opens in the last minute")
                .is_empty(),
            "idle proxy must not emit a summary: {:?}",
            events.snapshot()
        );
        drop(idle_proxy);

        // 2. Activity counts, reset-to-silent, restart survival, and cap behavior.
        events.clear();
        let proxy = ConnectProxy::bind_routed_with_summary_interval_for_test(
            vec![(
                "gw".into(),
                mapped(
                    a.clone(),
                    vec![host("summary-secret.example.test", &[B_ADDR])],
                ),
            )],
            loopback(),
            false,
            Duration::from_millis(400),
        )
        .await
        .unwrap();
        proxy
            .set_resolution_error_for_test("summary-missing.example.test", io::ErrorKind::NotFound);
        let proxy_addr = proxy.local_addr().to_string();
        let forbidden = [
            "127.0.0.1",
            "::1",
            A_ADDR,
            B_ADDR,
            proxy_addr.as_str(),
            "summary-secret.example.test",
            "summary-missing.example.test",
        ];

        // Start cleanly at a fresh tick boundary so the whole burst falls inside
        // one summary window even on a single CPU.
        wait_summary_ticks(&proxy, 1).await;
        assert!(events
            .by_message("proxy opens in the last minute")
            .is_empty());

        // 1x ok (200 CONNECT)
        let mut ok_client = send_connect(
            &proxy,
            &format!("summary-secret.example.test:{tunnel_port}"),
        )
        .await;
        let (head, srv) = timeout(WAIT, async {
            tokio::join!(read_head(&mut ok_client), tunnel_listener.accept())
        })
        .await
        .unwrap();
        assert_eq!(status_of(&head.unwrap()), 200);
        drop(ok_client);
        drop(srv.unwrap());
        wait_active_connections(&proxy, 0).await;

        // 1x head (400), 1x policy (508), 1x resolve (502), 1x syn-reset (502),
        // 1x dropped (partial head), and 6x dial (502) -> 11 total warns:
        // 8 emitted + 3 suppressed!
        assert_eq!(
            raw_request_status(&proxy, "CONNECT badhost HTTP/1.1\r\nHost: badhost\r\n\r\n")
                .await
                .1,
            400
        );
        assert_eq!(
            raw_request_status(
                &proxy,
                &format!("CONNECT {proxy_addr} HTTP/1.1\r\nHost: {proxy_addr}\r\n\r\n")
            )
            .await
            .1,
            508
        );
        assert_eq!(
            raw_request_status(
                &proxy,
                "CONNECT summary-missing.example.test:443 HTTP/1.1\r\nHost: summary-missing.example.test:443\r\n\r\n"
            )
            .await
            .1,
            502
        );
        assert_eq!(
            raw_request_status(
                &proxy,
                "CONNECT summary-secret.example.test:81 HTTP/1.1\r\nHost: summary-secret.example.test:81\r\n\r\n"
            )
            .await
            .1,
            502
        );
        let finished_before = proxy.connections_finished_for_test();
        let mut partial = TcpStream::connect(proxy.local_addr()).await.unwrap();
        partial
            .write_all(b"CONNECT incomplete:443 HTTP/1.1\r\n")
            .await
            .unwrap();
        drop(partial);
        wait_connections_finished(&proxy, finished_before + 1).await;

        let dead_port = unused_loopback_port().await;
        for _ in 0..6 {
            assert_eq!(
                raw_request_status(
                    &proxy,
                    &format!("CONNECT 127.0.0.1:{dead_port} HTTP/1.1\r\nHost: 127.0.0.1:{dead_port}\r\n\r\n")
                )
                .await
                .1,
                502
            );
        }

        let tick_after_burst = proxy.summary_ticks_for_test();
        wait_summary_ticks(&proxy, tick_after_burst + 1).await;

        let summaries = events.by_message("proxy opens in the last minute");
        assert!(
            !summaries.is_empty(),
            "activity must emit at least one summary"
        );
        let sum_field = |name: &str| -> u64 {
            summaries
                .iter()
                .map(|ev| ev.field(name).unwrap().parse::<u64>().unwrap())
                .sum()
        };
        for ev in &summaries {
            assert_eq!(ev.level, "INFO");
            assert_outcome_privacy(ev, &forbidden, SUMMARY_ALLOWED_KEYS);
            assert!(ev
                .field("active_connections")
                .and_then(|s| s.parse::<usize>().ok())
                .is_some());
            assert!(ev
                .field("max_ok_ms")
                .and_then(|s| s.parse::<u64>().ok())
                .is_some());
        }
        assert_eq!(sum_field("ok"), 1, "{summaries:?}");
        assert_eq!(sum_field("head"), 1, "{summaries:?}");
        assert_eq!(sum_field("policy"), 1, "{summaries:?}");
        assert_eq!(sum_field("resolve"), 1, "{summaries:?}");
        assert_eq!(sum_field("syn_reset"), 1, "{summaries:?}");
        assert_eq!(sum_field("dial"), 6, "{summaries:?}");
        assert_eq!(sum_field("dropped"), 1, "{summaries:?}");
        assert_eq!(sum_field("suppressed"), 3, "{summaries:?}");
        assert_eq!(sum_field("session_wait"), 0, "{summaries:?}");
        assert_eq!(sum_field("tunnel_closed"), 0, "{summaries:?}");
        assert_eq!(sum_field("deadline"), 0, "{summaries:?}");
        assert_eq!(sum_field("local"), 0, "{summaries:?}");

        // Quiet again -> next tick emits no summary.
        let count_before_quiet = events.by_message("proxy opens in the last minute").len();
        let ticks_before_quiet = proxy.summary_ticks_for_test();
        wait_summary_ticks(&proxy, ticks_before_quiet + 2).await;
        assert_eq!(
            events.by_message("proxy opens in the last minute").len(),
            count_before_quiet,
            "summary must go silent again when no new activity occurred"
        );

        // 3. Survives `restart_listener`.
        timeout(WAIT, proxy.restart_listener())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            raw_request_status(&proxy, "CONNECT badhost HTTP/1.1\r\nHost: badhost\r\n\r\n")
                .await
                .1,
            400
        );
        let ticks_after_restart = proxy.summary_ticks_for_test();
        wait_summary_ticks(&proxy, ticks_after_restart + 1).await;
        let summaries = events.by_message("proxy opens in the last minute");
        assert_eq!(summaries.len(), count_before_quiet + 1, "{summaries:?}");
        assert_eq!(summaries.last().unwrap().field("head"), Some("1"));

        // 4. Runs while the accept task is genuinely parked at MAX_CONNECTIONS.
        let origin = TcpListener::bind(loopback()).await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let origin_task = tokio::spawn(async move {
            let (mut sock, _) = origin.accept().await.unwrap();
            let _ = read_head(&mut sock).await;
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        });
        let live1 = TcpStream::connect(proxy.local_addr()).await.unwrap();
        wait_active_connections(&proxy, 1).await;
        // `live1` holds 1 permit and `accept_loop` holds 1 permit waiting in
        // `accept()`; acquire the remaining MAX_CONNECTIONS - 2 permits, then
        // connect `live2` so all MAX_CONNECTIONS permits are held and
        // `accept_loop` blocks inside `acquire_owned()`.
        let held = proxy
            .try_acquire_permits_for_test((MAX_CONNECTIONS - 2) as u32)
            .expect("remaining permits available");
        let mut live2 = TcpStream::connect(proxy.local_addr()).await.unwrap();
        wait_active_connections(&proxy, 2).await;
        assert_eq!(proxy.available_permits_for_test(), 0);
        // Overflow connection stays queued in the kernel backlog while capped.
        let overflow = TcpStream::connect(proxy.local_addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(proxy.active_connections_for_test(), 2);

        let before_cap_count = events.by_message("proxy opens in the last minute").len();
        let cap_req = format!(
            "GET http://{origin_addr}/cap HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: keep-alive\r\n\r\n"
        );
        live2.write_all(cap_req.as_bytes()).await.unwrap();
        let head = timeout(WAIT, read_head(&mut live2)).await.unwrap().unwrap();
        assert_eq!(status_of(&head), 200);
        let mut body = [0u8; 2];
        timeout(WAIT, live2.read_exact(&mut body))
            .await
            .unwrap()
            .unwrap();
        origin_task.await.unwrap();

        let ticks_at_cap = proxy.summary_ticks_for_test();
        wait_summary_ticks(&proxy, ticks_at_cap + 1).await;
        let summaries = events.by_message("proxy opens in the last minute");
        assert_eq!(summaries.len(), before_cap_count + 1, "{summaries:?}");
        let cap_summary = summaries.last().unwrap();
        assert_eq!(cap_summary.field("ok"), Some("1"), "{cap_summary:?}");
        assert_eq!(
            cap_summary.field("active_connections"),
            Some("2"),
            "{cap_summary:?}"
        );
        assert_eq!(proxy.available_permits_for_test(), 0);
        drop(overflow);
        drop(live2);
        drop(live1);
        drop(held);
    }

    /// A forwarded response whose client disconnects mid-body has already been
    /// answered and must keep one outcome (`ok=1, dropped=0`), never a second
    /// drop warning from the connection task.
    #[tokio::test(flavor = "current_thread")]
    async fn outcome_forward_client_leaves_mid_body_has_one_outcome() {
        let (events, _second, _guard) = capture_outcomes();
        let origin = TcpListener::bind(loopback()).await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let (close_tx, close_rx) = oneshot::channel::<()>();
        let origin_task = tokio::spawn(async move {
            let (mut sock, _) = origin.accept().await.unwrap();
            let _ = read_head(&mut sock).await;
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n0123456789")
                .await
                .unwrap();
            let _ = close_rx.await;
            drop(sock);
            let (mut sock, _) = origin.accept().await.unwrap();
            let _ = read_head(&mut sock).await;
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        });
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let request =
            format!("GET http://{origin_addr}/stream HTTP/1.1\r\nHost: {origin_addr}\r\n\r\n");

        let finished_before = proxy.connections_finished_for_test();
        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .expect("response head");
        assert_eq!(status_of(&head), 200);
        let mut body = [0u8; 10];
        timeout(WAIT, client.read_exact(&mut body))
            .await
            .unwrap()
            .unwrap();
        drop(client);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = close_tx.send(());
        wait_connections_finished(&proxy, finished_before + 1).await;

        let ok_1 = proxy.metrics.ok.load(Ordering::Acquire);
        let dropped_1 = proxy.metrics.dropped.load(Ordering::Acquire);
        let drops = events.by_message("proxy request ended before an answer");
        let succeeded_1 = events.by_message("proxy open succeeded").len();
        assert_eq!(
            (ok_1, dropped_1, succeeded_1, drops.len()),
            (1, 0, 1, 0),
            "answered forward abandoned mid-body must have one outcome: {:?}",
            events.snapshot()
        );
        assert!(
            events.warns_on_proxy().is_empty(),
            "{:?}",
            events.snapshot()
        );

        // Control: body read to the end, then closed.
        let finished_before = proxy.connections_finished_for_test();
        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .expect("control response head");
        assert_eq!(status_of(&head), 200);
        let mut body = [0u8; 2];
        timeout(WAIT, client.read_exact(&mut body))
            .await
            .unwrap()
            .unwrap();
        drop(client);
        wait_connections_finished(&proxy, finished_before + 1).await;
        origin_task.await.unwrap();
        let ok_2 = proxy.metrics.ok.load(Ordering::Acquire) - ok_1;
        let dropped_2 = proxy.metrics.dropped.load(Ordering::Acquire) - dropped_1;
        assert_eq!((ok_2, dropped_2), (1, 0));
        assert!(
            events.warns_on_proxy().is_empty(),
            "{:?}",
            events.snapshot()
        );
    }

    /// A client leaving while a CONNECT open is waiting for a WireGuard
    /// session logs exactly one drop warning with the `session-wait` stage and
    /// `mapped` route (never a second `head` drop from the connection task).
    #[tokio::test(flavor = "current_thread")]
    async fn outcome_client_drop_during_session_wait_logs_one_drop() {
        let (events, _second, _guard) = capture_outcomes();
        let (silent, _silent_sock) = silent_tunnel().await;
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "silent".into(),
                mapped(
                    silent,
                    vec![host("session-wait-drop.example.test", &[B_ADDR])],
                ),
            )],
            loopback(),
        )
        .await
        .unwrap();
        let proxy_addr = proxy.local_addr().to_string();
        let forbidden = [
            "127.0.0.1",
            "::1",
            B_ADDR,
            proxy_addr.as_str(),
            "session-wait-drop.example.test",
        ];

        let finished_before = proxy.connections_finished_for_test();
        let client = send_connect(&proxy, "session-wait-drop.example.test:80").await;
        wait_active_connections(&proxy, 1).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        drop(client);
        wait_connections_finished(&proxy, finished_before + 1).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let drops = events.by_message("proxy request ended before an answer");
        let fails = events.by_message("proxy open failed");
        let dropped = proxy.metrics.dropped.load(Ordering::Acquire);
        assert_eq!(
            (drops.len(), fails.len(), dropped),
            (1, 0, 1),
            "{:?}",
            events.snapshot()
        );
        assert_eq!(drops[0].level, "WARN");
        assert_eq!(drops[0].field("stage"), Some("session-wait"));
        assert_eq!(drops[0].field("route"), Some("mapped"));
        assert_eq!(drops[0].field("status"), Some("0"));
        assert_eq!(drops[0].field("local_handshake"), Some("never"));
        assert_outcome_privacy(&drops[0], &forbidden, WARN_ALLOWED_KEYS);
    }

    /// A head parse failure for which hyper writes no response (such as an
    /// HTTP/2 connection preface) is logged as a drop (`status=0`), not as a
    /// `400` refusal.
    #[tokio::test(flavor = "current_thread")]
    async fn outcome_h2_preface_without_response_logs_drop_not_400() {
        let (events, _second, _guard) = capture_outcomes();
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let proxy_addr = proxy.local_addr().to_string();
        let forbidden = ["127.0.0.1", "::1", proxy_addr.as_str(), "PRI", "HTTP/2.0"];

        let finished_before = proxy.connections_finished_for_test();
        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        client
            .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
            .await
            .unwrap();
        let mut answer = Vec::new();
        let _ = timeout(WAIT, client.read_to_end(&mut answer)).await;
        wait_connections_finished(&proxy, finished_before + 1).await;

        assert!(
            answer.is_empty(),
            "hyper sends no HTTP/1 response to an HTTP/2 preface: {:?}",
            String::from_utf8_lossy(&answer)
        );
        let fails = events.by_message("proxy open failed");
        let drops = events.by_message("proxy request ended before an answer");
        assert!(
            fails.is_empty(),
            "a no-response head failure must not log proxy open failed: {fails:?}"
        );
        assert_eq!(drops.len(), 1, "{:?}", events.snapshot());
        assert_eq!(drops[0].level, "WARN");
        assert_eq!(drops[0].field("route"), Some("none"));
        assert_eq!(drops[0].field("stage"), Some("head"));
        assert_eq!(drops[0].field("status"), Some("0"));
        assert_eq!(drops[0].field("error"), Some("none"));
        assert_eq!(drops[0].field("local_handshake"), Some("not_sampled"));
        assert_eq!(proxy.metrics.dropped.load(Ordering::Acquire), 1);
        assert_outcome_privacy(&drops[0], &forbidden, WARN_ALLOWED_KEYS);
    }

    /// A mapped host name spelled with a terminal DNS root dot matches the
    /// configured host route with zero host lookups and connects through the
    /// tunnel in both plain routed and protected proxy modes.
    #[tokio::test]
    async fn mapped_name_with_root_dot_routes_through_tunnel_without_dns_in_both_modes() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let request = format!(
            "CONNECT mapped-dot.example.test.:{port} HTTP/1.1\r\nHost: mapped-dot.example.test.:{port}\r\n\r\n"
        );

        let plain = ConnectProxy::bind_routed(
            vec![(
                "gw".into(),
                mapped(a.clone(), vec![host("mapped-dot.example.test", &[B_ADDR])]),
            )],
            loopback(),
        )
        .await
        .unwrap();
        plain.set_resolution_for_test(
            "mapped-dot.example.test.",
            vec!["127.0.0.2".parse().unwrap()],
        );
        let mut client = TcpStream::connect(plain.local_addr()).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .expect("200 head");
        assert_eq!(
            status_of(&head),
            200,
            "plain routed proxy must open root-dot mapped host through tunnel"
        );
        let mut accepted = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        ping(&mut client, &mut accepted).await;
        assert_eq!(
            plain.total_lookups_for_test(),
            0,
            "plain routed proxy must not look up a root-dot mapped host"
        );
        drop(accepted);
        drop(client);
        drop(plain);

        let protected = Arc::new(ConnectProxy::bind(Vec::new(), loopback()).await.unwrap());
        protected
            .replace_protected_routes(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("mapped-dot.example.test", &[B_ADDR])]),
                )],
                ProtectedDestinations::default(),
            )
            .unwrap()
            .wait()
            .await;
        protected.set_resolution_for_test(
            "mapped-dot.example.test.",
            vec!["127.0.0.2".parse().unwrap()],
        );
        let mut client = TcpStream::connect(protected.local_addr()).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .expect("200 head");
        assert_eq!(
            status_of(&head),
            200,
            "protected proxy must open root-dot mapped host through tunnel"
        );
        let mut accepted = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        ping(&mut client, &mut accepted).await;
        assert_eq!(
            protected.total_lookups_for_test(),
            0,
            "protected proxy must not look up a root-dot mapped host"
        );
    }

    /// At the best phase (an outage starting 1 s after the last segment heard),
    /// a 236 s outage ends before the fourth probe at 240 s and survives, while
    /// a 244 s outage misses all four probes and aborts at 300 s.
    #[tokio::test]
    async fn tunnel_outage_at_best_phase_survives_under_four_minutes_and_aborts_past_it() {
        let _stack_clock = crate::stack::frozen_test_clock_guard();
        let phase = 1u64;

        // 236 s outage at phase 1 s (< 240 s best-case tail): probes at 60, 120,
        // 180 s are lost, then the path returns at 237 s before the 240 s probe.
        {
            let (a, b, relay) = UdpRelay::start().await;
            let mut tunnel_listener = b.listen(0).unwrap();
            let proxy = ConnectProxy::bind_routed(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap();
            let (mut client, mut server) =
                open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

            crate::stack::advance_polled_for_test(Duration::from_secs(phase)).await;
            let dropped_before = relay.dropped_from_a();
            relay.set_online(false);
            crate::stack::advance_polled_for_test(Duration::from_secs(236)).await;
            assert!(relay.dropped_from_a() - dropped_before >= 3);

            let status = a.status();
            relay.set_online(true);
            crate::stack::advance_polled_for_test(Duration::from_secs(5)).await;
            wait_keepalive_exchange(&a, status.tx_bytes, status.rx_bytes).await;
            crate::stack::advance_polled_for_test(Duration::from_secs(65)).await;
            ping(&mut client, &mut server).await;
        }

        // 244 s outage at phase 1 s (> 240 s best-case tail): all four probes
        // (60, 120, 180, 240 s) are lost before the path returns at 245 s, so
        // the 300 s timeout aborts the stream.
        {
            let (a, b, relay) = UdpRelay::start().await;
            let mut tunnel_listener = b.listen(0).unwrap();
            let proxy = ConnectProxy::bind_routed(
                vec![(
                    "gw".into(),
                    mapped(a.clone(), vec![host("gw.invalid", &[B_ADDR])]),
                )],
                loopback(),
            )
            .await
            .unwrap();
            let (mut client, _server) =
                open_tunnel_connect_pair(&proxy, &mut tunnel_listener, &b).await;

            crate::stack::advance_polled_for_test(Duration::from_secs(phase)).await;
            let dropped_before = relay.dropped_from_a();
            relay.set_online(false);
            crate::stack::advance_polled_for_test(Duration::from_secs(244)).await;
            assert!(relay.dropped_from_a() - dropped_before >= 4);

            relay.set_online(true);
            crate::stack::advance_polled_for_test(Duration::from_secs(301 - phase - 244)).await;
            ended(&mut client).await;
        }
    }

    /// A bridged HTTP/1.1 WebSocket upgrade logs one `proxy open succeeded`
    /// debug event with `status=101` and zero warn events.
    #[tokio::test(flavor = "current_thread")]
    async fn outcome_bridged_upgrade_logs_101_success_and_no_warn() {
        let (events, _second, _guard) = capture_outcomes();
        let listener = TcpListener::bind(loopback()).await.unwrap();
        let server_at = listener.local_addr().unwrap();
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        let proxy_addr = proxy.local_addr().to_string();
        let server_str = server_at.to_string();
        let forbidden = [
            "127.0.0.1",
            "::1",
            proxy_addr.as_str(),
            server_str.as_str(),
            "/ws",
        ];

        let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
        let request = format!(
            "GET http://{server_at}/ws HTTP/1.1\r\nHost: {server_at}\r\nConnection: Upgrade\r\n\
             Upgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        client.write_all(request.as_bytes()).await.unwrap();
        let (mut server, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        let _ = timeout(WAIT, read_head(&mut server))
            .await
            .unwrap()
            .unwrap();
        server
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                  Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n",
            )
            .await
            .unwrap();
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head), 101);
        exchange(client, server).await;
        wait_active_connections(&proxy, 0).await;

        let ok = events.by_message("proxy open succeeded");
        let warns = events.warns_on_proxy();
        assert_eq!(ok.len(), 1, "{:?}", events.snapshot());
        assert_eq!(ok[0].level, "DEBUG");
        assert_eq!(ok[0].field("status"), Some("101"));
        assert_eq!(ok[0].field("route"), Some("direct"));
        assert_eq!(ok[0].field("local_handshake"), Some("not_sampled"));
        assert_outcome_privacy(&ok[0], &forbidden, SUCCEEDED_ALLOWED_KEYS);
        assert!(warns.is_empty(), "{warns:?}");
    }

    /// `max_ok_ms` in the per-minute summary tracks the slowest 2xx open.
    #[tokio::test(flavor = "current_thread")]
    async fn outcome_summary_max_ok_ms_tracks_slow_200() {
        let (events, _second, _guard) = capture_outcomes();
        let target = TcpListener::bind(loopback()).await.unwrap();
        let authority = target.local_addr().unwrap().to_string();
        let proxy = ConnectProxy::bind_routed_with_summary_interval_for_test(
            Vec::new(),
            loopback(),
            false,
            Duration::from_millis(300),
        )
        .await
        .unwrap();
        wait_summary_ticks(&proxy, 1).await;

        let (write_entered, write_release) = proxy.pause_next_client_write_for_test();
        let mut client = send_connect(&proxy, &authority).await;
        let (upstream, _) = timeout(WAIT, target.accept()).await.unwrap().unwrap();
        timeout(WAIT, write_entered).await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = write_release.send(());
        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_of(&head), 200);

        let ticks = proxy.summary_ticks_for_test();
        wait_summary_ticks(&proxy, ticks + 2).await;
        let summaries = events.by_message("proxy opens in the last minute");
        let ok: u64 = summaries
            .iter()
            .map(|ev| ev.field("ok").unwrap().parse::<u64>().unwrap())
            .sum();
        let max_ok_ms: u64 = summaries
            .iter()
            .map(|ev| ev.field("max_ok_ms").unwrap().parse::<u64>().unwrap())
            .max()
            .unwrap_or(0);
        assert_eq!(ok, 1, "{summaries:?}");
        assert!(max_ok_ms >= 60, "expected max_ok_ms >= 60, got {max_ok_ms}");
        drop(client);
        drop(upstream);
    }

    /// Drop warnings suppressed by the warn rate limit still increment the
    /// summary's `dropped` and `suppressed` counters.
    #[tokio::test(flavor = "current_thread")]
    async fn outcome_suppressed_drop_lines_count_for_summary() {
        let (events, _second, _guard) = capture_outcomes();
        let proxy = ConnectProxy::bind(Vec::new(), loopback()).await.unwrap();
        for _ in 0..8 {
            let (_, status) =
                raw_request_status(&proxy, "CONNECT badhost HTTP/1.1\r\nHost: badhost\r\n\r\n")
                    .await;
            assert_eq!(status, 400);
        }
        for _ in 0..2 {
            let finished_before = proxy.connections_finished_for_test();
            let mut partial = TcpStream::connect(proxy.local_addr()).await.unwrap();
            partial
                .write_all(b"CONNECT incomplete:443 HTTP/1.1\r\n")
                .await
                .unwrap();
            drop(partial);
            wait_connections_finished(&proxy, finished_before + 1).await;
        }
        assert_eq!(events.warns_on_proxy().len(), 8);
        assert_eq!(
            (
                proxy.metrics.dropped.load(Ordering::Acquire),
                proxy.metrics.summary_suppressed.load(Ordering::Acquire),
            ),
            (2, 2)
        );
    }

    /// A policy refusal (`403` loopback disabled or `508` self-target) on a
    /// mapped host name reports `route="mapped"` and the route's tunnel
    /// handshake state rather than `route="none"`.
    #[tokio::test(flavor = "current_thread")]
    async fn outcome_mapped_policy_refusals_report_mapped_route_and_handshake() {
        let (events, _second, _guard) = capture_outcomes();
        let (tunnel, _peer) = full_route_tunnel().await;
        let proxy = ConnectProxy::bind_routed(
            vec![(
                "all".into(),
                mapped(
                    tunnel,
                    vec![host("mapped-loopback.example.test", &["127.0.0.1"])],
                ),
            )],
            loopback(),
        )
        .await
        .unwrap();
        let proxy_port = proxy.local_addr().port();
        let proxy_addr = proxy.local_addr().to_string();
        let forbidden = [
            "127.0.0.1",
            "::1",
            proxy_addr.as_str(),
            "mapped-loopback.example.test",
        ];

        proxy.set_loopback_allowed(false);
        events.clear();
        let (_, status) = raw_request_status(
            &proxy,
            "CONNECT mapped-loopback.example.test:80 HTTP/1.1\r\nHost: mapped-loopback.example.test:80\r\n\r\n",
        )
        .await;
        assert_eq!(status, 403);
        let fails = events.by_message("proxy open failed");
        assert_eq!(fails.len(), 1, "{:?}", events.snapshot());
        assert_eq!(fails[0].field("route"), Some("mapped"));
        assert_eq!(fails[0].field("stage"), Some("policy"));
        assert_eq!(fails[0].field("status"), Some("403"));
        assert_eq!(fails[0].field("error"), Some("none"));
        assert_eq!(fails[0].field("local_handshake"), Some("never"));
        assert_outcome_privacy(&fails[0], &forbidden, WARN_ALLOWED_KEYS);

        proxy.set_loopback_allowed(true);
        events.clear();
        let (_, status) = raw_request_status(
            &proxy,
            &format!(
                "CONNECT mapped-loopback.example.test:{proxy_port} HTTP/1.1\r\nHost: mapped-loopback.example.test:{proxy_port}\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 508);
        let fails = events.by_message("proxy open failed");
        assert_eq!(fails.len(), 1, "{:?}", events.snapshot());
        assert_eq!(fails[0].field("route"), Some("mapped"));
        assert_eq!(fails[0].field("stage"), Some("policy"));
        assert_eq!(fails[0].field("status"), Some("508"));
        assert_eq!(fails[0].field("error"), Some("none"));
        assert_eq!(fails[0].field("local_handshake"), Some("never"));
        assert_outcome_privacy(&fails[0], &forbidden, WARN_ALLOWED_KEYS);
    }

    /// A name that passes pre-selection policy as a mapped route, is unmapped
    /// before selection, and then resolves to loopback against a broad tunnel
    /// address route is still refused with `403` rather than opened into the
    /// tunnel.
    #[tokio::test]
    async fn unmapped_name_resolving_to_loopback_with_address_route_is_refused() {
        let Pair { a, .. } = pair().await;
        let (full_tunnel, _peer) = full_route_tunnel().await;
        let proxy = ConnectProxy::bind_routed(
            vec![
                (
                    "mapped".into(),
                    mapped(a, vec![host("flip-addr.example.test", &[B_ADDR])]),
                ),
                ("all".into(), route(full_tunnel)),
            ],
            loopback(),
        )
        .await
        .unwrap();
        proxy.set_loopback_allowed(false);
        proxy.set_session_timeout_for_test(Duration::from_millis(50));
        proxy.set_resolution_for_test(
            "flip-addr.example.test",
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        );

        let (entered, release) = proxy.pause_next_connect_after_policy_for_test();
        let mut client = send_connect(&proxy, "flip-addr.example.test:9").await;
        timeout(WAIT, entered).await.unwrap().unwrap();
        assert!(proxy.remove_route("mapped"));
        let _ = release.send(());

        let head = timeout(WAIT, read_head(&mut client))
            .await
            .unwrap()
            .expect("refusal head");
        assert_eq!(
            status_of(&head),
            403,
            "unmapped name resolving to loopback into an address route must return 403"
        );
    }
}
