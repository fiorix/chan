//! The tunnel: UDP sockets, one protocol peer and one TCP/IP stack,
//! driven by one task.
//!
//! The driver owns the sockets and the network side of the loop: it polls
//! the stack, seals every packet the stack emitted and sends it to the
//! endpoint, and opens every datagram that arrives into the stack. The
//! streams never see a packet; they share the stack under its lock and
//! kick the driver when they queue bytes. The protocol core and the
//! current endpoint sit under a second lock, held for one call at a time,
//! so the status read never waits on a poll.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rand_core::{OsRng, RngCore};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};

use crate::clock::Instant;
use crate::config::{Cidr, Config, Endpoint};
use crate::noise::errors::WireGuardError;
use crate::noise::REKEY_TIMEOUT;
use crate::noise::{Tunn, TunnResult};
use crate::resolver::{self, Resolver};
use crate::stack::{Shared, Stack};
use crate::stream::{Connecting, Listener, Stream, BACKLOG};

/// The MTU when the configuration names none: 1500 less the IPv4, UDP
/// and WireGuard headers, the value wg-quick picks.
const DEFAULT_MTU: u16 = 1420;

/// The timer tick of the protocol core; it expects about this rate.
pub(crate) const TICK: Duration = Duration::from_millis(250);

/// The largest UDP payload; a datagram is never longer.
const MAX_DATAGRAM: usize = 65535;

/// The sealing overhead of a transport message, which the work buffer
/// must hold beyond the packet.
const SEAL_OVERHEAD: usize = 32;

/// Datagrams read in one go after the socket signalled readiness, so a
/// burst is opened before the stack polls once rather than once each.
const RECEIVE_BURST: usize = 32;

/// Asked of the kernel for the tunnel socket's buffers: a window of
/// sealed packets arriving while the driver is busy must fit, and the
/// OS defaults (64 KiB on Windows, about 200 KiB on Linux) do not hold
/// one. The kernel may grant less; the request is best effort.
const SOCKET_BUFFER_HINT: usize = 4 * 1024 * 1024;

/// Whether the tunnel has a usable session, retaining the last handshake's
/// age after the protocol core discards that session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeState {
    /// No handshake has completed.
    Never,
    /// A session is usable; the duration is the age of its handshake.
    Live(Duration),
    /// No session is usable; the duration is the age of the last handshake.
    Lost(Duration),
}

/// A point in time report on the tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The session's state and the age of its last completed handshake.
    pub handshake: HandshakeState,
    /// Payload bytes sealed for the peer.
    pub tx_bytes: u64,
    /// Payload bytes opened from the peer.
    pub rx_bytes: u64,
    /// Where datagrams go: the resolved configuration endpoint, or the
    /// source of the peer's latest authenticated datagram.
    /// `None` until an address is resolved or an authenticated peer arrives.
    pub endpoint: Option<SocketAddr>,
    /// Why the latest lookup of the endpoint name, or the socket bind for
    /// its answer, failed; cleared by the next usable answer. While it is
    /// set, initiations still go to `endpoint` when there is one.
    pub resolution_error: Option<String>,
    /// The latest lookup timed out and still holds the OS call, so no
    /// other lookup can start until it returns; `resolution_error` names
    /// the timeout meanwhile.
    pub resolution_stalled: bool,
}

/// A live session keeps its authenticated endpoint; a differing DNS answer
/// gets only a probe. Past 120 s plus three rekey retries, the path is
/// presumed dead and each retry may move to an untried answered address.
/// This matches wireguard-tools' `reresolve-dns.sh` threshold and precedes
/// session rejection at 180 s.
const STALE_HANDSHAKE: Duration = Duration::from_secs(135);

struct Wire {
    tunn: Tunn,
    endpoint: Option<SocketAddr>,
    /// The driver retains the observation instant and age together because
    /// the core drops its handshake stamp when it discards a session.
    last_handshake: Option<(Instant, Duration)>,
}

/// What the driver publishes after each lookup outcome, for `connect` and
/// `status`.
#[derive(Clone, Default)]
struct Resolution {
    error: Option<Arc<io::Error>>,
    /// A timed-out lookup still holds the OS call, so no other outcome
    /// can come until it returns.
    stalled: bool,
}

/// Observable driver progress published for tests, so waits can bound on
/// driver ticks, completed handshakes and stack idleness rather than wall time.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
struct DriverProgress {
    ticks: u64,
    initiator_handshakes: u64,
    initiations_sent: u64,
    refreshes_started: u64,
    refresh_entered_at_tick: Option<u64>,
    syn_packets: u64,
    stack_idle: bool,
}

#[cfg(test)]
impl DriverProgress {
    fn new() -> Self {
        Self {
            ticks: 0,
            initiator_handshakes: 0,
            initiations_sent: 0,
            refreshes_started: 0,
            refresh_entered_at_tick: None,
            syn_packets: 0,
            stack_idle: true,
        }
    }
}

struct Inner {
    shared: Arc<Shared>,
    wire: Arc<Mutex<Wire>>,
    addresses: Vec<IpAddr>,
    allowed_ips: Vec<Cidr>,
    driver: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    abort: AbortHandle,
    resolution: watch::Receiver<Resolution>,
    refresh_tx: mpsc::UnboundedSender<RefreshRequest>,
    #[cfg(test)]
    progress: watch::Receiver<DriverProgress>,
    #[cfg(test)]
    defer_test_tx: mpsc::UnboundedSender<DeferredInitiation>,
    #[cfg(test)]
    floor_test_tx: mpsc::UnboundedSender<()>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.abort.abort();
        self.shared.stack.lock().shut_down();
    }
}

/// A WireGuard tunnel to one peer, with TCP connections through it.
///
/// Handles are cheap to clone; the driver runs until the last one is
/// dropped, and every stream then fails instead of hanging.
#[derive(Clone)]
pub struct Tunnel {
    inner: Arc<Inner>,
}

impl Tunnel {
    /// Start the driver without resolving the endpoint or waiting for a
    /// handshake. Must run within the tokio runtime that owns the tunnel.
    /// Resolution and UDP binding run in the background; failures are
    /// reported by [`Self::status`] and retried on handshake attempts.
    pub fn start(config: Config) -> io::Result<Tunnel> {
        let resolver = Resolver::new(config.peer.endpoint.clone());
        Self::build(config, Sockets::default(), None, resolver)
    }

    /// Start the driver over a socket the caller bound, towards an
    /// endpoint the caller resolved. The driver still looks the configured
    /// name up on initiations: the caller's endpoint stands as the previous
    /// answer, so it is used while lookups fail and a lookup answering it
    /// is no change. Must be called within a tokio runtime, which the
    /// driver task runs on.
    pub fn start_on(config: Config, socket: UdpSocket, endpoint: SocketAddr) -> io::Result<Tunnel> {
        if socket.local_addr()?.is_ipv4() != endpoint.is_ipv4() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the socket and the endpoint are of different address families",
            ));
        }
        let resolver = Resolver::new(config.peer.endpoint.clone());
        let mut sockets = Sockets::default();
        sockets.insert(socket)?;
        Self::build(config, sockets, Some(endpoint), resolver)
    }

    fn build(
        config: Config,
        sockets: Sockets,
        endpoint: Option<SocketAddr>,
        resolver: Resolver,
    ) -> io::Result<Tunnel> {
        let mtu = usize::from(config.mtu.unwrap_or(DEFAULT_MTU));
        let stack = Stack::new(&config.addresses, mtu)?;
        let shared = Arc::new(Shared::new(stack));
        let index = OsRng.next_u32() & 0x00ff_ffff;
        #[cfg(test)]
        let (progress_tx, progress) = watch::channel(DriverProgress::new());
        #[cfg(test)]
        let (defer_test_tx, defer_test_rx) = mpsc::unbounded_channel();
        let tunn = Tunn::new(
            config.private_key,
            config.peer.public_key,
            config.peer.preshared_key,
            config.peer.persistent_keepalive,
            index,
            None,
        );
        let wire = Arc::new(Mutex::new(Wire {
            tunn,
            endpoint,
            last_handshake: None,
        }));
        let (resolution_tx, resolution) = watch::channel(Resolution::default());
        let (refresh_tx, refresh_rx) = mpsc::unbounded_channel();
        #[cfg(test)]
        let (floor_test_tx, floor_test_rx) = mpsc::unbounded_channel();
        let driver = Driver {
            shared: shared.clone(),
            wire: wire.clone(),
            sockets,
            endpoint_name: config.peer.endpoint,
            allowed_ips: config.peer.allowed_ips.clone(),
            resolver,
            resolution_tx,
            refresh_rx,
            active_refresh: None,
            last_initiation_sent: None,
            sent_initiation_indexes: VecDeque::new(),
            deferred_initiation: None,
            last_tick_clock: Instant::now(),
            last_tick_interval: std::time::Instant::now(),
            wake_gap: None,
            last_gap_clock: None,
            #[cfg(test)]
            progress_tx,
            #[cfg(test)]
            defer_test_rx,
            #[cfg(test)]
            floor_test_rx,
            looked_up_at: None,
            last_adopted: endpoint,
            answers: Vec::new(),
            tried: HashSet::new(),
            initiation: None,
            logged_failure: None,
            logged_session_loss: false,
            transmitted_initiation: false,
            pending_initiation: false,
            #[cfg(test)]
            socket_generation: 0,
        };
        let driver = tokio::spawn(driver.run());
        let abort = driver.abort_handle();
        Ok(Tunnel {
            inner: Arc::new(Inner {
                shared,
                wire,
                addresses: config.addresses.iter().map(|c| c.addr).collect(),
                allowed_ips: config.peer.allowed_ips,
                driver: tokio::sync::Mutex::new(Some(driver)),
                abort,
                resolution,
                refresh_tx,
                #[cfg(test)]
                progress,
                #[cfg(test)]
                defer_test_tx,
                #[cfg(test)]
                floor_test_tx,
            }),
        })
    }

    /// Open a TCP connection to `remote` through the tunnel. A destination
    /// outside the peer's allowed IPs is refused as `NetworkUnreachable`
    /// before anything is sent; a reset answers `ConnectionRefused`.
    /// Before any endpoint is known, it waits for a lookup that ends after
    /// it started and fails with that lookup's reason; when a timed-out
    /// lookup still holds the OS call, no such outcome can come, and it
    /// fails at once with the timeout. Other waits are bounded by the
    /// caller. Dropping the future closes the half-open connection.
    pub async fn connect(&self, remote: SocketAddr) -> io::Result<Stream> {
        let inner = &self.inner;
        if !inner.allowed_ips.iter().any(|c| c.contains(remote.ip())) {
            return Err(io::Error::new(
                io::ErrorKind::NetworkUnreachable,
                format!("{} is outside the peer's allowed IPs", remote.ip()),
            ));
        }
        let local = inner
            .addresses
            .iter()
            .copied()
            .find(|a| a.is_ipv4() == remote.is_ipv4())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "the tunnel has no address of the destination's family",
                )
            })?;
        let (handle, local) = {
            let mut stack = inner.shared.stack.lock();
            if stack.closed {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the tunnel is closed",
                ));
            }
            stack.connect(remote, local)?
        };
        inner.shared.kick();
        let connecting = Connecting::new(Stream::new(inner.shared.clone(), handle, local, remote));
        tokio::pin!(connecting);
        // An outcome published before this connect answers an earlier
        // attempt; only a later one, or a stall nothing can end, is ours.
        let mut resolution = inner.resolution.clone();
        let mut current = resolution.borrow_and_update().clone();
        let mut ours = current.stalled;
        loop {
            if ours && inner.wire.lock().endpoint.is_none() {
                if let Some(error) = current.error {
                    return Err(io::Error::new(error.kind(), error.to_string()));
                }
            }
            tokio::select! {
                result = &mut connecting => return result,
                changed = resolution.changed() => {
                    if changed.is_err() {
                        return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "the tunnel is closed"));
                    }
                    current = resolution.borrow_and_update().clone();
                    ours = true;
                }
            }
        }
    }

    /// Listen for connections the peer opens to `port` at any tunnel
    /// address; 0 picks a free port.
    pub fn listen(&self, port: u16) -> io::Result<Listener> {
        self.listen_with_backlog(port, BACKLOG)
    }

    /// Listen with `backlog` pending connection slots; 0 picks a free port. The default [`Self::listen`] keeps four slots.
    pub fn listen_with_backlog(&self, port: u16, backlog: usize) -> io::Result<Listener> {
        if backlog == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "listener backlog must be positive",
            ));
        }
        let shared = &self.inner.shared;
        let (port, handles) = {
            let mut stack = shared.stack.lock();
            if stack.closed {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the tunnel is closed",
                ));
            }
            stack.listen(port, backlog)?
        };
        Ok(Listener::new(shared.clone(), port, handles))
    }

    /// The tunnel's counters and current endpoint. A prior session can remain `Live` while a refresh is pending; this report does not prove that the replacement path works.
    pub fn status(&self) -> Status {
        let wire = self.inner.wire.lock();
        let (last_handshake, tx_bytes, rx_bytes, _, _) = wire.tunn.stats();
        let resolution = self.inner.resolution.borrow();
        let handshake = match wire.last_handshake {
            None => HandshakeState::Never,
            Some((at, age)) => {
                let age = age + at.elapsed();
                if last_handshake.is_some() {
                    HandshakeState::Live(age)
                } else {
                    HandshakeState::Lost(age)
                }
            }
        };
        Status {
            handshake,
            tx_bytes: tx_bytes as u64,
            rx_bytes: rx_bytes as u64,
            endpoint: wire.endpoint,
            resolution_error: resolution.error.as_ref().map(ToString::to_string),
            resolution_stalled: resolution.stalled,
        }
    }

    /// Rebind the UDP sockets and wait for an authenticated response to this call's initiation. Existing streams and sessions remain in place.
    ///
    /// A prior session can still appear `Live` in [`Self::status`] while this call waits; only `Ok` proves the replacement path. A bind error leaves the old sockets in use. Peer silence, DNS and send failures keep the call pending until its caller cancels it. A stopped driver returns `ConnectionAborted`.
    pub async fn refresh(&self) -> io::Result<()> {
        if self.is_closed() {
            return Err(closed_error());
        }
        let (reply, wait) = oneshot::channel();
        self.inner
            .refresh_tx
            .send(RefreshRequest { reply })
            .map_err(|_| closed_error())?;
        wait.await.map_err(|_| closed_error())?
    }

    /// Whether the driver has stopped. A closed tunnel never carries
    /// traffic again; only a new tunnel does. Reads no lock, so like
    /// [`Self::status`] it never waits on a poll.
    pub fn is_closed(&self) -> bool {
        self.inner.abort.is_finished()
    }

    /// The peer's AllowedIPs: the destinations `connect` carries. A
    /// caller holding several tunnels routes by them.
    pub fn allowed_ips(&self) -> &[Cidr] {
        &self.inner.allowed_ips
    }

    pub(crate) fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Close the shared stack even when an outstanding dial holds a clone.
    pub(crate) fn shut_down(&self) {
        self.inner.abort.abort();
        self.inner.shared.stack.lock().shut_down();
    }

    pub(crate) async fn stopped(&self) {
        // Serializing the join lets concurrent retirement waits observe the
        // same completion; cancelling a wait leaves the handle available.
        let mut driver = self.inner.driver.lock().await;
        if let Some(task) = driver.as_mut() {
            let _ = task.await;
            *driver = None;
        }
    }

    #[cfg(test)]
    fn progress_rx(&self) -> watch::Receiver<DriverProgress> {
        self.inner.progress.clone()
    }

    #[cfg(test)]
    fn timer_state(&self) -> crate::noise::TimerState {
        self.inner.wire.lock().tunn.timer_state()
    }
}

impl std::fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tunnel")
            .field("addresses", &self.inner.addresses)
            .field("allowed_ips", &self.inner.allowed_ips)
            .finish()
    }
}

/// A cookie reply authenticates nobody in either direction. The one the
/// core emits answers a handshake message it has not verified yet, and the
/// one it receives is sealed under a key derived from the peer's public key
/// with the on-wire mac1 as associated data, which anyone who saw the
/// initiation can reproduce. Neither moves the endpoint, as in the kernel.
fn is_cookie_reply(datagram: &[u8]) -> bool {
    datagram.len() == 64 && datagram[..4] == [3, 0, 0, 0]
}

fn is_handshake_initiation(datagram: &[u8]) -> bool {
    datagram.len() == 148 && datagram[..4] == [1, 0, 0, 0]
}

fn is_tcp_syn(packet: &[u8]) -> bool {
    let Some(version) = packet.first().map(|byte| byte >> 4) else {
        return false;
    };
    let tcp = match version {
        4 if packet.len() >= 20 && packet[9] == 6 => usize::from(packet[0] & 0x0f) * 4,
        6 if packet.len() >= 40 && packet[6] == 6 => 40,
        _ => return false,
    };
    packet
        .get(tcp + 13)
        .is_some_and(|flags| flags & 0x12 == 0x02)
}

/// What a lookup answer did to the endpoint.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Adoption {
    /// The endpoint moved to the answer.
    Moved,
    /// A live session stays where it is; the answer gets an initiation,
    /// and roaming moves the endpoint if the peer answers from there.
    Probe,
}

/// Marks the stack closed when the driver ends for any reason, the
/// handle's abort included, so no stream waits on a poll that never comes.
struct ShutDown(Arc<Shared>);

impl Drop for ShutDown {
    fn drop(&mut self) {
        self.0.stack.lock().shut_down();
    }
}

enum Event {
    Datagram(usize, SocketAddr),
    ReceiveFailed { error: io::Error, v4: bool },
    Kick,
    Tick,
    StackTimer,
    Resolved(io::Result<Vec<SocketAddr>>),
    ResolveTimeout,
    Refresh(Option<RefreshRequest>),
}

fn closed_error() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "the tunnel is closed")
}

struct RefreshRequest {
    reply: oneshot::Sender<io::Result<()>>,
}

struct ActiveRefresh {
    reply: oneshot::Sender<io::Result<()>>,
    initiation_indexes: VecDeque<(u32, Instant)>,
    needs_initiation: bool,
}

impl ActiveRefresh {
    fn sent(&mut self, datagram: &[u8], at: Instant) {
        let index = u32::from_le_bytes(datagram[4..8].try_into().expect("initiation index"));
        if self
            .initiation_indexes
            .iter()
            .any(|(recorded, _)| *recorded == index)
        {
            return;
        }
        self.initiation_indexes.push_back((index, at));
        while self.initiation_indexes.len() > 2 {
            self.initiation_indexes.pop_front();
        }
    }

    fn answered(&self, index: u32, after_gap: Option<Instant>) -> bool {
        self.initiation_indexes.iter().any(|(sent_index, sent_at)| {
            *sent_index == index && after_gap.is_none_or(|gap| *sent_at >= gap)
        })
    }
}

struct DeferredInitiation {
    bytes: Vec<u8>,
    gap: Duration,
    target: Option<SocketAddr>,
}

impl DeferredInitiation {
    fn retire_on_matching_send(slot: &mut Option<Self>, datagram: &[u8]) {
        // A cookie reply can change an initiation's MAC. Its sender index
        // identifies the attempt even when the full datagrams differ.
        if slot.as_ref().is_some_and(|held| {
            held.bytes
                .get(4..8)
                .zip(datagram.get(4..8))
                .is_some_and(|(deferred, sent)| deferred == sent)
        }) {
            *slot = None;
        }
    }
}

#[cfg(test)]
type RefreshDrainHook = (usize, Box<dyn FnOnce(&Driver)>);

#[cfg(test)]
thread_local! {
    /// Makes `Sockets::ensure` fail on this thread, since no real bind of
    /// an ephemeral wildcard port fails on demand.
    static REFUSE_BIND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static REFUSE_BIND_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };

    /// Turns the next kick of the tunnel with this stack into a receive
    /// error. Keyed by stack because both tunnels of a test pair share the
    /// thread, and a kick is the one event whose loss changes nothing.
    static RECEIVE_ERROR: std::cell::Cell<Option<(usize, io::ErrorKind)>> =
        const { std::cell::Cell::new(None) };

    /// A successful send from the old generation that silently loses traffic.
    static SILENT_SOCKET: std::cell::Cell<Option<(usize, u64)>> =
        const { std::cell::Cell::new(None) };

    static SEND_ERROR: std::cell::Cell<Option<(usize, u64)>> =
        const { std::cell::Cell::new(None) };
    static DRAIN_ERROR_ONCE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    static FORCE_TICK_ONCE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    static DRAIN_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Runs one owned test action after the refresh yield and before its old-socket drain.
    static BEFORE_REFRESH_DRAIN: std::cell::RefCell<Option<RefreshDrainHook>> =
        const { std::cell::RefCell::new(None) };
}

struct BoundSocket {
    io: UdpSocket,
    /// Shares the nonblocking socket without relying on the reactor's cached readiness.
    kernel: std::net::UdpSocket,
}

#[derive(Default)]
struct Sockets {
    v4: Option<BoundSocket>,
    v6: Option<BoundSocket>,
}

impl Sockets {
    fn get(&self, v4: bool) -> Option<&UdpSocket> {
        self.bound(v4).map(|socket| &socket.io)
    }

    fn bound(&self, v4: bool) -> Option<&BoundSocket> {
        if v4 {
            self.v4.as_ref()
        } else {
            self.v6.as_ref()
        }
    }

    fn insert(&mut self, socket: UdpSocket) -> io::Result<()> {
        let kernel_socket = socket2::SockRef::from(&socket);
        if let Err(e) = kernel_socket.set_recv_buffer_size(SOCKET_BUFFER_HINT) {
            tracing::debug!(error = %e, "tunnel socket receive buffer left at the default");
        }
        if let Err(e) = kernel_socket.set_send_buffer_size(SOCKET_BUFFER_HINT) {
            tracing::debug!(error = %e, "tunnel socket send buffer left at the default");
        }
        let v4 = socket.local_addr()?.is_ipv4();
        let kernel = kernel_socket.try_clone()?;
        kernel.set_nonblocking(true)?;
        let socket = BoundSocket {
            io: socket,
            kernel: kernel.into(),
        };
        if v4 {
            self.v4 = Some(socket)
        } else {
            self.v6 = Some(socket)
        }
        Ok(())
    }

    fn remove(&mut self, v4: bool) {
        if v4 {
            self.v4 = None
        } else {
            self.v6 = None
        }
    }

    fn ensure(&mut self, endpoint: SocketAddr) -> io::Result<()> {
        if self.get(endpoint.is_ipv4()).is_some() {
            return Ok(());
        }
        #[cfg(test)]
        if REFUSE_BIND.get() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refused by the test",
            ));
        }
        #[cfg(test)]
        if let Some(remaining) = REFUSE_BIND_AFTER.get() {
            if remaining == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "second bind refused by the test",
                ));
            }
            REFUSE_BIND_AFTER.set(Some(remaining - 1));
        }
        let bind: SocketAddr = if endpoint.is_ipv4() {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        };
        let socket = socket2::Socket::new(
            socket2::Domain::for_address(bind),
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        if bind.is_ipv6() {
            socket.set_only_v6(true)?;
        }
        socket.set_nonblocking(true)?;
        socket.bind(&bind.into())?;
        self.insert(UdpSocket::from_std(socket.into())?)
    }

    async fn receive(
        socket: &Option<BoundSocket>,
        buf: &mut [u8],
    ) -> io::Result<(usize, SocketAddr)> {
        match socket {
            Some(socket) => socket.io.recv_from(buf).await,
            None => std::future::pending().await,
        }
    }
}

struct Driver {
    shared: Arc<Shared>,
    wire: Arc<Mutex<Wire>>,
    sockets: Sockets,
    endpoint_name: Endpoint,
    allowed_ips: Vec<Cidr>,
    resolver: Resolver,
    resolution_tx: watch::Sender<Resolution>,
    refresh_rx: mpsc::UnboundedReceiver<RefreshRequest>,
    active_refresh: Option<ActiveRefresh>,
    last_initiation_sent: Option<Instant>,
    sent_initiation_indexes: VecDeque<u32>,
    deferred_initiation: Option<DeferredInitiation>,
    last_tick_clock: Instant,
    last_tick_interval: std::time::Instant,
    wake_gap: Option<WakeGap>,
    last_gap_clock: Option<Instant>,
    #[cfg(test)]
    progress_tx: watch::Sender<DriverProgress>,
    #[cfg(test)]
    defer_test_rx: mpsc::UnboundedReceiver<DeferredInitiation>,
    #[cfg(test)]
    floor_test_rx: mpsc::UnboundedReceiver<()>,
    /// When the latest lookup ended: an answer, a failure or its deadline.
    looked_up_at: Option<Instant>,
    /// An adopted answer, never a probe: an unchanged record must not
    /// pull a live session back from its authenticated roaming address.
    last_adopted: Option<SocketAddr>,
    answers: Vec<SocketAddr>,
    /// Retained across retries, cleared by a handshake or an expiry.
    tried: HashSet<SocketAddr>,
    initiation: Option<Initiation>,
    /// The failure last logged at warn; a repeat of it logs at debug.
    logged_failure: Option<String>,
    /// A loss logged at warn, cleared only by a completed handshake.
    logged_session_loss: bool,
    /// A held initiation is not evidence that the peer failed to answer.
    transmitted_initiation: bool,
    /// An initiation held for want of an endpoint, generated afresh when
    /// a lookup gives one, so its retry clock starts at transmission.
    pending_initiation: bool,
    #[cfg(test)]
    socket_generation: u64,
}

struct WakeGap {
    operation: &'static str,
    clock: Instant,
    interval: std::time::Instant,
}

/// The latest core-produced initiation. A retry replaces its bytes, but
/// does not permit another probe while the same handshake is in progress.
struct Initiation {
    bytes: Vec<u8>,
    probed: bool,
    retargeted: bool,
}

fn gap_date_due(last_gap: Option<Instant>, last_tick: Instant, now: Instant) -> bool {
    last_gap.is_none_or(|gap| gap <= last_tick || now.duration_since(gap) > REKEY_TIMEOUT)
}

impl Driver {
    fn tick_gap(&self, clock: Instant, interval: std::time::Instant) -> bool {
        clock.duration_since(self.last_tick_clock) > Duration::from_secs(1)
            || interval.duration_since(self.last_tick_interval) > Duration::from_secs(1)
    }

    fn freshness_gap(&self, clock: Instant, interval: std::time::Instant) -> bool {
        clock.duration_since(self.last_tick_clock) > REKEY_TIMEOUT
            || interval.duration_since(self.last_tick_interval) > REKEY_TIMEOUT
    }

    fn observe_gap(&mut self) {
        let clock = Instant::now();
        if self.freshness_gap(clock, std::time::Instant::now())
            && gap_date_due(self.last_gap_clock, self.last_tick_clock, clock)
        {
            self.last_gap_clock = Some(clock);
        }
    }

    fn note_wake_gap(&mut self, operation: &'static str) {
        let clock = Instant::now();
        let interval = std::time::Instant::now();
        if let Some(gap) = self.wake_gap.as_ref() {
            if gap.operation == "tick" && clock.duration_since(gap.clock) <= Duration::from_secs(3)
            {
                tracing::info!(
                    target: "chan_wireguard::wake",
                    operation,
                    from_tick_clock_ms = clock.duration_since(gap.clock).as_millis() as u64,
                    from_tick_interval_ms = interval.duration_since(gap.interval).as_millis() as u64,
                    "driver handled work after a wake tick"
                );
                self.wake_gap = None;
                return;
            }
            if gap.operation != "tick" && clock.duration_since(gap.clock) <= Duration::from_secs(1)
            {
                return;
            }
            self.wake_gap = None;
        }
        let since_clock = clock.duration_since(self.last_tick_clock);
        let since_interval = interval.duration_since(self.last_tick_interval);
        if !self.tick_gap(clock, interval) {
            return;
        }
        if self.freshness_gap(clock, interval)
            && gap_date_due(self.last_gap_clock, self.last_tick_clock, clock)
        {
            self.last_gap_clock = Some(clock);
        }
        tracing::info!(
            target: "chan_wireguard::wake",
            operation,
            since_clock_ms = since_clock.as_millis() as u64,
            since_interval_ms = since_interval.as_millis() as u64,
            "driver handled work after a tick gap"
        );
        self.wake_gap = Some(WakeGap {
            operation,
            clock,
            interval,
        });
    }

    fn note_driver_tick(&mut self) {
        let clock = Instant::now();
        let interval = std::time::Instant::now();
        let mut paired = false;
        if let Some(gap) = self.wake_gap.as_ref() {
            if gap.operation == "tick" {
                if clock.duration_since(gap.clock) > Duration::from_secs(3) {
                    self.wake_gap = None;
                }
            } else if clock.duration_since(gap.clock) <= Duration::from_secs(1) {
                tracing::info!(
                    target: "chan_wireguard::wake",
                    operation = gap.operation,
                    to_tick_clock_ms = clock.duration_since(gap.clock).as_millis() as u64,
                    to_tick_interval_ms = interval.duration_since(gap.interval).as_millis() as u64,
                    "driver tick followed work after a gap"
                );
                self.wake_gap = None;
                paired = true;
            } else {
                self.wake_gap = None;
            }
        }
        if !paired && self.wake_gap.is_none() && self.tick_gap(clock, interval) {
            let since_clock = clock.duration_since(self.last_tick_clock);
            let since_interval = interval.duration_since(self.last_tick_interval);
            if self.freshness_gap(clock, interval)
                && gap_date_due(self.last_gap_clock, self.last_tick_clock, clock)
            {
                self.last_gap_clock = Some(clock);
            }
            tracing::info!(
                target: "chan_wireguard::wake",
                operation = "tick",
                since_clock_ms = since_clock.as_millis() as u64,
                since_interval_ms = since_interval.as_millis() as u64,
                "driver handled work after a tick gap"
            );
            self.wake_gap = Some(WakeGap {
                operation: "tick",
                clock,
                interval,
            });
        }
        self.last_tick_clock = clock;
        self.last_tick_interval = interval;
    }

    fn finish_refresh_wait(&mut self, started: Instant, planned: Duration) {
        let clock = Instant::now();
        let interval = std::time::Instant::now();
        if self
            .wake_gap
            .as_ref()
            .is_some_and(|gap| gap.operation != "tick")
        {
            let gap = self.wake_gap.take().expect("non-tick wake gap");
            tracing::info!(
                target: "chan_wireguard::wake",
                operation = gap.operation,
                to_tick_clock_ms = clock.duration_since(gap.clock).as_millis() as u64,
                to_tick_interval_ms = interval.duration_since(gap.interval).as_millis() as u64,
                "refresh wait followed work after a gap"
            );
        }
        if clock.duration_since(started) > planned + Duration::from_secs(1) {
            if self.freshness_gap(clock, interval)
                && gap_date_due(self.last_gap_clock, self.last_tick_clock, clock)
            {
                self.last_gap_clock = Some(clock);
            }
            tracing::info!(
                target: "chan_wireguard::wake",
                operation = "refresh",
                since_clock_ms = clock.duration_since(self.last_tick_clock).as_millis() as u64,
                since_interval_ms = interval.duration_since(self.last_tick_interval).as_millis() as u64,
                "driver returned from refresh wait after a clock gap"
            );
            self.wake_gap = Some(WakeGap {
                operation: "refresh",
                clock,
                interval,
            });
        }
        self.last_tick_clock = clock;
        self.last_tick_interval = interval;
    }

    async fn start_refresh(&mut self, mut request: RefreshRequest, work: &mut [u8]) {
        if request.reply.is_closed() {
            return;
        }
        self.note_wake_gap("refresh");
        #[cfg(test)]
        self.progress_tx
            .send_modify(|progress| progress.refresh_entered_at_tick = Some(progress.ticks));
        let mut v4 = vec![0u8; MAX_DATAGRAM];
        let mut v6 = vec![0u8; MAX_DATAGRAM];
        let unanswered = self.wire.lock().tunn.newest_unanswered_initiation();
        if let Some(sent) = unanswered {
            let age = sent.elapsed();
            if age < Duration::from_secs(1) {
                let planned = Duration::from_secs(1) - age;
                let started = Instant::now();
                let deadline = tokio::time::Instant::now() + planned;
                while self
                    .wire
                    .lock()
                    .tunn
                    .newest_unanswered_initiation()
                    .is_some_and(|sent| sent.elapsed() < Duration::from_secs(1))
                {
                    let received = tokio::select! {
                        _ = tokio::time::sleep_until(deadline) => break,
                        _ = request.reply.closed() => {
                            self.finish_refresh_wait(started, planned);
                            return;
                        },
                        result = Sockets::receive(&self.sockets.v4, &mut v4) => result.map(|(len, from)| (len, from, true)),
                        result = Sockets::receive(&self.sockets.v6, &mut v6) => result.map(|(len, from)| (len, from, false)),
                    };
                    match received {
                        Ok((len, from, true)) => self.handle_datagram(&v4[..len], from, work).await,
                        Ok((len, from, false)) => {
                            self.handle_datagram(&v6[..len], from, work).await
                        }
                        Err(error) => {
                            tracing::debug!(%error, "tunnel socket receive while refreshing");
                            if error.kind() != io::ErrorKind::ConnectionReset {
                                break;
                            }
                        }
                    }
                }
                self.finish_refresh_wait(started, planned);
                if request.reply.is_closed() {
                    return;
                }
            }
        }
        tokio::task::yield_now().await;
        #[cfg(test)]
        BEFORE_REFRESH_DRAIN.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot
                .as_ref()
                .is_some_and(|(stack, _)| *stack == Arc::as_ptr(&self.shared) as usize)
            {
                let (_, before_drain) = slot.take().unwrap();
                drop(slot);
                before_drain(self);
            }
        });
        self.drain_before_tick(&mut v4, &mut v6, work).await;
        if request.reply.is_closed() {
            return;
        }
        let endpoint = self.wire.lock().endpoint;
        let adopted = if endpoint.is_some()
            && self.deferred_initiation.is_none()
            && self.wire.lock().tunn.can_adopt_initiation()
        {
            self.initiation
                .as_ref()
                .map(|initiation| initiation.bytes.clone())
        } else {
            None
        };
        let mut replacement = Sockets::default();
        for v4 in [true, false] {
            let needed = self.sockets.get(v4).is_some()
                || endpoint.is_some_and(|address| address.is_ipv4() == v4)
                || self.answers.iter().any(|answer| answer.is_ipv4() == v4);
            if needed {
                let address: SocketAddr = if v4 {
                    (Ipv4Addr::LOCALHOST, 0).into()
                } else {
                    (Ipv6Addr::LOCALHOST, 0).into()
                };
                if let Err(error) = replacement.ensure(address) {
                    let _ = request.reply.send(Err(error));
                    return;
                }
            }
        }
        self.sockets = replacement;
        #[cfg(test)]
        {
            self.socket_generation += 1;
        }
        self.initiation = adopted.as_ref().map(|bytes| Initiation {
            bytes: bytes.clone(),
            probed: false,
            retargeted: false,
        });
        self.pending_initiation = false;
        self.tried.clear();
        self.deferred_initiation = None;
        self.resolver.start_for_refresh();
        self.active_refresh = Some(ActiveRefresh {
            reply: request.reply,
            initiation_indexes: VecDeque::new(),
            needs_initiation: adopted.is_none(),
        });
        #[cfg(test)]
        self.progress_tx
            .send_modify(|progress| progress.refreshes_started += 1);
        if let (Some(bytes), Some(to)) = (adopted, endpoint) {
            if !self.send_to(&bytes, to).await {
                // The old socket sent this index already. Retrying its copy
                // through the replacement socket does not start a new attempt.
                self.deferred_initiation = Some(DeferredInitiation {
                    bytes,
                    gap: Duration::ZERO,
                    target: Some(to),
                });
            }
        }
        if self.wire.lock().tunn.time_since_last_handshake().is_some() {
            self.send_packet(&[], work).await;
        }
        self.drive_refresh(work).await;
    }

    fn initiation_floor_passed(&self) -> bool {
        self.initiation_floor_passed_after(REKEY_TIMEOUT)
    }

    fn initiation_floor_passed_after(&self, gap: Duration) -> bool {
        self.last_initiation_sent
            .is_none_or(|sent| sent.elapsed() >= gap)
    }

    fn cancelled_refresh_releasable(&self) -> bool {
        self.active_refresh.as_ref().is_some_and(|refresh| {
            refresh.reply.is_closed()
                && (!refresh.needs_initiation
                    || !refresh.initiation_indexes.is_empty()
                    || self.wire.lock().endpoint.is_none())
        })
    }

    async fn drive_refresh(&mut self, work: &mut [u8]) {
        if self.cancelled_refresh_releasable() {
            self.active_refresh = None;
            return;
        }
        let needed = self
            .active_refresh
            .as_ref()
            .is_some_and(|refresh| refresh.needs_initiation);
        if needed && self.wire.lock().endpoint.is_some() && self.initiation_floor_passed() {
            let len = {
                let mut wire = self.wire.lock();
                match wire.tunn.format_handshake_initiation(work, true) {
                    TunnResult::WriteToNetwork(packet) => packet.len(),
                    TunnResult::Err(error) => {
                        tracing::debug!(%error, "refresh initiation failed");
                        0
                    }
                    _ => 0,
                }
            };
            if len > 0 {
                if let Some(refresh) = &mut self.active_refresh {
                    refresh.needs_initiation = false;
                }
                self.transmit(&work[..len]).await;
            }
        }
        if self.cancelled_refresh_releasable() {
            self.active_refresh = None;
        }
    }

    async fn refresh_probe_answers(&mut self) {
        if self.active_refresh.is_none() {
            return;
        }
        let Some(bytes) = self
            .initiation
            .as_ref()
            .map(|initiation| initiation.bytes.clone())
        else {
            return;
        };
        let current = self.wire.lock().endpoint;
        let answers = self.answers.clone();
        for answer in answers {
            if Some(answer) != current {
                self.send_to(&bytes, answer).await;
            }
        }
    }

    async fn run(mut self) {
        let _shut_down = ShutDown(self.shared.clone());
        let mut datagram = vec![0u8; MAX_DATAGRAM];
        let mut datagram6 = vec![0u8; MAX_DATAGRAM];
        let mut work = vec![0u8; MAX_DATAGRAM + SEAL_OVERHEAD];
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        self.resolver.start();

        loop {
            #[cfg(test)]
            if let Ok(deferred) = self.defer_test_rx.try_recv() {
                self.deferred_initiation = Some(deferred);
            }
            #[cfg(test)]
            if self.floor_test_rx.try_recv().is_ok() {
                self.last_initiation_sent = Some(Instant::now());
            }
            let (outbound, delay, saturated) = {
                let mut stack = self.shared.stack.lock();
                let delay = stack.poll();
                let saturated = stack.device.outbound_saturated();
                (stack.device.drain_outbound(), delay, saturated)
            };
            for packet in &outbound {
                self.send_packet(packet, &mut work).await;
            }
            if saturated {
                // More is waiting behind the drained batch. Yield first so
                // a reader sharing this thread gets to drain its side.
                tokio::task::yield_now().await;
                continue;
            }
            #[cfg(test)]
            self.note_stack_idle(delay.is_none());

            let stack_timer = async {
                match delay {
                    Some(delay) => tokio::time::sleep(delay).await,
                    None => std::future::pending().await,
                }
            };
            let resolve_deadline = self.resolver.deadline();
            let event = tokio::select! {
                received = Sockets::receive(&self.sockets.v4, &mut datagram) => match received {
                    Ok((len, from)) => Event::Datagram(len, from),
                    Err(error) => Event::ReceiveFailed { error, v4: true },
                },
                received = Sockets::receive(&self.sockets.v6, &mut datagram6) => match received {
                    Ok((len, from)) => Event::Datagram(len, from),
                    Err(error) => Event::ReceiveFailed { error, v4: false },
                },
                _ = self.shared.kicked() => Event::Kick,
                _ = tick.tick() => Event::Tick,
                _ = stack_timer => Event::StackTimer,
                result = self.resolver.completed() => Event::Resolved(result),
                _ = resolver::deadline(resolve_deadline) => Event::ResolveTimeout,
                request = self.refresh_rx.recv(), if self.active_refresh.is_none() => Event::Refresh(request),
            };
            #[cfg(test)]
            let event = if FORCE_TICK_ONCE.get() == Some(Arc::as_ptr(&self.shared) as usize) {
                FORCE_TICK_ONCE.set(None);
                Event::Tick
            } else {
                event
            };
            #[cfg(test)]
            let event = match (event, RECEIVE_ERROR.get()) {
                (Event::Kick, Some((stack, kind)))
                    if stack == Arc::as_ptr(&self.shared) as usize =>
                {
                    RECEIVE_ERROR.set(None);
                    Event::ReceiveFailed {
                        error: kind.into(),
                        v4: true,
                    }
                }
                (event, _) => event,
            };
            match event {
                Event::Datagram(len, from) => {
                    let datagram = if from.is_ipv4() {
                        &mut datagram
                    } else {
                        &mut datagram6
                    };
                    self.handle_datagram(&datagram[..len], from, &mut work)
                        .await;
                    for _ in 1..RECEIVE_BURST {
                        let Some(socket) = self.sockets.get(from.is_ipv4()) else {
                            break;
                        };
                        match socket.try_recv_from(datagram) {
                            Ok((len, from)) => {
                                self.handle_datagram(&datagram[..len], from, &mut work)
                                    .await;
                            }
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                            Err(error) => {
                                tracing::debug!(%error, "tunnel socket receive during drain")
                            }
                        }
                    }
                }
                Event::ReceiveFailed { error, v4 } => {
                    // An ICMP unreachable for an earlier send surfaces here
                    // on some platforms; the socket itself is fine.
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
                    ) {
                        tracing::debug!(%error, "tunnel socket receive");
                        continue;
                    }
                    // A network change can break the socket while the
                    // session stays valid. The next send binds a new one;
                    // waiting for the tick keeps a lasting error from
                    // spinning this loop.
                    tracing::warn!(%error, "tunnel socket receive failed; replacing the socket");
                    self.sockets.remove(v4);
                    tick.tick().await;
                    self.drain_before_tick(&mut datagram, &mut datagram6, &mut work)
                        .await;
                    self.tick(&mut work).await;
                    // The peer learns the new source port only from an
                    // authenticated packet, and an idle tunnel sends none.
                    let live = self.wire.lock().tunn.time_since_last_handshake().is_some();
                    if live {
                        self.send_packet(&[], &mut work).await;
                    }
                }
                Event::Tick => {
                    self.drain_before_tick(&mut datagram, &mut datagram6, &mut work)
                        .await;
                    self.tick(&mut work).await;
                }
                Event::Resolved(result) => self.resolved(result).await,
                Event::ResolveTimeout => {
                    self.resolver.timed_out();
                    let timeout = io::Error::new(io::ErrorKind::TimedOut, "lookup timed out");
                    self.failed(self.unresolved(timeout));
                    self.lookup_ended().await;
                }
                Event::Kick | Event::StackTimer => {}
                Event::Refresh(Some(request)) => self.start_refresh(request, &mut work).await,
                Event::Refresh(None) => return,
            }
        }
    }

    /// Seal one IP packet from the stack and send it. Without a session
    /// the core queues the packet and hands back the handshake initiation
    /// instead.
    async fn send_packet(&mut self, packet: &[u8], work: &mut [u8]) {
        if is_tcp_syn(packet) {
            self.note_wake_gap("dial");
            #[cfg(test)]
            self.progress_tx.send_modify(|p| p.syn_packets += 1);
        }
        let len = {
            let mut wire = self.wire.lock();
            match wire.tunn.encapsulate(packet, work) {
                TunnResult::WriteToNetwork(sealed) => sealed.len(),
                TunnResult::Err(e) => {
                    tracing::debug!(error = %e, "dropping an outgoing packet");
                    return;
                }
                TunnResult::Done
                | TunnResult::WriteToTunnelV4(..)
                | TunnResult::WriteToTunnelV6(..) => return,
            }
        };
        self.transmit(&work[..len]).await;
    }

    async fn drain_before_tick(&mut self, v4: &mut [u8], v6: &mut [u8], work: &mut [u8]) {
        // A buffered handshake answer can rescue an attempt that this overdue
        // tick would expire. Split the burst so neither socket can starve the other.
        // Read the kernel queue even when its readiness event has not been polled yet.
        for (family_v4, buf) in [(true, v4), (false, v6)] {
            for _ in 0..RECEIVE_BURST / 2 {
                let Some(socket) = self.sockets.bound(family_v4) else {
                    break;
                };
                #[cfg(test)]
                let injected = DRAIN_ERROR_ONCE.get() == Some(Arc::as_ptr(&self.shared) as usize);
                #[cfg(test)]
                if injected {
                    DRAIN_ERROR_ONCE.set(None);
                }
                #[cfg(test)]
                let received = if injected {
                    Err(io::Error::other("one-shot drain receive error"))
                } else {
                    socket.kernel.recv_from(buf)
                };
                #[cfg(not(test))]
                let received = socket.kernel.recv_from(buf);
                match received {
                    Ok((len, from)) => {
                        #[cfg(test)]
                        DRAIN_COUNT.set(DRAIN_COUNT.get() + 1);
                        self.handle_datagram(&buf[..len], from, work).await;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => tracing::debug!(%error, "tunnel socket receive during drain"),
                }
            }
        }
    }

    async fn handle_datagram(&mut self, datagram: &[u8], from: SocketAddr, work: &mut [u8]) {
        if datagram.is_empty() {
            tracing::trace!(%from, "dropping an empty network datagram");
            return;
        }
        self.observe_gap();
        let mut to_network: Vec<Vec<u8>> = Vec::new();
        let mut to_stack: Vec<Vec<u8>> = Vec::new();
        #[cfg(test)]
        let mut completed_initiator = false;
        {
            let mut wire = self.wire.lock();
            let previous_age = wire.tunn.time_since_last_handshake();
            let mut authenticated = false;
            let mut drain = false;
            match wire.tunn.decapsulate(Some(from.ip()), datagram, work) {
                TunnResult::Done => authenticated = !is_cookie_reply(datagram),
                TunnResult::Err(e) => {
                    tracing::trace!(error = %e, %from, "dropping a datagram");
                }
                TunnResult::WriteToNetwork(reply) => {
                    authenticated = !is_cookie_reply(reply);
                    to_network.push(reply.to_vec());
                    drain = true;
                }
                TunnResult::WriteToTunnelV4(packet, src) => {
                    authenticated = true;
                    self.accept_packet(&mut to_stack, packet, IpAddr::V4(src));
                }
                TunnResult::WriteToTunnelV6(packet, src) => {
                    authenticated = true;
                    self.accept_packet(&mut to_stack, packet, IpAddr::V6(src));
                }
            }
            // A completed handshake releases the packets queued behind it.
            while drain {
                match wire.tunn.decapsulate(None, &[], work) {
                    TunnResult::WriteToNetwork(sealed) => to_network.push(sealed.to_vec()),
                    _ => drain = false,
                }
            }
            if authenticated {
                if datagram.len() == 92 && datagram[..4] == [2, 0, 0, 0] {
                    let index =
                        u32::from_le_bytes(datagram[8..12].try_into().expect("response index"));
                    if self
                        .active_refresh
                        .as_ref()
                        .is_some_and(|refresh| refresh.answered(index, self.last_gap_clock))
                    {
                        if let Some(refresh) = self.active_refresh.take() {
                            let _ = refresh.reply.send(Ok(()));
                        }
                    }
                }
                if wire.endpoint != Some(from) {
                    tracing::info!(old = ?wire.endpoint, new = %from, "peer endpoint moved");
                    wire.endpoint = Some(from);
                }
                if let Some(age) = wire.tunn.time_since_last_handshake() {
                    if previous_age.is_none_or(|previous| age < previous) {
                        self.initiation = None;
                        self.tried.clear();
                    }
                    wire.last_handshake = Some((Instant::now(), age));
                    if std::mem::take(&mut self.logged_session_loss) {
                        tracing::warn!(
                            endpoint = %self.endpoint_name,
                            address = ?wire.endpoint,
                            "WireGuard session established"
                        );
                    }
                }
                if datagram.len() == 92 && datagram[..4] == [2, 0, 0, 0] {
                    #[cfg(test)]
                    {
                        completed_initiator = true;
                    }
                    self.pending_initiation = false;
                    self.deferred_initiation = None;
                    if self
                        .initiation
                        .as_ref()
                        .is_some_and(|initiation| datagram[8..12] == initiation.bytes[4..8])
                    {
                        self.initiation = None;
                        self.tried.clear();
                    }
                }
            }
        }
        #[cfg(test)]
        let pushed_to_stack = !to_stack.is_empty();
        if !to_stack.is_empty() {
            let mut stack = self.shared.stack.lock();
            for packet in to_stack {
                stack.device.push_inbound(packet);
            }
        }
        #[cfg(test)]
        if pushed_to_stack {
            self.note_stack_idle(false);
        }
        for sealed in &to_network {
            self.transmit(sealed).await;
        }
        #[cfg(test)]
        if completed_initiator {
            self.note_initiator_handshake();
        }
    }

    /// Cryptokey routing on the receive side: a packet the peer sends from
    /// an address outside its allowed IPs is dropped, whatever it says.
    fn accept_packet(&self, to_stack: &mut Vec<Vec<u8>>, packet: &[u8], src: IpAddr) {
        if self.allowed_ips.iter().any(|c| c.contains(src)) {
            to_stack.push(packet.to_vec());
        } else {
            tracing::debug!(%src, "dropping a packet from outside the peer's allowed IPs");
        }
    }

    fn record_expiry(&mut self) {
        let wire = self.wire.lock();
        let age = wire.last_handshake.map(|(at, age)| age + at.elapsed());
        let last_handshake = age.map_or_else(
            || "never".to_string(),
            |age| format!("{:.1}s", age.as_secs_f64()),
        );
        let message = if wire.last_handshake.is_some() {
            "WireGuard session lost"
        } else {
            "WireGuard session handshake has not completed"
        };
        if !self.logged_session_loss
            && (self.transmitted_initiation || wire.last_handshake.is_some())
        {
            tracing::warn!(
                endpoint = %self.endpoint_name,
                address = ?wire.endpoint,
                last_handshake = %last_handshake,
                "{message}"
            );
            self.logged_session_loss = true;
        } else {
            tracing::debug!(
                endpoint = %self.endpoint_name,
                address = ?wire.endpoint,
                last_handshake = %last_handshake,
                "{message}"
            );
        }
        let fresh_attempt = wire.tunn.initiator_attempt_in_progress();
        drop(wire);
        if fresh_attempt {
            return;
        }
        if let Some(initiation) = &mut self.initiation {
            initiation.probed = false;
            initiation.retargeted = false;
        }
        self.pending_initiation = false;
        self.initiation = None;
        self.deferred_initiation = None;
        self.tried.clear();
        self.looked_up_at = None;
        if let Some(refresh) = &mut self.active_refresh {
            refresh.needs_initiation = true;
        }
    }

    async fn tick(&mut self, work: &mut [u8]) {
        self.note_driver_tick();
        if self.cancelled_refresh_releasable() {
            self.active_refresh = None;
        }
        let prior_expiry = self.wire.lock().tunn.expiry_applied_since_last_tick();
        if prior_expiry {
            self.record_expiry();
        }
        let deferred = self.deferred_initiation.take();
        let (len, expired, was_expired) = {
            let mut wire = self.wire.lock();
            let was_expired = wire.tunn.is_expired();
            match wire.tunn.update_timers(work) {
                TunnResult::WriteToNetwork(sealed) => (sealed.len(), false, was_expired),
                TunnResult::Err(WireGuardError::ConnectionExpired) => (0, true, was_expired),
                TunnResult::Err(e) => {
                    tracing::debug!(error = %e, "timer tick");
                    (0, false, was_expired)
                }
                TunnResult::Done
                | TunnResult::WriteToTunnelV4(..)
                | TunnResult::WriteToTunnelV6(..) => (0, false, was_expired),
            }
        };
        if expired && !was_expired && !prior_expiry {
            self.record_expiry();
        }
        let core_initiation = len > 0 && is_handshake_initiation(&work[..len]);
        if len > 0 {
            if let Some(target) = deferred
                .as_ref()
                .and_then(|held| held.target)
                .filter(|_| core_initiation)
            {
                self.send_held_initiation(&work[..len], target, REKEY_TIMEOUT)
                    .await;
            } else {
                self.transmit(&work[..len]).await;
            }
        }
        if expired {
            self.drive_refresh(work).await;
        } else {
            if self.active_refresh.as_ref().is_some_and(|refresh| {
                !refresh.initiation_indexes.is_empty()
                    && !self.wire.lock().tunn.initiator_attempt_in_progress()
            }) {
                if let Some(refresh) = &mut self.active_refresh {
                    refresh.needs_initiation = true;
                }
            }
            if self.pending_initiation {
                self.resolver.start();
            }
            if !core_initiation {
                if let Some(deferred) = deferred {
                    if self
                        .last_initiation_sent
                        .is_some_and(|sent| sent.elapsed() < deferred.gap)
                    {
                        self.deferred_initiation = Some(deferred);
                    } else if let Some(target) = deferred.target {
                        self.send_held_initiation(&deferred.bytes, target, deferred.gap)
                            .await;
                    } else {
                        self.transmit_with_gap(&deferred.bytes, Some(deferred.gap))
                            .await;
                    }
                }
            }
            self.drive_refresh(work).await;
        }
        #[cfg(test)]
        self.note_tick();
    }

    fn unresolved(&self, error: io::Error) -> io::Error {
        io::Error::new(
            error.kind(),
            format!("endpoint did not resolve: {}: {error}", self.endpoint_name),
        )
    }

    /// Publish a failure. A lookup fails every few seconds while dials
    /// keep coming, so only a new or changed failure logs at warn. A
    /// timed-out lookup is not retried: it says it waits for the system
    /// resolver instead.
    fn failed(&mut self, error: io::Error) {
        let message = error.to_string();
        let stalled = self.resolver.stalled();
        let repeat = self.logged_failure.as_deref() == Some(message.as_str());
        match (repeat, stalled) {
            (false, false) => {
                tracing::warn!(error = %message, "WireGuard endpoint failed; retrying");
            }
            (false, true) => tracing::warn!(
                error = %message,
                "WireGuard endpoint lookup stalled; waiting for the system resolver"
            ),
            (true, false) => {
                tracing::debug!(error = %message, "WireGuard endpoint still failing; retrying");
            }
            (true, true) => tracing::debug!(
                error = %message,
                "WireGuard endpoint lookup still stalled; waiting for the system resolver"
            ),
        }
        if !repeat {
            self.logged_failure = Some(message);
        }
        self.resolution_tx.send_replace(Resolution {
            error: Some(Arc::new(error)),
            stalled,
        });
    }

    /// A late answer stays available for the next core-produced attempt;
    /// resolution itself never starts a handshake on a live session.
    async fn resolved(&mut self, result: io::Result<Vec<SocketAddr>>) {
        match result {
            Err(error) => self.failed(self.unresolved(error)),
            Ok(answers) => {
                if self
                    .last_adopted
                    .is_some_and(|address| !answers.contains(&address))
                {
                    self.last_adopted = None;
                }
                self.answers = answers;
                let applied =
                    if self.active_refresh.is_some() && self.wire.lock().endpoint.is_some() {
                        Ok(None)
                    } else {
                        self.apply_answer().await
                    };
                match applied {
                    Err(error) => self.failed(error),
                    Ok(_) => {
                        if self.logged_failure.take().is_some() {
                            tracing::warn!(endpoint = %self.endpoint_name, "WireGuard endpoint lookup recovered");
                        }
                        self.resolution_tx.send_replace(Resolution::default());
                    }
                }
            }
        }
        self.lookup_ended().await;
        self.refresh_probe_answers().await;
    }

    /// Keep an address still in the answer set while its session is live.
    /// A stale path may move on each retry, without revisiting an address
    /// already tried in this handshake. A live path gets one probe only.
    fn adopt(&self) -> Option<(SocketAddr, Adoption)> {
        let wire = self.wire.lock();
        let Some(current) = wire.endpoint else {
            return self
                .answers
                .first()
                .copied()
                .map(|answer| (answer, Adoption::Moved));
        };
        let stale = wire
            .tunn
            .time_since_last_handshake()
            .is_none_or(|age| age > STALE_HANDSHAKE);
        let initiation = self.initiation.as_ref()?;
        if stale {
            if initiation.retargeted
                || (!self.tried.contains(&current) && self.answers.contains(&current))
            {
                return None;
            }
        } else if initiation.probed || self.answers.contains(&current) {
            return None;
        }
        let answer = self.answers.iter().copied().find(|answer| {
            *answer != current
                && !self.tried.contains(answer)
                && (stale || Some(*answer) != self.last_adopted)
        })?;
        Some((
            answer,
            if stale {
                Adoption::Moved
            } else {
                Adoption::Probe
            },
        ))
    }

    async fn apply_answer(&mut self) -> io::Result<Option<Adoption>> {
        let Some((answer, adoption)) = self.adopt() else {
            return Ok(None);
        };
        self.sockets.ensure(answer).map_err(|error| {
            self.tried.insert(answer);
            io::Error::new(
                error.kind(),
                format!("binding a UDP socket for {answer}: {error}"),
            )
        })?;
        {
            let mut wire = self.wire.lock();
            if adoption == Adoption::Moved {
                tracing::info!(old = ?wire.endpoint, new = %answer, "endpoint resolved");
                wire.endpoint = Some(answer);
                self.last_adopted = Some(answer);
            } else {
                tracing::info!(endpoint = ?wire.endpoint, answer = %answer,
                    "endpoint name answered a new address; probing with the current handshake");
            }
        }
        if let Some(initiation) = &mut self.initiation {
            if adoption == Adoption::Probe {
                initiation.probed = true;
            } else {
                self.tried.insert(answer);
                initiation.retargeted = true;
            }
            if !self.pending_initiation {
                let bytes = initiation.bytes.clone();
                self.send_to(&bytes, answer).await;
            }
        }
        Ok(Some(adoption))
    }

    /// A lookup ended, by an answer, a failure or its deadline. An
    /// initiation held for want of an endpoint leaves now if there is one;
    /// without one it waits for the next lookup, which the tick starts.
    async fn lookup_ended(&mut self) {
        self.looked_up_at = Some(Instant::now());
        let endpoint = self.wire.lock().endpoint;
        if let (true, Some(endpoint)) = (self.pending_initiation, endpoint) {
            self.initiate(endpoint).await;
        }
        let mut work = [0u8; 148];
        self.drive_refresh(&mut work).await;
    }

    /// Regenerate a held initiation when its first address arrives, so
    /// time spent resolving does not consume its transmission retry clock.
    async fn initiate(&mut self, to: SocketAddr) {
        self.pending_initiation = false;
        let mut initiation = [0; 148];
        let len = {
            let mut wire = self.wire.lock();
            match wire.tunn.format_handshake_initiation(&mut initiation, true) {
                TunnResult::WriteToNetwork(packet) => packet.len(),
                _ => return,
            }
        };
        if !self.initiation_floor_passed() {
            self.deferred_initiation = Some(DeferredInitiation {
                bytes: initiation[..len].to_vec(),
                gap: REKEY_TIMEOUT,
                target: Some(to),
            });
            return;
        }
        self.send_held_initiation(&initiation[..len], to, REKEY_TIMEOUT)
            .await;
    }

    async fn send_held_initiation(&mut self, datagram: &[u8], to: SocketAddr, gap: Duration) {
        self.initiation = Some(Initiation {
            bytes: datagram.to_vec(),
            probed: false,
            retargeted: true,
        });
        self.tried.insert(to);
        if !self.send_to(datagram, to).await {
            self.deferred_initiation = Some(DeferredInitiation {
                bytes: datagram.to_vec(),
                gap,
                target: Some(to),
            });
        }
    }

    /// Every initiation asks for a lookup, unless an endpoint is known and
    /// one ended no more than `REKEY_TIMEOUT` ago. One to a known endpoint
    /// does not wait for it; without an endpoint it is held until a lookup
    /// gives one.
    fn look_up_on_initiation(&mut self, known: bool) {
        let fresh = self
            .looked_up_at
            .is_some_and(|at| at.elapsed() <= REKEY_TIMEOUT);
        if !(known && fresh) {
            self.resolver.start();
        }
    }

    async fn transmit(&mut self, datagram: &[u8]) {
        self.transmit_with_gap(datagram, None).await;
    }

    async fn transmit_with_gap(&mut self, datagram: &[u8], held_gap: Option<Duration>) {
        let endpoint = self.wire.lock().endpoint;
        let initiating = is_handshake_initiation(datagram);
        if initiating && (endpoint.is_some() || !self.answers.is_empty()) {
            let retry = self
                .active_refresh
                .as_ref()
                .is_some_and(|refresh| !refresh.initiation_indexes.is_empty());
            let gap = held_gap.unwrap_or_else(|| {
                REKEY_TIMEOUT
                    + if retry {
                        Duration::from_millis(u64::from(OsRng.next_u32() % 334))
                    } else {
                        Duration::ZERO
                    }
            });
            if !self.initiation_floor_passed_after(gap) {
                self.deferred_initiation = Some(DeferredInitiation {
                    bytes: datagram.to_vec(),
                    gap,
                    target: None,
                });
                return;
            }
        }
        if initiating {
            match &mut self.initiation {
                Some(initiation) => {
                    initiation.bytes = datagram.to_vec();
                    initiation.retargeted = false;
                }
                None => {
                    self.initiation = Some(Initiation {
                        bytes: datagram.to_vec(),
                        probed: false,
                        retargeted: false,
                    })
                }
            }
            self.look_up_on_initiation(endpoint.is_some());
            self.pending_initiation = endpoint.is_none();
        }
        let mut moved = false;
        let live = self
            .wire
            .lock()
            .tunn
            .time_since_last_handshake()
            .is_some_and(|age| age <= STALE_HANDSHAKE);
        // The first attempt after a completed handshake or expiry asks for
        // a current answer before redirecting a stale path. Later retries
        // can advance through the set already returned for that attempt.
        if initiating && self.active_refresh.is_none() && (live || !self.tried.is_empty()) {
            match self.apply_answer().await {
                Ok(adoption) => moved = adoption == Some(Adoption::Moved),
                Err(error) => self.failed(error),
            }
        }
        if let Some(endpoint) = endpoint.filter(|_| !moved) {
            let sent_before = self.last_initiation_sent;
            let sent = self.send_to(datagram, endpoint).await;
            if initiating && !sent && self.last_initiation_sent == sent_before {
                self.deferred_initiation = Some(DeferredInitiation {
                    bytes: datagram.to_vec(),
                    gap: REKEY_TIMEOUT,
                    target: Some(endpoint),
                });
            }
            if initiating {
                self.tried.insert(endpoint);
            }
        }
        if initiating {
            self.refresh_probe_answers().await;
        }
    }

    async fn send_to(&mut self, datagram: &[u8], to: SocketAddr) -> bool {
        #[cfg(test)]
        if SEND_ERROR.get() == Some((Arc::as_ptr(&self.shared) as usize, self.socket_generation)) {
            tracing::debug!(endpoint = %to, "injected tunnel socket send error");
            return false;
        }
        #[cfg(test)]
        if SILENT_SOCKET.get() == Some((Arc::as_ptr(&self.shared) as usize, self.socket_generation))
        {
            return self.record_sent(datagram);
        }
        if let Err(e) = self.sockets.ensure(to) {
            tracing::debug!(error = %e, endpoint = %to, "binding the tunnel socket");
            return false;
        }
        let Some(socket) = self.sockets.get(to.is_ipv4()) else {
            return false;
        };
        if let Err(e) = socket.send_to(datagram, to).await {
            tracing::debug!(error = %e, endpoint = %to, "tunnel socket send");
            false
        } else {
            self.record_sent(datagram)
        }
    }

    fn record_sent(&mut self, datagram: &[u8]) -> bool {
        if is_handshake_initiation(datagram) {
            self.observe_gap();
            let at = Instant::now();
            let index = u32::from_le_bytes(datagram[4..8].try_into().expect("initiation index"));
            self.wire.lock().tunn.note_initiation_sent(index, at);
            if !self.sent_initiation_indexes.contains(&index) {
                self.last_initiation_sent = Some(at);
                self.sent_initiation_indexes.push_back(index);
                if self.sent_initiation_indexes.len() > 2 {
                    self.sent_initiation_indexes.pop_front();
                }
            }
            DeferredInitiation::retire_on_matching_send(&mut self.deferred_initiation, datagram);
            self.transmitted_initiation = true;
            #[cfg(test)]
            self.progress_tx
                .send_modify(|progress| progress.initiations_sent += 1);
            if let Some(refresh) = &mut self.active_refresh {
                refresh.sent(datagram, at);
                refresh.needs_initiation = false;
            }
        }
        true
    }

    #[cfg(test)]
    fn note_stack_idle(&self, idle: bool) {
        self.progress_tx.send_if_modified(|p| {
            if p.stack_idle != idle {
                p.stack_idle = idle;
                true
            } else {
                false
            }
        });
    }

    #[cfg(test)]
    fn note_initiator_handshake(&self) {
        self.progress_tx
            .send_modify(|p| p.initiator_handshakes += 1);
    }

    #[cfg(test)]
    fn note_tick(&self) {
        self.progress_tx.send_modify(|p| p.ticks += 1);
    }
}

#[cfg(test)]
#[path = "tunnel_resolution_tests.rs"]
mod resolution_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::*;
    use crate::x25519::{PublicKey, StaticSecret};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::timeout;

    #[tokio::test]
    async fn echoes_a_mebibyte_each_way() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let server = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let (mut rx, mut tx) = tokio::io::split(stream);
            let copied = tokio::io::copy(&mut rx, &mut tx).await.unwrap();
            tx.shutdown().await.unwrap();
            copied
        });

        let stream = timeout(WAIT, a.connect(b_port(port)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stream.local_addr().ip(), A_ADDR.parse::<IpAddr>().unwrap());
        assert_eq!(stream.peer_addr(), b_port(port));
        let payload: Vec<u8> = (0..1024 * 1024u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        let (mut rx, mut tx) = tokio::io::split(stream);
        let sent = payload.clone();
        let writer = tokio::spawn(async move {
            tx.write_all(&sent).await.unwrap();
            tx.shutdown().await.unwrap();
        });
        let mut echoed = Vec::new();
        timeout(WAIT, rx.read_to_end(&mut echoed))
            .await
            .unwrap()
            .unwrap();
        writer.await.unwrap();
        assert_eq!(echoed.len(), payload.len());
        assert!(echoed == payload, "the echo differs from what was sent");
        assert_eq!(server.await.unwrap(), payload.len() as u64);
    }

    #[tokio::test]
    async fn eof_after_shutdown_and_after_drop() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let client = timeout(WAIT, async {
            let (client, server) = tokio::join!(a.connect(b_port(port)), listener.accept());
            (client.unwrap(), server.unwrap())
        })
        .await
        .unwrap();
        let (mut client, mut server) = client;

        client.write_all(b"last words").await.unwrap();
        client.shutdown().await.unwrap();
        let mut got = Vec::new();
        timeout(WAIT, server.read_to_end(&mut got))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, b"last words");

        server.write_all(b"bye").await.unwrap();
        drop(server);
        let mut got = Vec::new();
        timeout(WAIT, client.read_to_end(&mut got))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, b"bye");
    }

    #[tokio::test]
    async fn unread_data_at_drop_resets_the_peer() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let (mut client, mut server) = timeout(WAIT, async {
            let (client, server) = tokio::join!(a.connect(b_port(port)), listener.accept());
            (client.unwrap(), server.unwrap())
        })
        .await
        .unwrap();

        // One write is one segment, so the second byte is in the server's
        // buffer when the first is read; dropping with it unread resets.
        client.write_all(b"ab").await.unwrap();
        let mut one = [0u8; 1];
        timeout(WAIT, server.read_exact(&mut one))
            .await
            .unwrap()
            .unwrap();
        drop(server);
        let mut rest = [0u8; 8];
        let err = timeout(WAIT, client.read(&mut rest))
            .await
            .unwrap()
            .expect_err("a reset reads as an error");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);

        // Writes after the reset find the transmit half closed.
        let err = client
            .write_all(b"more")
            .await
            .expect_err("writes after the peer is gone fail");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[tokio::test]
    async fn writes_after_the_peer_closed_break_the_pipe() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let (mut client, server) = timeout(WAIT, async {
            let (client, server) = tokio::join!(a.connect(b_port(port)), listener.accept());
            (client.unwrap(), server.unwrap())
        })
        .await
        .unwrap();

        drop(server);
        let mut buf = [0u8; 8];
        assert_eq!(
            timeout(WAIT, client.read(&mut buf)).await.unwrap().unwrap(),
            0
        );
        // The first write after the FIN is legal TCP: it is sent and the
        // closed peer answers with a reset, after which writes fail.
        let err = timeout(WAIT, async {
            loop {
                match client.write_all(b"x").await {
                    Ok(()) => tokio::time::sleep(Duration::from_millis(20)).await,
                    Err(e) => break e,
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[tokio::test]
    async fn connection_refused_when_nothing_listens() {
        let Pair { a, b: _b, .. } = pair().await;
        let err = timeout(WAIT, a.connect(b_port(9)))
            .await
            .unwrap()
            .expect_err("no listener on the port");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[tokio::test]
    async fn refuses_a_destination_outside_allowed_ips_without_sending() {
        let key = StaticSecret::random_from_rng(OsRng);
        let peer = PublicKey::from(&StaticSecret::random_from_rng(OsRng));
        let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let probe_at = probe.local_addr().unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let a =
            Tunnel::start_on(config(key, peer, A_ADDR, B_ADDR, probe_at), udp, probe_at).unwrap();

        let outside: SocketAddr = "10.9.9.9:80".parse().unwrap();
        let err = timeout(WAIT, a.connect(outside))
            .await
            .unwrap()
            .expect_err("outside the allowed IPs");
        assert_eq!(err.kind(), io::ErrorKind::NetworkUnreachable);
        tokio::time::sleep(2 * TICK).await;
        let mut buf = [0u8; 256];
        assert!(
            probe.try_recv_from(&mut buf).is_err(),
            "a refused connect must send nothing"
        );

        // The control: an allowed destination does reach the endpoint,
        // as the handshake initiation that precedes its SYN.
        let pending = tokio::spawn(async move { a.connect(b_port(80)).await });
        let (len, _) = timeout(WAIT, probe.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(len, 148, "a handshake initiation");
        assert_eq!(&buf[..4], &[1, 0, 0, 0]);
        pending.abort();
    }

    /// A cookie reply is sealed under a key anyone who saw the initiation
    /// can derive, so one forged from a third address must not move the
    /// endpoint; the core still takes the cookie, which is the control
    /// that the forgery was well formed.
    #[tokio::test]
    async fn a_forged_cookie_reply_does_not_move_the_endpoint() {
        use crate::noise::handshake::{b2s_hash, LABEL_COOKIE};
        use chacha20poly1305::aead::{Aead, KeyInit, Payload};
        use chacha20poly1305::{XChaCha20Poly1305, XNonce};

        let key = StaticSecret::random_from_rng(OsRng);
        let peer = PublicKey::from(&StaticSecret::random_from_rng(OsRng));
        let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let probe_at = probe.local_addr().unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let a_at = udp.local_addr().unwrap();
        let a =
            Tunnel::start_on(config(key, peer, A_ADDR, B_ADDR, probe_at), udp, probe_at).unwrap();

        // The initiation the probe receives carries the sender index and the
        // mac1 a forger on the path would see.
        let pending = tokio::spawn({
            let a = a.clone();
            async move { a.connect(b_port(80)).await }
        });
        let mut init = [0u8; 256];
        let (len, _) = timeout(WAIT, probe.recv_from(&mut init))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(len, 148, "a handshake initiation");
        let sender_idx = &init[4..8];
        let mac1 = &init[116..132];

        let cookie_key = b2s_hash(LABEL_COOKIE, peer.as_bytes());
        let mut nonce = [0u8; 24];
        OsRng.fill_bytes(&mut nonce);
        let sealed = XChaCha20Poly1305::new_from_slice(&cookie_key)
            .unwrap()
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &[0x5a; 16],
                    aad: mac1,
                },
            )
            .unwrap();
        let mut reply = Vec::with_capacity(64);
        reply.extend_from_slice(&[3, 0, 0, 0]);
        reply.extend_from_slice(sender_idx);
        reply.extend_from_slice(&nonce);
        reply.extend_from_slice(&sealed);
        assert_eq!(reply.len(), 64);

        let forger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        forger.send_to(&reply, a_at).await.unwrap();

        timeout(WAIT, async {
            while !a.inner.wire.lock().tunn.has_cookie() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the core takes a well-formed cookie reply");
        assert_eq!(
            a.status().endpoint,
            Some(probe_at),
            "a cookie reply authenticates nobody"
        );
        pending.abort();
    }

    #[tokio::test]
    async fn status_reports_the_handshake_and_the_bytes() {
        let Pair { a, b, a_at, b_at } = pair().await;
        let before = a.status();
        assert_eq!(before.handshake, HandshakeState::Never);
        assert_eq!((before.tx_bytes, before.rx_bytes), (0, 0));
        assert_eq!(before.endpoint, Some(b_at));

        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let (mut client, mut server) = timeout(WAIT, async {
            let (client, server) = tokio::join!(a.connect(b_port(port)), listener.accept());
            (client.unwrap(), server.unwrap())
        })
        .await
        .unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        timeout(WAIT, server.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        server.write_all(b"pong").await.unwrap();
        timeout(WAIT, client.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();

        let after = a.status();
        assert!(
            matches!(after.handshake, HandshakeState::Live(age) if age < WAIT),
            "{after:?}"
        );
        assert!(after.tx_bytes > 0 && after.rx_bytes > 0, "{after:?}");
        assert_eq!(after.endpoint, Some(b_at));
        let b_status = b.status();
        assert!(
            matches!(b_status.handshake, HandshakeState::Live(_)),
            "{b_status:?}"
        );
        assert_eq!(b_status.endpoint, Some(a_at));
    }

    #[tokio::test]
    async fn streams_fail_once_the_tunnel_is_dropped() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let port = listener.port();
        let (mut client, server) = timeout(WAIT, async {
            let (client, server) = tokio::join!(a.connect(b_port(port)), listener.accept());
            (client.unwrap(), server.unwrap())
        })
        .await
        .unwrap();

        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 8];
            client.read(&mut buf).await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(a);
        let err = timeout(WAIT, reader)
            .await
            .unwrap()
            .unwrap()
            .expect_err("a read on a closed tunnel fails");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        drop(server);
    }

    async fn round_trip(a: &Tunnel, listener: &mut Listener) {
        let port = listener.port();
        let (mut client, mut server) = timeout(WAIT, async {
            tokio::try_join!(a.connect(b_port(port)), listener.accept())
        })
        .await
        .unwrap()
        .unwrap();
        let mut buf = [0u8; 4];
        client.write_all(b"ping").await.unwrap();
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
    }

    async fn inject_receive_error(tunnel: &Tunnel, kind: io::ErrorKind) {
        RECEIVE_ERROR.set(Some((Arc::as_ptr(&tunnel.inner.shared) as usize, kind)));
        tunnel.inner.shared.kick();
        timeout(WAIT, async {
            while RECEIVE_ERROR.get().is_some() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the driver takes the injected error");
    }

    /// The peer seeing a new source address proves the socket was replaced
    /// and that the replacement carries the live session.
    async fn assert_recovers_from_receive_error(kind: io::ErrorKind) {
        let Pair { a, b, a_at, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        round_trip(&a, &mut listener).await;

        inject_receive_error(&a, kind).await;

        round_trip(&a, &mut listener).await;
        assert!(!a.inner.shared.stack.lock().closed);
        let moved = b.status().endpoint;
        assert!(
            moved.is_some() && moved != Some(a_at),
            "the peer still sees the old socket: {moved:?}"
        );
    }

    #[tokio::test]
    async fn receive_error_addr_not_available_keeps_the_tunnel() {
        assert_recovers_from_receive_error(io::ErrorKind::AddrNotAvailable).await;
    }

    #[tokio::test]
    async fn receive_error_network_down_keeps_the_tunnel() {
        assert_recovers_from_receive_error(io::ErrorKind::NetworkDown).await;
    }

    #[tokio::test]
    async fn is_closed_reports_a_stopped_driver() {
        let Pair { a, b: _b, .. } = pair().await;
        assert!(!a.is_closed());

        a.inner.abort.abort();
        timeout(WAIT, async {
            while !a.is_closed() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("an aborted driver reads as closed");

        let err = timeout(WAIT, a.connect(b_port(9)))
            .await
            .unwrap()
            .expect_err("a closed tunnel carries nothing");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
    }

    #[tokio::test]
    async fn persistent_receive_error_waits_a_tick_between_attempts() {
        let Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        round_trip(&a, &mut listener).await;

        let started = std::time::Instant::now();
        let mut failures = 0u32;
        while started.elapsed() < 4 * TICK {
            inject_receive_error(&a, io::ErrorKind::NetworkDown).await;
            failures += 1;
        }
        assert!(failures <= 6, "{failures} failures in four ticks");

        round_trip(&a, &mut listener).await;
    }

    #[tokio::test]
    async fn explicit_shutdown_closes_clones_and_releases_the_driver_socket() {
        let Pair { a, b, a_at, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let clone = a.clone();
        let (client, server) = timeout(WAIT, async {
            tokio::join!(a.connect(b_port(listener.port())), listener.accept())
        })
        .await
        .unwrap();
        let mut client = client.unwrap();
        let _server = server.unwrap();
        a.shut_down();
        // Both waits observe actual task completion; shutdown remains idempotent.
        clone.shut_down();
        timeout(WAIT, async { tokio::join!(a.stopped(), clone.stopped()) })
            .await
            .unwrap();
        let _released = UdpSocket::bind(a_at)
            .await
            .expect("retired driver released its UDP socket");
        assert!(a.inner.driver.lock().await.is_none());
        assert_eq!(
            clone
                .connect(b_port(listener.port()))
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert_eq!(
            client
                .write_all(b"after shutdown")
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionAborted
        );
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::*;
    use crate::clock;
    use crate::testing::{b_port, pair, RefreshPeer, WAIT};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::timeout;

    fn call(tunnel: &Tunnel) -> tokio::task::JoinHandle<io::Result<()>> {
        let tunnel = tunnel.clone();
        tokio::spawn(async move { tunnel.refresh().await })
    }

    async fn driver_tick(tunnel: &Tunnel) {
        let mut progress = tunnel.progress_rx();
        let first = progress.borrow_and_update().ticks;
        timeout(WAIT, async {
            while progress.borrow_and_update().ticks == first {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    async fn still_pending(tunnel: &Tunnel, call: &tokio::task::JoinHandle<io::Result<()>>) {
        driver_tick(tunnel).await;
        assert!(!call.is_finished(), "unrelated traffic completed refresh");
    }

    async fn exchange(a: &mut Stream, b: &mut Stream) {
        a.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        timeout(WAIT, b.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"ping");
        b.write_all(b"pong").await.unwrap();
        timeout(WAIT, a.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"pong");
    }

    #[tokio::test]
    async fn refresh_rebinds_and_preserves_a_live_stream() {
        let _offset = clock::test_offset_guard();
        let crate::testing::Pair { a, b, a_at, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let (mut client, mut server) = timeout(WAIT, async {
            tokio::try_join!(a.connect(b_port(listener.port())), listener.accept())
        })
        .await
        .unwrap()
        .unwrap();
        exchange(&mut client, &mut server).await;
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        timeout(WAIT, a.refresh()).await.unwrap().unwrap();
        assert_ne!(b.status().endpoint, Some(a_at));
        assert!(matches!(a.status().handshake, HandshakeState::Live(_)));
        exchange(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn refresh_requires_this_calls_authenticated_response() {
        let _offset = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let first = call(&peer.a);
        let (init1, from1) = peer.initiation().await;
        let reply1 = peer.response(&init1, from1);
        peer.deliver(&reply1, from1).await;
        timeout(WAIT, first).await.unwrap().unwrap().unwrap();
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        let second = call(&peer.a);
        let (init2, from2) = peer.initiation().await;
        assert_ne!(from1, from2);
        peer.deliver(&reply1, from2).await;
        let mut sealed = [0u8; 256];
        if let TunnResult::WriteToNetwork(packet) = peer.responder.encapsulate(&[], &mut sealed) {
            peer.deliver(packet, from2).await;
        }
        still_pending(&peer.a, &second).await;
        let reply2 = peer.response(&init2, from2);
        peer.deliver(&reply2, from2).await;
        timeout(WAIT, second).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn refresh_retry_obeys_floor_and_uses_a_new_index() {
        let _offset = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let refreshing = call(&peer.a);
        let (init1, from1) = peer.initiation().await;
        let reply1 = peer.response(&init1, from1);
        clock::advance(REKEY_TIMEOUT - Duration::from_millis(500));
        driver_tick(&peer.a).await;
        let mut buf = [0u8; 2048];
        while let Ok((len, _)) = peer.socket.try_recv_from(&mut buf) {
            assert!(
                len != 148 || buf[..4] != [1, 0, 0, 0],
                "initiation preceded floor: index={}, first={}, elapsed={:?}",
                u32::from_le_bytes(buf[4..8].try_into().unwrap()),
                u32::from_le_bytes(init1[4..8].try_into().unwrap()),
                peer.a.inner.wire.lock().tunn.time_since_last_handshake(),
            );
        }
        clock::advance(Duration::from_millis(900));
        let (init2, _from2) = peer.initiation().await;
        assert_ne!(&init1[4..8], &init2[4..8], "retry sender index must change");
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        let (init3, from3) = peer.initiation().await;
        assert_ne!(&init2[4..8], &init3[4..8]);
        // The core retains only current and previous initiation states.
        peer.deliver(&reply1, from3).await;
        still_pending(&peer.a, &refreshing).await;
        let reply3 = peer.response(&init3, from3);
        peer.deliver(&reply3, from3).await;
        timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn refresh_cancelled_active_and_queued_calls_do_not_block_next() {
        let _offset = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let first = call(&peer.a);
        let (init1, from1) = peer.initiation().await;
        let reply1 = peer.response(&init1, from1);
        let queued = call(&peer.a);
        tokio::task::yield_now().await;
        queued.abort();
        first.abort();
        let third = call(&peer.a);
        peer.deliver(&reply1, from1).await;
        let mut progress = peer.a.progress_rx();
        timeout(WAIT, async {
            while progress.borrow_and_update().refreshes_started < 2 {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        for _ in 0..18 {
            clock::advance(Duration::from_millis(300));
            driver_tick(&peer.a).await;
        }
        let (third_init, third_port) = peer.initiation().await;
        assert_ne!(&third_init[4..8], &init1[4..8]);
        let third_answer = peer.response(&third_init, third_port);
        peer.deliver(&third_answer, third_port).await;
        timeout(WAIT, third).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn refresh_serializes_two_live_calls() {
        let _offset = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let first = call(&peer.a);
        let (init1, from1) = peer.initiation().await;
        let second = call(&peer.a);
        still_pending(&peer.a, &second).await;
        let reply1 = peer.response(&init1, from1);
        peer.deliver(&reply1, from1).await;
        timeout(WAIT, first).await.unwrap().unwrap().unwrap();
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        let (init2, from2) = peer.initiation().await;
        assert_ne!(from1, from2);
        let reply2 = peer.response(&init2, from2);
        peer.deliver(&reply2, from2).await;
        timeout(WAIT, second).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn successful_initiation_send_sets_floor_for_next_refresh() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let first = call(&peer.a);
        let (init, from) = peer.initiation().await;
        let answer = peer.response(&init, from);
        peer.deliver(&answer, from).await;
        timeout(WAIT, first).await.unwrap().unwrap().unwrap();
        let second = call(&peer.a);
        driver_tick(&peer.a).await;
        let mut buf = [0u8; 2048];
        while let Ok((len, _)) = peer.socket.try_recv_from(&mut buf) {
            assert!(
                len != 148 || buf[..4] != [1, 0, 0, 0],
                "next refresh bypassed the send floor"
            );
        }
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        let (next, _) = peer.initiation().await;
        assert_ne!(&next[4..8], &init[4..8]);
        second.abort();
    }

    #[tokio::test]
    async fn refresh_driver_end_is_connection_aborted() {
        let peer = RefreshPeer::new().await;
        let active = call(&peer.a);
        let _ = peer.initiation().await;
        peer.a.shut_down();
        assert_eq!(
            timeout(WAIT, active)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert_eq!(
            peer.a.refresh().await.unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
    }

    #[tokio::test]
    async fn refresh_bind_failure_keeps_old_stream_and_can_retry() {
        let _offset = clock::test_offset_guard();
        let crate::testing::Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let (mut client, mut server) = timeout(WAIT, async {
            tokio::try_join!(a.connect(b_port(listener.port())), listener.accept())
        })
        .await
        .unwrap()
        .unwrap();
        exchange(&mut client, &mut server).await;
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        REFUSE_BIND.set(true);
        let failed = a.refresh().await;
        REFUSE_BIND.set(false);
        assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        exchange(&mut client, &mut server).await;
        timeout(WAIT, a.refresh()).await.unwrap().unwrap();
        exchange(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn refresh_second_family_bind_failure_keeps_both_old_sockets() {
        use crate::resolver::Lookup;
        use crate::x25519::{PublicKey, StaticSecret};
        let _offset = clock::test_offset_guard();
        let a_key = StaticSecret::random_from_rng(OsRng);
        let b_key = StaticSecret::random_from_rng(OsRng);
        let a_pub = PublicKey::from(&a_key);
        let b_pub = PublicKey::from(&b_key);
        let a_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let v6 = UdpSocket::bind("[::1]:0").await.unwrap();
        let a_at = a_udp.local_addr().unwrap();
        let b_at = b_udp.local_addr().unwrap();
        let mut config = crate::testing::config(a_key, b_pub, "10.7.0.1", "10.7.0.2", b_at);
        config.peer.endpoint.host = "peer.test".into();
        let answers = vec![b_at, v6.local_addr().unwrap()];
        let lookup: Lookup = Arc::new(move |_| {
            let answers = answers.clone();
            Box::pin(async move { Ok(answers) })
        });
        let resolver = Resolver::with_lookup(config.peer.endpoint.clone(), lookup);
        let mut sockets = Sockets::default();
        sockets.insert(a_udp).unwrap();
        let a = Tunnel::build(config, sockets, Some(b_at), resolver).unwrap();
        let b = Tunnel::start_on(
            crate::testing::config(b_key, a_pub, "10.7.0.2", "10.7.0.1", a_at),
            b_udp,
            a_at,
        )
        .unwrap();
        let mut listener = b.listen(0).unwrap();
        let (mut client, mut server) = timeout(WAIT, async {
            tokio::try_join!(a.connect(b_port(listener.port())), listener.accept())
        })
        .await
        .unwrap()
        .unwrap();
        exchange(&mut client, &mut server).await;
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        timeout(WAIT, a.refresh()).await.unwrap().unwrap();
        assert_eq!(b.status().endpoint.unwrap().ip(), a_at.ip());
        let endpoint_before_failure = b.status().endpoint;
        REFUSE_BIND_AFTER.set(Some(1));
        let failed = a.refresh().await;
        REFUSE_BIND_AFTER.set(None);
        assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        exchange(&mut client, &mut server).await;
        assert_eq!(
            b.status().endpoint,
            endpoint_before_failure,
            "failed preparation kept the original socket"
        );
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        timeout(WAIT, a.refresh()).await.unwrap().unwrap();
        exchange(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn refresh_escapes_a_silent_old_socket() {
        let _offset = clock::test_offset_guard();
        let crate::testing::Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let (mut client, mut server) = timeout(WAIT, async {
            tokio::try_join!(a.connect(b_port(listener.port())), listener.accept())
        })
        .await
        .unwrap()
        .unwrap();
        exchange(&mut client, &mut server).await;
        SILENT_SOCKET.set(Some((Arc::as_ptr(&a.inner.shared) as usize, 0)));
        client.write_all(b"move").await.unwrap();
        let mut buf = [0u8; 4];
        assert!(
            timeout(Duration::from_millis(50), server.read_exact(&mut buf))
                .await
                .is_err()
        );
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        let result = timeout(WAIT, a.refresh()).await.unwrap();
        SILENT_SOCKET.set(None);
        result.unwrap();
        timeout(WAIT, server.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"move");
        exchange(&mut client, &mut server).await;
    }

    #[tokio::test]
    async fn refresh_cookie_reply_is_not_success() {
        let _offset = clock::test_offset_guard();
        let mut peer = RefreshPeer::with_cookie_load(true).await;
        let refreshing = call(&peer.a);
        let (init1, from1) = peer.initiation().await;
        let cookie = peer.response(&init1, from1);
        assert_eq!(cookie.len(), 64);
        peer.deliver(&cookie, from1).await;
        still_pending(&peer.a, &refreshing).await;
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        let (init2, from2) = peer.initiation().await;
        let response = peer.response(&init2, from2);
        assert_eq!(response.len(), 92, "retry carries the cookie MAC");
        peer.deliver(&response, from2).await;
        timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn refresh_preserves_a_recent_timer_answer_before_socket_swap() {
        let _offset = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let connecting = {
            let a = peer.a.clone();
            tokio::spawn(async move { a.connect(b_port(80)).await })
        };
        let (initial, from) = peer.initiation().await;
        let answer = peer.response(&initial, from);
        peer.deliver(&answer, from).await;
        timeout(WAIT, async {
            while peer.a.progress_rx().borrow().initiator_handshakes < 1 {
                driver_tick(&peer.a).await;
            }
        })
        .await
        .unwrap();
        assert!(
            peer.a.progress_rx().borrow().initiator_handshakes >= 1,
            "initial session was not installed before the clock jump"
        );
        connecting.abort();
        clock::advance(Duration::from_secs(121));
        let (timer_init, timer_from) = peer.initiation().await;
        assert!(
            !peer.a.inner.wire.lock().tunn.is_expired(),
            "timer initiation followed core expiry"
        );
        let timer_answer = peer.response(&timer_init, timer_from);
        let refreshing = call(&peer.a);
        peer.deliver(&timer_answer, timer_from).await;
        still_pending(&peer.a, &refreshing).await;
        assert!(matches!(peer.a.status().handshake, HandshakeState::Live(_)));
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        let (own, new_port) = peer.initiation().await;
        assert_ne!(new_port, timer_from);
        assert_ne!(own[4..8], timer_init[4..8]);
        let answer = peer.response(&own, new_port);
        peer.deliver(&answer, new_port).await;
        timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn busy_tunnel_needs_an_answer_through_the_replacement_socket() {
        let _clock = clock::test_offset_guard();
        let crate::testing::Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let (mut client, mut server) = timeout(WAIT, async {
            tokio::try_join!(a.connect(b_port(listener.port())), listener.accept())
        })
        .await
        .unwrap()
        .unwrap();
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        driver_tick(&a).await;
        exchange(&mut client, &mut server).await;
        let before = a.progress_rx().borrow().initiator_handshakes;
        SILENT_SOCKET.set(Some((Arc::as_ptr(&a.inner.shared) as usize, 1)));
        let refreshing = call(&a);
        timeout(WAIT, async {
            let mut progress = a.progress_rx();
            while progress.borrow_and_update().refreshes_started == 0 {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        driver_tick(&a).await;
        assert!(
            !refreshing.is_finished(),
            "dead replacement path completed refresh"
        );
        assert_eq!(a.progress_rx().borrow().initiator_handshakes, before);
        SILENT_SOCKET.set(None);
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
        assert!(a.progress_rx().borrow().initiator_handshakes > before);
    }

    #[tokio::test]
    async fn an_answer_from_before_sleep_does_not_complete_refresh() {
        let _clock = clock::test_offset_guard();
        for freeze in [10, 60, 100] {
            let mut peer = RefreshPeer::new().await;
            let a = peer.a.clone();
            let dial = tokio::spawn(async move { a.connect(b_port(80)).await });
            let (first, old_port) = peer.initiation().await;
            let answer = peer.response(&first, old_port);
            driver_tick(&peer.a).await;
            clock::advance(Duration::from_secs(freeze));
            peer.deliver(&answer, old_port).await;
            timeout(WAIT, async {
                while peer.a.progress_rx().borrow().initiator_handshakes == 0 {
                    driver_tick(&peer.a).await;
                }
            })
            .await
            .unwrap();
            let refreshing = call(&peer.a);
            driver_tick(&peer.a).await;
            assert!(
                !refreshing.is_finished(),
                "pre-sleep answer completed refresh at {freeze}s"
            );
            let (own, new_port) = peer.initiation().await;
            assert_ne!(new_port, old_port);
            assert_ne!(own[4..8], first[4..8]);
            let answer = peer.response(&own, new_port);
            peer.deliver(&answer, new_port).await;
            timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
            dial.abort();
        }
    }

    #[tokio::test]
    async fn cancellation_during_the_old_socket_wait_keeps_the_old_port() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let a = peer.a.clone();
        let dial = tokio::spawn(async move { a.connect(b_port(80)).await });
        let (init, old_port) = peer.initiation().await;
        let answer = peer.response(&init, old_port);
        let refreshing = call(&peer.a);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let ticks_at_cancel = peer.a.progress_rx().borrow().ticks;
        refreshing.abort();
        let _ = refreshing.await;
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert!(
            peer.a.progress_rx().borrow().ticks > ticks_at_cancel,
            "cancelled wait held the driver until its deadline"
        );
        peer.deliver(&answer, old_port).await;
        let mut buf = [0u8; 2048];
        let source = timeout(WAIT, async {
            loop {
                let (len, from) = peer.socket.recv_from(&mut buf).await.unwrap();
                if len >= 32 && buf[..4] == [4, 0, 0, 0] {
                    break from;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(source, old_port, "cancelled refresh swapped the socket");
        driver_tick(&peer.a).await;
        clock::advance(Duration::from_secs(121));
        let (_, source) = peer.initiation().await;
        assert_eq!(
            source, old_port,
            "cancelled refresh changed the next send's port"
        );
        dial.abort();
    }

    #[tokio::test]
    async fn dial_then_refresh_after_a_gap_accepts_the_new_port_answer() {
        let _clock = clock::test_offset_guard();
        let mut refresh_first = false;
        for _ in 0..6 {
            let mut peer = RefreshPeer::new().await;
            driver_tick(&peer.a).await;
            let ticks_before = peer.a.progress_rx().borrow().ticks;
            clock::advance(Duration::from_secs(121));
            SILENT_SOCKET.set(Some((Arc::as_ptr(&peer.a.inner.shared) as usize, 0)));
            let a = peer.a.clone();
            let dial = tokio::spawn(async move { a.connect(b_port(80)).await });
            timeout(WAIT, async {
                while peer.a.progress_rx().borrow().initiations_sent == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            let started = std::time::Instant::now();
            let refreshing = call(&peer.a);
            let (copy, new_port) = peer.initiation().await;
            let ticks_at_entry = peer.a.progress_rx().borrow().refresh_entered_at_tick;
            assert!(
                (Duration::from_millis(800)..Duration::from_secs(3)).contains(&started.elapsed()),
                "new-port copy left after {:?}",
                started.elapsed()
            );
            refresh_first |= ticks_at_entry == Some(ticks_before);
            let answer = peer.response(&copy, new_port);
            peer.deliver(&answer, new_port).await;
            timeout(Duration::from_secs(2), refreshing)
                .await
                .expect("new-port answer did not complete refresh")
                .unwrap()
                .unwrap();
            SILENT_SOCKET.set(None);
            dial.abort();
            if refresh_first {
                break;
            }
        }
        assert!(refresh_first, "no dial-then-refresh-before-tick trial");
    }

    #[tokio::test]
    async fn refresh_after_clock_jump_keeps_its_new_session() {
        let _clock = clock::test_offset_guard();
        for jump in [6, 89, 91, 121, 185, 541] {
            for force_tick_before_answer in [false, true] {
                let mut peer = RefreshPeer::new().await;
                let initial = call(&peer.a);
                let (init, from) = peer.initiation().await;
                let answer = peer.response(&init, from);
                peer.deliver(&answer, from).await;
                timeout(WAIT, initial).await.unwrap().unwrap().unwrap();
                driver_tick(&peer.a).await;
                clock::advance(Duration::from_secs(jump));
                let refreshing = call(&peer.a);
                let (init, from) = peer.initiation().await;
                let answer = peer.response(&init, from);
                if force_tick_before_answer {
                    driver_tick(&peer.a).await;
                }
                peer.deliver(&answer, from).await;
                timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
                driver_tick(&peer.a).await;
                driver_tick(&peer.a).await;
                assert!(
                    !peer.a.inner.wire.lock().tunn.is_expired(),
                    "refresh expired at {jump}s"
                );
                assert!(
                    matches!(peer.a.status().handshake, HandshakeState::Live(age) if age < Duration::from_secs(5)),
                    "refresh has no fresh session at {jump}s"
                );
                clock::advance(REKEY_TIMEOUT + Duration::from_millis(250));
                driver_tick(&peer.a).await;
                let mut unexpected = [0u8; 2048];
                while let Ok((len, _)) = peer.socket.try_recv_from(&mut unexpected) {
                    assert!(
                        len != 148 || unexpected[..4] != [1, 0, 0, 0],
                        "needless retry after a successful refresh at {jump}s"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn dial_after_clock_jump_keeps_its_new_session() {
        let _clock = clock::test_offset_guard();
        for jump in [6, 89, 91, 121, 185, 541] {
            for tick_before_dial in [false, true] {
                let crate::testing::Pair { a, b, .. } = pair().await;
                let mut listener = b.listen(0).unwrap();
                driver_tick(&a).await;
                clock::advance(Duration::from_secs(jump));
                if tick_before_dial {
                    driver_tick(&a).await;
                }
                let (client, server) = timeout(WAIT, async {
                    tokio::try_join!(a.connect(b_port(listener.port())), listener.accept())
                })
                .await
                .unwrap()
                .unwrap();
                drop((client, server));
                driver_tick(&a).await;
                driver_tick(&a).await;
                assert!(
                    !a.inner.wire.lock().tunn.is_expired(),
                    "dial expired at {jump}s"
                );
                assert!(
                    matches!(a.status().handshake, HandshakeState::Live(age) if age < Duration::from_secs(5)),
                    "dial has no fresh session at {jump}s"
                );
            }
        }
    }

    #[tokio::test]
    async fn expired_core_dial_initiates_on_first_syn() {
        let _clock = clock::test_offset_guard();
        let crate::testing::Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        clock::advance(Duration::from_secs(541));
        driver_tick(&a).await;
        assert!(a.inner.wire.lock().tunn.is_expired());
        let before = a.progress_rx().borrow().initiations_sent;
        let connecting = {
            let a = a.clone();
            let port = listener.port();
            tokio::spawn(async move { a.connect(b_port(port)).await })
        };
        let mut progress = a.progress_rx();
        timeout(WAIT, async {
            while progress.borrow_and_update().syn_packets == 0 {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(
            a.progress_rx().borrow().initiations_sent > before,
            "the first SYN did not initiate after expiry"
        );
        let (client, server) = timeout(WAIT, async {
            tokio::try_join!(async { connecting.await.unwrap() }, listener.accept())
        })
        .await
        .unwrap()
        .unwrap();
        drop((client, server));
        assert!(!a.inner.wire.lock().tunn.is_expired());
    }

    #[tokio::test]
    async fn expired_core_dial_retries_one_lost_initiation_at_the_floor() {
        let _clock = clock::test_offset_guard();
        let crate::testing::Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        clock::advance(Duration::from_secs(541));
        driver_tick(&a).await;
        assert!(a.inner.wire.lock().tunn.is_expired());
        SEND_ERROR.set(Some((Arc::as_ptr(&a.inner.shared) as usize, 0)));
        let connecting = {
            let a = a.clone();
            let port = listener.port();
            tokio::spawn(async move { a.connect(b_port(port)).await })
        };
        timeout(WAIT, async {
            while !a.timer_state().handshake_in_progress {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        driver_tick(&a).await;
        assert!(!connecting.is_finished());
        SEND_ERROR.set(None);
        clock::advance(REKEY_TIMEOUT - Duration::from_millis(100));
        driver_tick(&a).await;
        assert!(
            !connecting.is_finished(),
            "retry preceded the initiation floor"
        );
        clock::advance(Duration::from_millis(434));
        let server = timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("retry delivers queued SYN")
            .unwrap();
        let client = timeout(Duration::from_secs(2), connecting)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop((client, server));
    }

    #[tokio::test]
    async fn expired_core_dial_without_endpoint_holds_syn_until_lookup_deadline() {
        use crate::resolver::{Lookup, RESOLVE_TIMEOUT};
        use crate::x25519::{PublicKey, StaticSecret};

        let _clock = clock::test_offset_guard();
        let key = StaticSecret::random_from_rng(OsRng);
        let peer = PublicKey::from(&StaticSecret::random_from_rng(OsRng));
        let mut config = crate::testing::config(
            key,
            peer,
            "10.7.0.1",
            "10.7.0.2",
            "127.0.0.1:1".parse().unwrap(),
        );
        config.peer.endpoint.host = "peer.test".into();
        let lookup: Lookup = Arc::new(|_| Box::pin(std::future::pending()));
        let resolver = Resolver::with_lookup(config.peer.endpoint.clone(), lookup);
        let a = Tunnel::build(config, Sockets::default(), None, resolver).unwrap();
        clock::advance(Duration::from_secs(541));
        driver_tick(&a).await;
        assert!(a.inner.wire.lock().tunn.is_expired());
        let started = std::time::Instant::now();
        let connecting = {
            let a = a.clone();
            tokio::spawn(async move { a.connect(b_port(80)).await })
        };
        timeout(WAIT, async {
            while a.inner.wire.lock().tunn.queued_packets() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(a.status().endpoint, None);
        assert!(!connecting.is_finished());
        let error = timeout(RESOLVE_TIMEOUT + Duration::from_secs(2), connecting)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= RESOLVE_TIMEOUT - Duration::from_secs(1));
        assert!(a.inner.wire.lock().tunn.queued_packets() > 0);
    }

    #[tokio::test]
    async fn cancelled_refresh_does_not_hold_a_dial_after_expiry() {
        let _clock = clock::test_offset_guard();
        let crate::testing::Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        timeout(WAIT, a.refresh()).await.unwrap().unwrap();
        clock::advance(REKEY_TIMEOUT + Duration::from_secs(1));
        SILENT_SOCKET.set(Some((Arc::as_ptr(&a.inner.shared) as usize, 2)));
        let refreshing = call(&a);
        let mut progress = a.progress_rx();
        timeout(WAIT, async {
            while progress.borrow_and_update().refreshes_started < 2 {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        driver_tick(&a).await;
        assert!(a.inner.wire.lock().tunn.initiator_attempt_in_progress());
        refreshing.abort();
        driver_tick(&a).await;
        clock::advance(Duration::from_secs(541));
        driver_tick(&a).await;
        SILENT_SOCKET.set(None);
        assert!(a.inner.wire.lock().tunn.is_expired());
        let (client, server) = timeout(Duration::from_secs(2), async {
            tokio::try_join!(a.connect(b_port(listener.port())), listener.accept())
        })
        .await
        .expect("cancelled refresh leaves dial immediately available")
        .unwrap();
        drop((client, server));
        assert_eq!(a.progress_rx().borrow().syn_packets, 1);
    }

    #[tokio::test]
    async fn cancelled_refresh_waiting_for_floor_still_sends_its_initiation() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let first = call(&peer.a);
        let (init, from) = peer.initiation().await;
        let answer = peer.response(&init, from);
        peer.deliver(&answer, from).await;
        timeout(WAIT, first).await.unwrap().unwrap().unwrap();
        let cancelled = call(&peer.a);
        let mut progress = peer.a.progress_rx();
        timeout(WAIT, async {
            while progress.borrow_and_update().refreshes_started < 2 {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        cancelled.abort();
        let _ = cancelled.await;
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        let (sent, _) = peer.initiation().await;
        assert_ne!(&sent[4..8], &init[4..8]);
    }

    #[tokio::test]
    async fn core_expiry_rearms_an_active_refresh() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let refreshing = call(&peer.a);
        let (old, _) = peer.initiation().await;
        clock::advance(Duration::from_secs(541));
        driver_tick(&peer.a).await;
        let (fresh, from) = peer.initiation().await;
        assert_ne!(&fresh[4..8], &old[4..8]);
        let answer = peer.response(&fresh, from);
        peer.deliver(&answer, from).await;
        timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn refresh_drops_a_deferred_initiation_from_the_old_socket() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let first = call(&peer.a);
        let (old, from) = peer.initiation().await;
        let answer = peer.response(&old, from);
        peer.deliver(&answer, from).await;
        timeout(WAIT, first).await.unwrap().unwrap().unwrap();
        peer.a
            .inner
            .defer_test_tx
            .send(DeferredInitiation {
                bytes: old.clone(),
                gap: REKEY_TIMEOUT,
                target: Some(peer.socket.local_addr().unwrap()),
            })
            .unwrap();
        driver_tick(&peer.a).await;
        let refreshing = call(&peer.a);
        let mut progress = peer.a.progress_rx();
        timeout(WAIT, async {
            while progress.borrow_and_update().refreshes_started < 2 {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        FORCE_TICK_ONCE.set(Some(Arc::as_ptr(&peer.a.inner.shared) as usize));
        driver_tick(&peer.a).await;
        let mut buf = [0u8; 2048];
        while let Ok((len, _)) = peer.socket.try_recv_from(&mut buf) {
            assert!(
                len != 148 || buf[..4] != [1, 0, 0, 0],
                "refresh sent a deferred initiation from the old socket"
            );
        }
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        let (fresh, _) = peer.initiation().await;
        assert_ne!(&fresh[4..8], &old[4..8]);
        assert!(FORCE_TICK_ONCE.get().is_none());
        refreshing.abort();
    }

    #[tokio::test]
    async fn failed_refresh_does_not_hold_a_dial_after_expiry() {
        let _clock = clock::test_offset_guard();
        let crate::testing::Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        REFUSE_BIND.set(true);
        let failed = a.refresh().await;
        REFUSE_BIND.set(false);
        assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        clock::advance(Duration::from_secs(541));
        driver_tick(&a).await;
        assert!(a.inner.wire.lock().tunn.is_expired());
        let (client, server) = timeout(Duration::from_secs(2), async {
            tokio::try_join!(a.connect(b_port(listener.port())), listener.accept())
        })
        .await
        .expect("failed refresh leaves dial immediately available")
        .unwrap();
        drop((client, server));
        assert_eq!(a.progress_rx().borrow().syn_packets, 1);
    }

    #[tokio::test]
    async fn deferred_initiation_does_not_send_bytes_from_an_expired_attempt() {
        let _clock = clock::test_offset_guard();
        for jump in [91, 121, 541] {
            let peer = RefreshPeer::new().await;
            let connecting = {
                let a = peer.a.clone();
                tokio::spawn(async move { a.connect(b_port(80)).await })
            };
            let (old, _) = peer.initiation().await;
            peer.a
                .inner
                .defer_test_tx
                .send(DeferredInitiation {
                    bytes: old.clone(),
                    gap: REKEY_TIMEOUT,
                    target: None,
                })
                .unwrap();
            clock::advance(Duration::from_secs(jump));
            peer.a.inner.shared.kick();
            driver_tick(&peer.a).await;
            let mut bytes = [0u8; 2048];
            while let Ok((len, _)) = peer.socket.try_recv_from(&mut bytes) {
                assert!(
                    len != old.len() || bytes[..len] != old[..],
                    "sent a deferred initiation from a {jump}s-old attempt"
                );
            }
            connecting.abort();
        }
    }

    #[tokio::test]
    async fn socket_buffered_answer_beats_the_first_overdue_tick() {
        let _clock = clock::test_offset_guard();
        let mut drain_errors_seen = 0;
        for trial in 0..16 {
            let mut peer = RefreshPeer::new().await;
            let connecting = {
                let a = peer.a.clone();
                tokio::spawn(async move { a.connect(b_port(80)).await })
            };
            let (init, from) = peer.initiation().await;
            let answer = peer.response(&init, from);
            driver_tick(&peer.a).await;
            clock::advance(Duration::from_secs(121));
            peer.socket.try_send_to(&answer, from).unwrap();
            DRAIN_ERROR_ONCE.set(Some(Arc::as_ptr(&peer.a.inner.shared) as usize));
            // Freeze the current-thread runtime with the answer buffered and its interval overdue.
            std::thread::sleep(2 * TICK);
            driver_tick(&peer.a).await;
            assert!(
                peer.a.progress_rx().borrow().initiator_handshakes >= 1,
                "buffered answer lost to the overdue tick on trial {trial}"
            );
            if DRAIN_ERROR_ONCE.get().is_none() {
                drain_errors_seen += 1;
            }
            DRAIN_ERROR_ONCE.set(None);
            connecting.abort();
        }
        assert!(drain_errors_seen > 0, "no trial drained past an error");
    }

    #[tokio::test]
    async fn ipv6_buffered_answer_is_drained_before_an_overdue_tick() {
        use crate::x25519::{PublicKey, StaticSecret};

        let _clock = clock::test_offset_guard();
        for trial in 0..16 {
            let a_key = StaticSecret::random_from_rng(OsRng);
            let b_key = StaticSecret::random_from_rng(OsRng);
            let a_pub = PublicKey::from(&a_key);
            let b_pub = PublicKey::from(&b_key);
            let peer_socket = UdpSocket::bind("[::1]:0").await.unwrap();
            let b_at = peer_socket.local_addr().unwrap();
            let a_udp = UdpSocket::bind("[::1]:0").await.unwrap();
            let a = Tunnel::start_on(
                crate::testing::config(a_key, b_pub, "10.7.0.1", "10.7.0.2", b_at),
                a_udp,
                b_at,
            )
            .unwrap();
            let mut responder = Tunn::new(b_key, a_pub, None, None, 0x123456, None);
            let refreshing = call(&a);
            let mut buf = [0u8; 2048];
            let (len, from) = timeout(WAIT, peer_socket.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(len, 148);
            let mut work = [0u8; 2048];
            let answer = match responder.decapsulate(Some(from.ip()), &buf[..len], &mut work) {
                TunnResult::WriteToNetwork(packet) => packet.to_vec(),
                other => panic!("IPv6 peer response: {other:?}"),
            };
            driver_tick(&a).await;
            clock::advance(Duration::from_secs(91));
            peer_socket.try_send_to(&answer, from).unwrap();
            std::thread::sleep(2 * TICK);
            driver_tick(&a).await;
            assert!(
                a.progress_rx().borrow().initiator_handshakes >= 1,
                "IPv6 answer did not beat the overdue tick on trial {trial}"
            );
            refreshing.abort();
        }
    }

    #[tokio::test]
    async fn pre_tick_drain_is_bounded_per_family() {
        let _clock = clock::test_offset_guard();
        let peer = RefreshPeer::new().await;
        let pending = call(&peer.a);
        let (_, from) = peer.initiation().await;
        pending.abort();
        driver_tick(&peer.a).await;
        DRAIN_COUNT.set(0);
        FORCE_TICK_ONCE.set(Some(Arc::as_ptr(&peer.a.inner.shared) as usize));
        let mut junk = [0x5au8; 64];
        junk[..4].copy_from_slice(&[4, 0, 0, 0]);
        for _ in 0..1000 {
            peer.socket.try_send_to(&junk, from).unwrap();
        }
        driver_tick(&peer.a).await;
        let drained = DRAIN_COUNT.get();
        assert!(
            (1..=RECEIVE_BURST / 2).contains(&drained),
            "pre-tick drain read {drained} datagrams from one family"
        );
        assert!(FORCE_TICK_ONCE.get().is_none());
    }

    #[tokio::test]
    async fn refresh_stays_pending_while_network_is_away_then_retries() {
        let _offset = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        SILENT_SOCKET.set(Some((Arc::as_ptr(&peer.a.inner.shared) as usize, 1)));
        let refreshing = call(&peer.a);
        let mut progress = peer.a.progress_rx();
        timeout(WAIT, async {
            while progress.borrow_and_update().refreshes_started < 1 {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        still_pending(&peer.a, &refreshing).await;
        SILENT_SOCKET.set(None);
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        let (init, from) = peer.initiation().await;
        let answer = peer.response(&init, from);
        peer.deliver(&answer, from).await;
        timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn refresh_cancel_without_endpoint_releases_the_queue() {
        use crate::resolver::Lookup;
        use crate::x25519::{PublicKey, StaticSecret};
        let key = StaticSecret::random_from_rng(OsRng);
        let peer = PublicKey::from(&StaticSecret::random_from_rng(OsRng));
        let mut config = crate::testing::config(
            key,
            peer,
            "10.7.0.1",
            "10.7.0.2",
            "127.0.0.1:1".parse().unwrap(),
        );
        config.peer.endpoint.host = "peer.test".into();
        let lookup: Lookup = Arc::new(|_| Box::pin(std::future::pending()));
        let resolver = Resolver::with_lookup(config.peer.endpoint.clone(), lookup);
        let a = Tunnel::build(config, Sockets::default(), None, resolver).unwrap();
        let first = call(&a);
        let mut progress = a.progress_rx();
        timeout(WAIT, async {
            while progress.borrow_and_update().refreshes_started < 1 {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        first.abort();
        let second = call(&a);
        timeout(WAIT, async {
            while progress.borrow_and_update().refreshes_started < 2 {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        a.shut_down();
        assert_eq!(
            timeout(WAIT, second)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionAborted
        );
    }

    #[tokio::test]
    async fn refresh_send_failure_is_retried_without_returning_an_error() {
        let _offset = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        SEND_ERROR.set(Some((Arc::as_ptr(&peer.a.inner.shared) as usize, 1)));
        let refreshing = call(&peer.a);
        let mut progress = peer.a.progress_rx();
        timeout(WAIT, async {
            while progress.borrow_and_update().refreshes_started < 1 {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        still_pending(&peer.a, &refreshing).await;
        SEND_ERROR.set(None);
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        let (init, from) = peer.initiation().await;
        let answer = peer.response(&init, from);
        peer.deliver(&answer, from).await;
        timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn failed_adopted_copy_is_retried_on_the_next_tick() {
        let _clock = clock::test_offset_guard();
        let peer = RefreshPeer::new().await;
        let connecting = {
            let a = peer.a.clone();
            tokio::spawn(async move { a.connect(b_port(80)).await })
        };
        let (old, old_from) = peer.initiation().await;
        SEND_ERROR.set(Some((Arc::as_ptr(&peer.a.inner.shared) as usize, 1)));
        let refreshing = call(&peer.a);
        let mut progress = peer.a.progress_rx();
        timeout(WAIT, async {
            while progress.borrow_and_update().refreshes_started < 1 {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        SEND_ERROR.set(None);
        let (copy, new_from) = timeout(Duration::from_secs(1), peer.initiation())
            .await
            .expect("failed adopted copy was not retried at the next tick");
        assert_eq!(copy, old);
        assert_ne!(new_from, old_from);
        refreshing.abort();
        connecting.abort();
    }

    #[tokio::test]
    async fn refresh_looks_up_a_recent_name_and_probes_new_ipv6_answer() {
        use crate::resolver::Lookup;
        use crate::x25519::{PublicKey, StaticSecret};
        use tokio::sync::{mpsc, oneshot};

        let _offset = clock::test_offset_guard();
        let a_key = StaticSecret::random_from_rng(OsRng);
        let b_key = StaticSecret::random_from_rng(OsRng);
        let a_pub = PublicKey::from(&a_key);
        let b_pub = PublicKey::from(&b_key);
        let old = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let new = UdpSocket::bind("[::1]:0").await.unwrap();
        let old_at = old.local_addr().unwrap();
        let new_at = new.local_addr().unwrap();
        let a_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut config = crate::testing::config(a_key, b_pub, "10.7.0.1", "10.7.0.2", old_at);
        config.peer.endpoint.host = "peer.test".into();
        let (queries, mut answers) = mpsc::unbounded_channel::<oneshot::Sender<Vec<SocketAddr>>>();
        let lookup: Lookup = Arc::new(move |_| {
            let (answer, result) = oneshot::channel();
            queries.send(answer).unwrap();
            Box::pin(async move { Ok(result.await.unwrap()) })
        });
        let resolver = Resolver::with_lookup(config.peer.endpoint.clone(), lookup);
        let mut sockets = Sockets::default();
        sockets.insert(a_udp).unwrap();
        let a = Tunnel::build(config, sockets, Some(old_at), resolver).unwrap();
        let mut resolution = a.inner.resolution.clone();
        answers.recv().await.unwrap().send(vec![old_at]).unwrap();
        timeout(WAIT, resolution.changed()).await.unwrap().unwrap();
        let refreshing = call(&a);
        let mut buf = [0u8; 2048];
        let (len, _) = timeout(WAIT, old.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(len, 148);
        // A normal retry cannot request this lookup until the five-second floor.
        let lookup = timeout(REKEY_TIMEOUT / 2, answers.recv())
            .await
            .unwrap()
            .unwrap();
        lookup.send(vec![new_at]).unwrap();
        let (len, from) = timeout(WAIT, new.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(len, 148, "refresh probes the IPv6 answer");
        let mut responder = Tunn::new(b_key, a_pub, None, None, 0x234567, None);
        let mut work = [0u8; 2048];
        let response = match responder.decapsulate(Some(from.ip()), &buf[..len], &mut work) {
            TunnResult::WriteToNetwork(packet) => packet.to_vec(),
            other => panic!("expected authenticated response, got {other:?}"),
        };
        new.send_to(&response, from).await.unwrap();
        timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
        assert_eq!(a.status().endpoint, Some(new_at));
    }
}

#[cfg(test)]
mod wake_log_tests {
    use super::*;
    use crate::clock;
    use crate::testing::{b_port, RefreshPeer, WAIT};
    use std::sync::Mutex as StdMutex;
    use tokio::time::timeout;
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    #[derive(Clone, Debug, Default)]
    struct WakeFields {
        target: Option<String>,
        operation: Option<String>,
        since_clock_ms: Option<u64>,
        since_interval_ms: Option<u64>,
        to_tick_clock_ms: Option<u64>,
        to_tick_interval_ms: Option<u64>,
        from_tick_clock_ms: Option<u64>,
        from_tick_interval_ms: Option<u64>,
    }

    impl Visit for WakeFields {
        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "operation" {
                self.operation = Some(value.to_string());
            }
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            match field.name() {
                "since_clock_ms" => self.since_clock_ms = Some(value),
                "since_interval_ms" => self.since_interval_ms = Some(value),
                "to_tick_clock_ms" => self.to_tick_clock_ms = Some(value),
                "to_tick_interval_ms" => self.to_tick_interval_ms = Some(value),
                "from_tick_clock_ms" => self.from_tick_clock_ms = Some(value),
                "from_tick_interval_ms" => self.from_tick_interval_ms = Some(value),
                _ => {}
            }
        }

        fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
    }

    struct Recorder(Arc<StdMutex<Vec<WakeFields>>>);

    impl Subscriber for Recorder {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, event: &Event<'_>) {
            let mut fields = WakeFields::default();
            event.record(&mut fields);
            if fields.operation.is_some() {
                fields.target = Some(event.metadata().target().to_owned());
                self.0.lock().unwrap().push(fields);
            }
        }
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    fn capture() -> (
        Arc<StdMutex<Vec<WakeFields>>>,
        tracing::subscriber::DefaultGuard,
        tracing::Dispatch,
    ) {
        let events = Arc::new(StdMutex::new(Vec::new()));
        let second = tracing::Dispatch::new(Recorder(Arc::new(StdMutex::new(Vec::new()))));
        let guard = tracing::subscriber::set_default(Recorder(events.clone()));
        (events, guard, second)
    }

    async fn driver_tick(tunnel: &Tunnel) {
        let mut progress = tunnel.progress_rx();
        let first = progress.borrow_and_update().ticks;
        timeout(WAIT, async {
            while progress.borrow_and_update().ticks == first {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    fn assert_pair(events: &Arc<StdMutex<Vec<WakeFields>>>, operation: &str) {
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2, "expected one wake pair: {events:?}");
        assert_eq!(events[0].target.as_deref(), Some("chan_wireguard::wake"));
        assert_eq!(events[0].operation.as_deref(), Some(operation));
        assert!(events[0].since_clock_ms.unwrap() >= 121_000);
        assert!(events[0].since_interval_ms.is_some());
        assert_eq!(events[1].target.as_deref(), Some("chan_wireguard::wake"));
        assert_eq!(events[1].operation.as_deref(), Some(operation));
        assert!(events[1].to_tick_clock_ms.is_some());
        assert!(events[1].to_tick_interval_ms.is_some());
    }

    #[tokio::test]
    async fn wake_gap_reports_refresh_and_dial_with_both_clocks() {
        let _clock = clock::test_offset_guard();
        for operation in ["refresh", "dial"] {
            let (events, _guard, _second) = capture();
            let peer = RefreshPeer::new().await;
            driver_tick(&peer.a).await;
            clock::advance(Duration::from_secs(121));
            let a = peer.a.clone();
            let pending = tokio::spawn(async move {
                if operation == "refresh" {
                    a.refresh().await.map(|_| ())
                } else {
                    a.connect(b_port(80)).await.map(|_| ())
                }
            });
            let _ = peer.initiation().await;
            driver_tick(&peer.a).await;
            assert_pair(&events, operation);
            pending.abort();
        }
    }

    #[tokio::test]
    async fn refresh_and_dial_log_only_after_a_measured_gap() {
        let _clock = clock::test_offset_guard();
        for operation in ["refresh", "dial"] {
            let (events, _guard, _second) = capture();
            let peer = RefreshPeer::new().await;
            let since_clock = Instant::now();
            let since_interval = std::time::Instant::now();
            driver_tick(&peer.a).await;
            let a = peer.a.clone();
            let pending = tokio::spawn(async move {
                if operation == "refresh" {
                    a.refresh().await.map(|_| ())
                } else {
                    a.connect(b_port(80)).await.map(|_| ())
                }
            });
            let _ = peer.initiation().await;
            driver_tick(&peer.a).await;
            let events = events.lock().unwrap();
            assert!(
                since_clock.elapsed() < Duration::from_secs(1)
                    && since_interval.elapsed() < Duration::from_secs(1),
                "the no-gap schedule took long enough to include a gap"
            );
            assert!(
                events.is_empty(),
                "wake logged without a measured gap: {events:?}"
            );
            pending.abort();
        }
    }

    /// Waiting for an old-port answer without a clock gap does not report a wake.
    #[tokio::test]
    async fn refresh_wait_does_not_report_a_wake() {
        let _clock = clock::test_offset_guard();
        let (events, _guard, _second) = capture();
        let peer = RefreshPeer::new().await;
        driver_tick(&peer.a).await;
        let a = peer.a.clone();
        let dial = tokio::spawn(async move { a.connect(b_port(80)).await });
        let (_, old_port) = peer.initiation().await;
        let a = peer.a.clone();
        let refresh = tokio::spawn(async move { a.refresh().await });
        let mut buf = [0u8; 2048];
        timeout(WAIT, async {
            loop {
                let (len, from) = peer.socket.recv_from(&mut buf).await.unwrap();
                if from != old_port && len == 148 && buf[..4] == [1, 0, 0, 0] {
                    break;
                }
            }
        })
        .await
        .unwrap();
        driver_tick(&peer.a).await;
        assert!(events.lock().unwrap().is_empty(), "wait reported a wake");
        refresh.abort();
        dial.abort();
    }

    /// The overdue tick runs before the refresh after a wake.
    #[tokio::test]
    async fn wake_is_reported_when_the_tick_runs_before_the_refresh() {
        let _clock = clock::test_offset_guard();
        let (events, _guard, _second) = capture();
        let peer = RefreshPeer::new().await;
        driver_tick(&peer.a).await;
        clock::advance(Duration::from_secs(121));
        driver_tick(&peer.a).await;
        let a = peer.a.clone();
        let pending = tokio::spawn(async move { a.refresh().await });
        let _ = peer.initiation().await;
        driver_tick(&peer.a).await;
        let seen = events.lock().unwrap().clone();
        pending.abort();
        assert_eq!(seen.len(), 2, "tick-first wake events: {seen:?}");
        assert_eq!(seen[0].operation.as_deref(), Some("tick"));
        assert!(seen[0].since_clock_ms.is_some_and(|gap| gap >= 121_000));
        assert_eq!(seen[1].operation.as_deref(), Some("refresh"));
        assert!(seen[1].from_tick_clock_ms.is_some());
        assert!(seen[1].from_tick_interval_ms.is_some());
    }

    /// A dial and refresh before the first wake tick still produce one pair.
    #[tokio::test]
    async fn dial_then_refresh_pairs_the_wake_before_its_first_tick() {
        let _clock = clock::test_offset_guard();
        let (events, _guard, _second) = capture();
        let peer = RefreshPeer::new().await;
        driver_tick(&peer.a).await;
        let ticks_before = peer.a.progress_rx().borrow().ticks;
        clock::advance(Duration::from_secs(121));
        let a = peer.a.clone();
        let dial = tokio::spawn(async move { a.connect(b_port(80)).await });
        let (_, old_port) = peer.initiation().await;
        let a = peer.a.clone();
        let refresh = tokio::spawn(async move { a.refresh().await });
        let (_, new_port) = timeout(Duration::from_secs(3), async {
            loop {
                let initiation = peer.initiation().await;
                if initiation.1 != old_port {
                    break initiation;
                }
            }
        })
        .await
        .expect("refresh sent no copy from the new socket");
        assert_ne!(new_port, old_port);
        assert_eq!(
            peer.a.progress_rx().borrow().refresh_entered_at_tick,
            Some(ticks_before),
            "the refresh did not enter before the first wake tick"
        );
        driver_tick(&peer.a).await;
        driver_tick(&peer.a).await;
        assert_pair(&events, "dial");
        refresh.abort();
        dial.abort();
    }

    /// A protocol clock jump during the wait is reported when it ends.
    #[tokio::test]
    async fn sleep_during_refresh_wait_reports_the_new_gap() {
        let _clock = clock::test_offset_guard();
        for jump in [3u64, 30, 100] {
            let (events, _guard, _second) = capture();
            let peer = RefreshPeer::new().await;
            driver_tick(&peer.a).await;
            let a = peer.a.clone();
            let dial = tokio::spawn(async move { a.connect(b_port(80)).await });
            let (_, old_port) = peer.initiation().await;
            let a = peer.a.clone();
            let refresh = tokio::spawn(async move { a.refresh().await });
            timeout(WAIT, async {
                while peer
                    .a
                    .progress_rx()
                    .borrow()
                    .refresh_entered_at_tick
                    .is_none()
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("refresh did not enter its wait");
            let before = events.lock().unwrap().len();
            clock::advance(Duration::from_secs(jump));
            let (_, new_port) = timeout(Duration::from_secs(3), async {
                loop {
                    let initiation = peer.initiation().await;
                    if initiation.1 != old_port {
                        break initiation;
                    }
                }
            })
            .await
            .expect("refresh sent no initiation after the wait");
            assert_ne!(new_port, old_port);
            driver_tick(&peer.a).await;
            driver_tick(&peer.a).await;
            let lines = events.lock().unwrap();
            assert!(
                lines[before..].iter().any(|event| {
                    event.operation.as_deref() == Some("refresh")
                        && event.since_clock_ms.is_some_and(|ms| ms >= jump * 1000)
                }),
                "no first-work line for a {jump}s gap during the wait: {lines:?}"
            );
            refresh.abort();
            dial.abort();
        }
    }

    /// A late cancellation resets the wait's measurement without a fake wake.
    #[tokio::test]
    async fn cancellation_late_in_refresh_wait_reports_no_wake() {
        let _clock = clock::test_offset_guard();
        for cancel_ms in [300u64, 900] {
            let (events, _guard, _second) = capture();
            let peer = RefreshPeer::new().await;
            driver_tick(&peer.a).await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let ticks_before = peer.a.progress_rx().borrow().ticks;
            let a = peer.a.clone();
            let dial = tokio::spawn(async move { a.connect(b_port(80)).await });
            let _ = peer.initiation().await;
            let a = peer.a.clone();
            let refresh = tokio::spawn(async move { a.refresh().await });
            tokio::time::sleep(Duration::from_millis(cancel_ms)).await;
            assert_eq!(peer.a.progress_rx().borrow().ticks, ticks_before);
            refresh.abort();
            assert!(refresh.await.unwrap_err().is_cancelled());
            driver_tick(&peer.a).await;
            driver_tick(&peer.a).await;
            let lines = events.lock().unwrap();
            assert!(
                lines.is_empty(),
                "cancelled wait reported a wake: {lines:?}"
            );
            assert_eq!(peer.a.progress_rx().borrow().refreshes_started, 0);
            dial.abort();
        }
    }

    #[tokio::test]
    async fn dial_burst_emits_one_wake_pair() {
        let _clock = clock::test_offset_guard();
        let (events, _guard, _second) = capture();
        let peer = RefreshPeer::new().await;
        driver_tick(&peer.a).await;
        clock::advance(Duration::from_secs(121));
        let mut pending = Vec::new();
        for port in [80, 81, 82] {
            let a = peer.a.clone();
            pending.push(tokio::spawn(async move { a.connect(b_port(port)).await }));
        }
        let _ = peer.initiation().await;
        driver_tick(&peer.a).await;
        assert!(peer.a.progress_rx().borrow().syn_packets >= 3);
        assert_pair(&events, "dial");
        for task in pending {
            task.abort();
        }
    }
}

// Driver regression schedules.
#[cfg(test)]
mod refresh_regression_tests {
    use super::*;
    use crate::clock;
    use crate::testing::{b_port, pair, RefreshPeer, WAIT};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::timeout;

    fn call(tunnel: &Tunnel) -> tokio::task::JoinHandle<io::Result<()>> {
        let tunnel = tunnel.clone();
        tokio::spawn(async move { tunnel.refresh().await })
    }

    async fn driver_tick(tunnel: &Tunnel) {
        let mut progress = tunnel.progress_rx();
        let first = progress.borrow_and_update().ticks;
        timeout(WAIT, async {
            while progress.borrow_and_update().ticks == first {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    async fn exchange(a: &mut Stream, b: &mut Stream) {
        a.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        timeout(WAIT, b.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        b.write_all(b"pong").await.unwrap();
        timeout(WAIT, a.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
    }

    fn is_initiation(datagram: &[u8]) -> bool {
        datagram.len() == 148 && datagram[..4] == [1, 0, 0, 0]
    }

    /// One driver tick, then every initiation that reached the peer socket.
    /// The awaited receive lets the runtime poll the socket, which a bare
    /// `try_recv_from` after an earlier empty read does not.
    async fn initiations_after_tick(peer: &RefreshPeer) -> Vec<(Vec<u8>, SocketAddr)> {
        driver_tick(&peer.a).await;
        let mut found = Vec::new();
        let mut buf = [0u8; 2048];
        while let Ok(Ok((len, from))) =
            timeout(Duration::from_millis(20), peer.socket.recv_from(&mut buf)).await
        {
            if is_initiation(&buf[..len]) {
                found.push((buf[..len].to_vec(), from));
            }
        }
        found
    }

    async fn first_handshake(peer: &RefreshPeer) {
        timeout(WAIT, async {
            while peer.a.progress_rx().borrow().initiator_handshakes < 1 {
                driver_tick(&peer.a).await;
            }
        })
        .await
        .unwrap();
    }

    async fn refresh_started(tunnel: &Tunnel, count: u64) {
        let mut progress = tunnel.progress_rx();
        timeout(WAIT, async {
            while progress.borrow_and_update().refreshes_started < count {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    /// An answer sent before a tick gap cannot complete the call, even
    /// when the core still accepts it against the previous initiation.
    #[tokio::test]
    async fn previous_answer_after_a_gap_waits_for_a_new_attempt() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let refreshing = call(&peer.a);
        let (init1, from1) = peer.initiation().await;
        let answer1 = peer.response(&init1, from1);
        clock::advance(Duration::from_secs(88));
        let (init2, _) = peer.initiation().await;
        assert_ne!(&init1[4..8], &init2[4..8], "the retry kept its index");
        assert!(!refreshing.is_finished());
        assert!(!peer.a.inner.wire.lock().tunn.is_expired());
        clock::advance(Duration::from_millis(2200));
        peer.deliver(&answer1, from1).await;
        driver_tick(&peer.a).await;
        assert!(
            !refreshing.is_finished(),
            "a pre-gap answer completed the call"
        );
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        let (init3, from3) = peer.initiation().await;
        assert_ne!(&init3[4..8], &init1[4..8]);
        let answer3 = peer.response(&init3, from3);
        peer.deliver(&answer3, from3).await;
        let result = timeout(WAIT, refreshing).await.unwrap().unwrap();
        driver_tick(&peer.a).await;
        let after = peer.a.status().handshake;
        let expired = peer.a.inner.wire.lock().tunn.is_expired();

        assert!(
            result.is_ok() && matches!(after, HandshakeState::Live(_)) && !expired,
            "previous-answer: result={result:?}; next tick status={after:?} core_expired={expired}"
        );
    }

    /// The call's initiation is lost and the peer's own initiation crosses
    /// it. The call must still retry its own initiation from 5 s on.
    #[tokio::test]
    async fn refresh_retries_after_a_peer_initiation_displaced_its_own() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let refreshing = call(&peer.a);
        let (init1, from1) = peer.initiation().await;
        let mut work = [0u8; 2048];
        let peer_init = match peer.responder.format_handshake_initiation(&mut work, false) {
            TunnResult::WriteToNetwork(packet) => packet.to_vec(),
            other => panic!("peer initiation: {other:?}"),
        };
        peer.deliver(&peer_init, from1).await;
        let mut buf = [0u8; 2048];
        let response = timeout(WAIT, async {
            loop {
                let (len, _) = peer.socket.recv_from(&mut buf).await.unwrap();
                if len == 92 && buf[..4] == [2, 0, 0, 0] {
                    return buf[..len].to_vec();
                }
            }
        })
        .await
        .expect("the tunnel answers the peer's initiation");
        let keepalive = match peer
            .responder
            .decapsulate(Some(from1.ip()), &response, &mut work)
        {
            TunnResult::WriteToNetwork(packet) => packet.to_vec(),
            other => panic!("peer handshake completion: {other:?}"),
        };
        peer.deliver(&keepalive, from1).await;
        driver_tick(&peer.a).await;
        driver_tick(&peer.a).await;
        let status_after_peer = peer.a.status().handshake;
        let finished_on_peer_handshake = refreshing.is_finished();
        let crossed = Instant::now();
        let mut retry = None;
        while crossed.elapsed() < Duration::from_secs(60) && retry.is_none() {
            clock::advance(Duration::from_secs(2));
            retry = initiations_after_tick(&peer).await.into_iter().next();
        }
        let waited = crossed.elapsed();
        let status = peer.a.status().handshake;
        let finished = refreshing.is_finished();
        let retried = retry.as_ref().map(|(bytes, _)| bytes[4..8] != init1[4..8]);
        refreshing.abort();

        assert!(
            retried == Some(true),
            "crossing: after the peer's handshake status={status_after_peer:?} call_finished={finished_on_peer_handshake}; no retry of the call's initiation in {waited:?}; status={status:?} call_finished={finished}"
        );
    }

    #[tokio::test]
    async fn cancelled_displaced_refresh_releases_the_next_call_before_the_floor() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let first = call(&peer.a);
        let (_, old_port) = peer.initiation().await;
        driver_tick(&peer.a).await;
        let mut work = [0u8; 2048];
        let peer_init = match peer.responder.format_handshake_initiation(&mut work, false) {
            TunnResult::WriteToNetwork(packet) => packet.to_vec(),
            other => panic!("peer initiation: {other:?}"),
        };
        peer.deliver(&peer_init, old_port).await;
        let mut buf = [0u8; 2048];
        timeout(WAIT, async {
            loop {
                let (len, _) = peer.socket.recv_from(&mut buf).await.unwrap();
                if len == 92 && buf[..4] == [2, 0, 0, 0] {
                    break;
                }
            }
        })
        .await
        .expect("peer initiation was not handled before cancellation");
        assert!(!peer
            .a
            .inner
            .wire
            .lock()
            .tunn
            .initiator_attempt_in_progress());
        driver_tick(&peer.a).await;
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        driver_tick(&peer.a).await;
        let asked = std::time::Instant::now();
        let second = call(&peer.a);
        refresh_started(&peer.a, 2).await;
        assert!(
            asked.elapsed() < Duration::from_secs(2),
            "cancelled call held the queue until the initiation floor"
        );
        assert!(
            peer.a.progress_rx().borrow().initiations_sent < 2,
            "the next call waited for a new initiation"
        );
        second.abort();
    }

    /// A deferred initiation whose attempt a dial retired before the first
    /// tick after a jump must not be sent later.
    #[tokio::test]
    async fn deferred_bytes_of_a_retired_attempt_are_not_sent_after_a_dial_first_wake() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let first_dial = {
            let a = peer.a.clone();
            tokio::spawn(async move { a.connect(b_port(80)).await })
        };
        let (old, _) = peer.initiation().await;
        driver_tick(&peer.a).await;
        peer.a
            .inner
            .defer_test_tx
            .send(DeferredInitiation {
                bytes: old.clone(),
                gap: REKEY_TIMEOUT,
                target: None,
            })
            .unwrap();
        let ticks_before = peer.a.progress_rx().borrow().ticks;
        clock::advance(Duration::from_secs(91));
        let second_dial = {
            let a = peer.a.clone();
            tokio::spawn(async move { a.connect(b_port(81)).await })
        };
        let (new, from) = peer.initiation().await;
        let dial_first = peer.a.progress_rx().borrow().ticks == ticks_before;
        assert_ne!(old, new, "the dial after the jump started no new attempt");
        let answer = peer.response(&new, from);
        peer.deliver(&answer, from).await;
        first_handshake(&peer).await;
        let mut seen_old = false;
        let mut others = 0;
        for _ in 0..3 {
            clock::advance(Duration::from_secs(2));
            for (bytes, _) in initiations_after_tick(&peer).await {
                if bytes == old {
                    seen_old = true;
                } else {
                    others += 1;
                }
            }
        }
        first_dial.abort();
        second_dial.abort();

        assert!(
            !seen_old,
            "deferred: the held initiation of the retired attempt was sent after the new handshake completed (dial handled before a tick={dial_first}, other initiations={others})"
        );
    }

    /// A tick-first wake initiates through the replacement socket within the
    /// one-second old-port wait plus a tick's scheduling margin.
    #[tokio::test]
    async fn refresh_after_the_first_wake_tick_initiates_after_the_bounded_wait() {
        let _clock = clock::test_offset_guard();
        let mut report = Vec::new();
        let mut slow = 0;
        for jump in [121u64, 200] {
            let mut peer = RefreshPeer::new().await;
            let dial = {
                let a = peer.a.clone();
                tokio::spawn(async move { a.connect(b_port(80)).await })
            };
            let (init, from) = peer.initiation().await;
            let answer = peer.response(&init, from);
            peer.deliver(&answer, from).await;
            first_handshake(&peer).await;
            driver_tick(&peer.a).await;
            clock::advance(Duration::from_secs(jump));
            let (timer_init, timer_from) = peer.initiation().await;
            assert_eq!(timer_from, from, "the timer initiation left another socket");
            assert_ne!(&timer_init[4..8], &init[4..8]);
            let asked = Instant::now();
            let refreshing = call(&peer.a);
            refresh_started(&peer.a, 1).await;
            let mut own = None;
            while asked.elapsed() < Duration::from_secs(12) && own.is_none() {
                own = initiations_after_tick(&peer)
                    .await
                    .into_iter()
                    .find(|(_, source)| *source != from);
                if own.is_none() {
                    clock::advance(Duration::from_millis(250));
                }
            }
            let waited = asked.elapsed();
            if own.is_none() || waited > Duration::from_millis(1250) {
                slow += 1;
            }
            report.push(format!(
                "jump {jump}s: refresh initiation {} {waited:?} of protocol time after the call",
                if own.is_some() { "left" } else { "absent" }
            ));
            refreshing.abort();
            dial.abort();
        }
        let report = report.join("; ");

        assert_eq!(slow, 0, "tick-first wake: {report}");
    }

    /// A failed local send is retried within one second once the path recovers.
    #[tokio::test]
    async fn refresh_initiation_after_a_local_send_error_leaves_within_a_second() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        SEND_ERROR.set(Some((Arc::as_ptr(&peer.a.inner.shared) as usize, 1)));
        let refreshing = call(&peer.a);
        refresh_started(&peer.a, 1).await;
        driver_tick(&peer.a).await;
        clock::advance(Duration::from_secs(4));
        SEND_ERROR.set(None);
        let asked = Instant::now();
        let mut seen = None;
        while asked.elapsed() < Duration::from_secs(12) && seen.is_none() {
            seen = initiations_after_tick(&peer).await.into_iter().next();
            if seen.is_none() {
                clock::advance(Duration::from_millis(250));
            }
        }
        let waited = asked.elapsed();
        let (init, from) = seen.as_ref().expect("initiation after send error");
        let answer = peer.response(init, *from);
        peer.deliver(&answer, *from).await;
        timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
        let age = peer.a.status().handshake;

        assert!(
            seen.is_some()
                && waited <= Duration::from_secs(1)
                && matches!(age, HandshakeState::Live(age) if age < Duration::from_secs(1)),
            "send-error: next initiation {} after {waited:?} of protocol time; session {age:?}",
            if seen.is_some() { "left" } else { "absent" }
        );
    }

    /// Peer data reaches the replacement socket while refresh waits for the floor.
    #[tokio::test]
    async fn peer_data_arrives_while_a_refresh_waits_for_the_floor() {
        let _clock = clock::test_offset_guard();
        let crate::testing::Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let (mut client, mut server) = timeout(WAIT, async {
            tokio::try_join!(a.connect(b_port(listener.port())), listener.accept())
        })
        .await
        .unwrap()
        .unwrap();
        exchange(&mut client, &mut server).await;
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        timeout(WAIT, a.refresh()).await.unwrap().unwrap();
        exchange(&mut client, &mut server).await;
        // Let the last acknowledgement leave through the first replacement socket.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let old_peer_endpoint = b.status().endpoint;
        let second = call(&a);
        refresh_started(&a, 2).await;
        let mut buf = [0u8; 4];
        let started = std::time::Instant::now();
        let arrived = timeout(Duration::from_millis(900), async {
            while b.status().endpoint == old_peer_endpoint {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            server.write_all(b"data").await.unwrap();
            client.read_exact(&mut buf).await.unwrap();
        })
        .await
        .is_ok();
        let dark_for = started.elapsed();
        let pending = !second.is_finished();
        second.abort();

        assert!(
            arrived && pending,
            "floor-wait: peer data did not arrive in {dark_for:?} while the refresh waited for the floor (refresh pending={pending})"
        );
    }

    /// Junk datagrams do not stall ticks or a pending refresh.
    #[tokio::test]
    async fn junk_flood_keeps_ticks_and_refresh_alive() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let first = call(&peer.a);
        let (init, from) = peer.initiation().await;
        let answer = peer.response(&init, from);
        peer.deliver(&answer, from).await;
        timeout(WAIT, first).await.unwrap().unwrap().unwrap();
        let flood = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = Arc::new(Mutex::new(from));
        let stop = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicU64::new(0));
        let mut junk = vec![0x5au8; 1200];
        junk[..4].copy_from_slice(&[4, 0, 0, 0]);
        junk[4..8].copy_from_slice(&init[4..8]);
        let flooding = {
            let (target, stop, sent) = (target.clone(), stop.clone(), sent.clone());
            tokio::spawn(async move {
                let mut counter = 1u64 << 40;
                while !stop.load(Ordering::Relaxed) {
                    let to = *target.lock();
                    for _ in 0..64 {
                        counter += 1;
                        junk[8..16].copy_from_slice(&counter.to_le_bytes());
                        if flood.try_send_to(&junk, to).is_ok() {
                            sent.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    tokio::task::yield_now().await;
                }
            })
        };
        let ticks_before = peer.a.progress_rx().borrow().ticks;
        let started = std::time::Instant::now();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let window = started.elapsed();
        let ticks = peer.a.progress_rx().borrow().ticks - ticks_before;
        let sent_in_window = sent.load(Ordering::Relaxed);
        clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
        let second = call(&peer.a);
        let (init2, from2) = peer.initiation().await;
        *target.lock() = from2;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let answer2 = peer.response(&init2, from2);
        let asked = std::time::Instant::now();
        // The kernel drops datagrams at a full receive buffer, the answer included: repeat it.
        let mut deliveries = 0;
        while !second.is_finished() && deliveries < 300 {
            peer.deliver(&answer2, from2).await;
            deliveries += 1;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let refreshed = timeout(WAIT, second)
            .await
            .map(|joined| joined.map(|result| result.is_ok()));
        let refresh_took = asked.elapsed();
        stop.store(true, Ordering::Relaxed);
        let _ = flooding.await;
        let live = matches!(peer.a.status().handshake, HandshakeState::Live(_));

        assert!(
            ticks >= 5 && matches!(refreshed, Ok(Ok(true))) && live,
            "flood: {sent_in_window} junk datagrams in {window:?}, ticks={ticks}; refresh under flood={refreshed:?} in {refresh_took:?}; live={live}"
        );
    }

    /// An answer made before a long driver gap cannot complete the call.
    /// A later answer on the replacement path proves the call can complete.
    #[tokio::test]
    async fn answer_from_before_a_gap_waits_for_a_fresh_initiation() {
        let _clock = clock::test_offset_guard();
        for freeze in [0u64, 100, 200] {
            let mut peer = RefreshPeer::new().await;
            let first = call(&peer.a);
            let (init, from) = peer.initiation().await;
            let answer = peer.response(&init, from);
            peer.deliver(&answer, from).await;
            timeout(WAIT, first).await.unwrap().unwrap().unwrap();
            clock::advance(REKEY_TIMEOUT + Duration::from_millis(334));
            let mut second = call(&peer.a);
            let (init2, from2) = peer.initiation().await;
            let answer2 = peer.response(&init2, from2);
            clock::advance(Duration::from_secs(freeze));
            peer.deliver(&answer2, from2).await;
            let completed = timeout(Duration::from_secs(3), &mut second).await;
            if freeze == 0 {
                completed
                    .expect("a current answer completes the refresh")
                    .unwrap()
                    .unwrap();
            } else {
                assert!(
                    completed.is_err(),
                    "an answer from before the gap completed the refresh"
                );
                let (fresh, source) = timeout(WAIT, peer.initiation()).await.unwrap();
                assert_ne!(&fresh[4..8], &init2[4..8]);
                let fresh_answer = peer.response(&fresh, source);
                peer.deliver(&fresh_answer, source).await;
                timeout(WAIT, second)
                    .await
                    .expect("a fresh answer completes the refresh")
                    .unwrap()
                    .unwrap();
            }
        }
    }

    /// A stream writing into a dark path starts a new handshake within
    /// twenty seconds, with one byte every five seconds and TCP retransmitting.
    #[tokio::test]
    async fn writes_into_a_dark_path_start_a_handshake_within_twenty_seconds() {
        let _clock = clock::test_offset_guard();
        let crate::testing::Pair { a, b, .. } = pair().await;
        let mut listener = b.listen(0).unwrap();
        let (mut client, mut server) = timeout(WAIT, async {
            tokio::try_join!(a.connect(b_port(listener.port())), listener.accept())
        })
        .await
        .unwrap()
        .unwrap();
        exchange(&mut client, &mut server).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        driver_tick(&a).await;
        assert!(!a.timer_state().handshake_in_progress);
        // The peer goes away without a word: no reset, no keepalive, no answer.
        b.shut_down();
        let dark = Instant::now();
        let mut writes = 0;
        let mut asked_after = None;
        while dark.elapsed() < Duration::from_secs(200) && asked_after.is_none() {
            let sealed_before = a.status().tx_bytes;
            client.write_all(b"x").await.unwrap();
            writes += 1;
            timeout(WAIT, async {
                while a.status().tx_bytes == sealed_before {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            for _ in 0..5 {
                clock::advance(Duration::from_secs(1));
                driver_tick(&a).await;
                if a.timer_state().handshake_in_progress {
                    asked_after = Some(dark.elapsed());
                    break;
                }
            }
        }
        drop(server);

        assert!(
            asked_after.is_some_and(|after| after <= Duration::from_secs(20)),
            "dark-path: new handshake asked after {asked_after:?} of protocol time, {writes} one-byte writes 5 s apart"
        );
    }

    struct LossLines(Arc<std::sync::Mutex<Vec<String>>>);

    struct MessageOf(String);

    impl tracing::field::Visit for MessageOf {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    impl tracing::Subscriber for LossLines {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut message = MessageOf(String::new());
            event.record(&mut message);
            if message.0.starts_with("WireGuard session") {
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("{} {}", event.metadata().level(), message.0));
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// design.md: "the driver warns once per loss". Three orders after a
    /// 541 s gap: the tick first, a datagram first, a dial first.
    #[tokio::test]
    async fn session_loss_is_warned_whatever_applies_the_expiry_first() {
        let _clock = clock::test_offset_guard();
        let mut report = Vec::new();
        let mut missing = 0;
        for order in ["tick-first", "datagram-first", "dial-first"] {
            let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
            let _second =
                tracing::Dispatch::new(LossLines(Arc::new(std::sync::Mutex::new(Vec::new()))));
            let _guard = tracing::subscriber::set_default(LossLines(lines.clone()));
            let mut peer = RefreshPeer::new().await;
            let first = call(&peer.a);
            let (init, from) = peer.initiation().await;
            let answer = peer.response(&init, from);
            peer.deliver(&answer, from).await;
            timeout(WAIT, first).await.unwrap().unwrap().unwrap();
            driver_tick(&peer.a).await;
            lines.lock().unwrap().clear();
            clock::advance(Duration::from_secs(541));
            let mut dial = None;
            match order {
                "datagram-first" => {
                    let mut junk = [0x5au8; 64];
                    junk[..4].copy_from_slice(&[4, 0, 0, 0]);
                    peer.deliver(&junk, from).await;
                }
                "dial-first" => {
                    let a = peer.a.clone();
                    dial = Some(tokio::spawn(async move { a.connect(b_port(80)).await }));
                    let _ = peer.initiation().await;
                }
                _ => {}
            }
            driver_tick(&peer.a).await;
            driver_tick(&peer.a).await;
            let seen = lines.lock().unwrap().clone();
            let expired = peer.a.inner.wire.lock().tunn.is_expired();
            let status = peer.a.status().handshake;
            if !seen
                .iter()
                .any(|line| line.contains("WireGuard session lost"))
            {
                missing += 1;
            }
            report.push(format!(
                "{order}: lines={seen:?} core_expired={expired} status={status:?}"
            ));
            if let Some(dial) = dial {
                dial.abort();
            }
        }
        let report = report.join("; ");

        assert_eq!(missing, 0, "loss-warning: {report}");
    }
}

#[cfg(test)]
mod refresh_edge_tests {
    use super::*;
    use crate::clock;
    use crate::testing::{b_port, RefreshPeer, WAIT};
    use tokio::time::timeout;

    fn call(tunnel: &Tunnel) -> tokio::task::JoinHandle<io::Result<()>> {
        let tunnel = tunnel.clone();
        tokio::spawn(async move { tunnel.refresh().await })
    }

    async fn driver_tick(tunnel: &Tunnel) {
        let mut progress = tunnel.progress_rx();
        let first = progress.borrow_and_update().ticks;
        timeout(WAIT, async {
            while progress.borrow_and_update().ticks == first {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    fn is_initiation(datagram: &[u8]) -> bool {
        datagram.len() == 148 && datagram[..4] == [1, 0, 0, 0]
    }

    /// One driver tick, then every initiation that reached the peer socket.
    async fn initiations_after_tick(peer: &RefreshPeer) -> Vec<(Vec<u8>, SocketAddr)> {
        driver_tick(&peer.a).await;
        let mut found = Vec::new();
        let mut buf = [0u8; 2048];
        while let Ok(Ok((len, from))) =
            timeout(Duration::from_millis(20), peer.socket.recv_from(&mut buf)).await
        {
            if is_initiation(&buf[..len]) {
                found.push((buf[..len].to_vec(), from));
            }
        }
        found
    }

    /// The peer's answer, with its limiter reset first: the bare `Tunn`
    /// of `RefreshPeer` is never ticked, so its handshake count only grows.
    fn answer_of(peer: &mut RefreshPeer, initiation: &[u8], from: SocketAddr) -> Vec<u8> {
        let mut work = [0u8; 2048];
        let _ = peer.responder.update_timers(&mut work);
        let answer = peer.response(initiation, from);
        assert_eq!(answer.len(), 92, "the peer answered with something else");
        answer
    }

    #[test]
    fn answer_matches_its_own_fresh_index() {
        let _clock = clock::test_offset_guard();
        let old = Instant::now();
        clock::advance(REKEY_TIMEOUT + Duration::from_secs(1));
        let gap = Instant::now();
        let (reply, _) = tokio::sync::oneshot::channel();
        let refresh = ActiveRefresh {
            reply,
            initiation_indexes: VecDeque::from([(1, old), (2, gap)]),
            needs_initiation: false,
        };
        assert!(!refresh.answered(1, Some(gap)));
        assert!(refresh.answered(2, Some(gap)));
        assert!(!refresh.answered(3, Some(gap)));
    }

    #[test]
    fn one_tick_gap_is_dated_once_across_driver_events() {
        let _clock = clock::test_offset_guard();
        let last_tick = Instant::now();
        clock::advance(Duration::from_secs(121));
        let first_gap = Instant::now();
        assert!(gap_date_due(None, last_tick, first_gap));
        clock::advance(Duration::from_secs(1));
        assert!(!gap_date_due(Some(first_gap), last_tick, Instant::now()));
    }

    /// An answer already queued on the old port is read before the swap.
    #[tokio::test]
    async fn buffered_old_port_answer_installs_a_session_before_swap() {
        use crate::testing::{config, A_ADDR, B_ADDR};
        use crate::x25519::{PublicKey, StaticSecret};

        let _clock = clock::test_offset_guard();
        for trial in 0..3 {
            let a_key = StaticSecret::random_from_rng(OsRng);
            let b_key = StaticSecret::random_from_rng(OsRng);
            let a_pub = PublicKey::from(&a_key);
            let b_pub = PublicKey::from(&b_key);
            let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let b_at = socket.local_addr().unwrap();
            let a_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let kernel: std::net::UdpSocket =
                socket2::SockRef::from(&a_udp).try_clone().unwrap().into();
            kernel.set_nonblocking(true).unwrap();
            let a =
                Tunnel::start_on(config(a_key, b_pub, A_ADDR, B_ADDR, b_at), a_udp, b_at).unwrap();
            let mut peer = RefreshPeer {
                a,
                socket,
                responder: Tunn::new(b_key, a_pub, None, None, 0x123456, None),
            };
            let dial = {
                let a = peer.a.clone();
                tokio::spawn(async move { a.connect(b_port(80)).await })
            };
            let (first, old_port) = peer.initiation().await;
            let answer = answer_of(&mut peer, &first, old_port);
            driver_tick(&peer.a).await;
            clock::advance(Duration::from_millis(1200));
            driver_tick(&peer.a).await;
            peer.socket.try_send_to(&answer, old_port).unwrap();
            assert_eq!(kernel.local_addr().unwrap(), old_port);
            // Keep the driver parked until refresh can be queued with the answer buffered.
            let mut bytes = [0u8; 2048];
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            let (len, from) = loop {
                match kernel.peek_from(&mut bytes) {
                    Ok(packet) => break packet,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "trial {trial}: answer did not reach the old kernel socket"
                        );
                        std::thread::yield_now();
                    }
                    Err(error) => panic!("trial {trial}: kernel peek failed: {error}"),
                }
            };
            assert_eq!(from, b_at);
            assert_eq!(&bytes[..len], answer.as_slice());
            drop(kernel);
            let (reply, wait) = oneshot::channel();
            peer.a
                .inner
                .refresh_tx
                .send(RefreshRequest { reply })
                .unwrap();
            let mut refresh = tokio::spawn(async move { wait.await.unwrap() });
            let mut progress = peer.a.progress_rx();
            timeout(WAIT, async {
                while progress.borrow_and_update().refreshes_started == 0 {
                    progress.changed().await.unwrap();
                }
            })
            .await
            .unwrap();
            assert!(
                peer.a.progress_rx().borrow().initiator_handshakes >= 1,
                "trial {trial}: the buffered answer was discarded by the swap"
            );
            assert!(
                matches!(peer.a.status().handshake, HandshakeState::Live(_)),
                "trial {trial}: no live session from the buffered answer"
            );
            assert!(
                timeout(Duration::from_millis(100), &mut refresh)
                    .await
                    .is_err(),
                "trial {trial}: the old-port answer completed the call"
            );
            refresh.abort();
            dial.abort();
        }
    }

    #[tokio::test]
    async fn buffered_old_port_answer_with_kernel_queue_and_stale_readiness() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let dial = {
            let a = peer.a.clone();
            tokio::spawn(async move { a.connect(b_port(80)).await })
        };
        let (first, old_port) = peer.initiation().await;
        let answer = answer_of(&mut peer, &first, old_port);
        driver_tick(&peer.a).await;
        clock::advance(Duration::from_millis(1200));
        driver_tick(&peer.a).await;

        let sender: std::net::UdpSocket = socket2::SockRef::from(&peer.socket)
            .try_clone()
            .unwrap()
            .into();
        let peer_address = sender.local_addr().unwrap();
        let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observation = observed.clone();
        BEFORE_REFRESH_DRAIN.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some((
                Arc::as_ptr(&peer.a.inner.shared) as usize,
                Box::new(move |driver| {
                    let socket = driver.sockets.get(true).unwrap();
                    assert_eq!(socket.local_addr().unwrap(), old_port);
                    let kernel: std::net::UdpSocket =
                        socket2::SockRef::from(socket).try_clone().unwrap().into();
                    let mut bytes = [0u8; 2048];
                    assert_eq!(
                        kernel.peek_from(&mut bytes).unwrap_err().kind(),
                        io::ErrorKind::WouldBlock,
                        "the old socket must initially be empty"
                    );
                    assert_eq!(
                        socket.try_recv_from(&mut bytes).unwrap_err().kind(),
                        io::ErrorKind::WouldBlock
                    );
                    assert_eq!(sender.send_to(&answer, old_port).unwrap(), answer.len());
                    let deadline = std::time::Instant::now() + Duration::from_secs(1);
                    let (len, from) = loop {
                        match kernel.peek_from(&mut bytes) {
                            Ok(packet) => break packet,
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                assert!(
                                    std::time::Instant::now() < deadline,
                                    "answer did not reach the old kernel socket"
                                );
                                std::thread::yield_now();
                            }
                            Err(error) => panic!("kernel peek failed: {error}"),
                        }
                    };
                    assert_eq!(from, peer_address);
                    assert_eq!(&bytes[..len], answer.as_slice());
                    assert_eq!(
                        socket.try_recv_from(&mut bytes).unwrap_err().kind(),
                        io::ErrorKind::WouldBlock,
                        "Tokio readiness must remain stale while the answer is queued"
                    );
                    let (len, from) = kernel.peek_from(&mut bytes).unwrap();
                    assert_eq!(from, peer_address);
                    assert_eq!(&bytes[..len], answer.as_slice());
                    observation.store(true, std::sync::atomic::Ordering::Relaxed);
                }),
            ));
        });
        let mut refresh = call(&peer.a);
        let mut progress = peer.a.progress_rx();
        timeout(WAIT, async {
            while progress.borrow_and_update().refreshes_started == 0 {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let handshakes = peer.a.progress_rx().borrow().initiator_handshakes;
        let live = matches!(peer.a.status().handshake, HandshakeState::Live(_));
        let refresh_pending = timeout(Duration::from_millis(100), &mut refresh)
            .await
            .is_err();
        refresh.abort();
        dial.abort();
        let _ = refresh.await;
        let _ = dial.await;
        assert!(observed.load(std::sync::atomic::Ordering::Relaxed));
        BEFORE_REFRESH_DRAIN.with(|slot| assert!(slot.borrow().is_none()));
        assert!(
            handshakes >= 1 && live,
            "the exact kernel-queued answer was lost before the old socket swap: handshakes={handshakes}, live={live}"
        );
        assert!(refresh_pending, "the old-port answer completed the refresh");
    }

    /// The first tick must not redate a gap after the call's initiation.
    #[tokio::test]
    async fn initiation_after_gap_before_first_tick_stays_fresh() {
        use crate::resolver::Lookup;
        use crate::x25519::{PublicKey, StaticSecret};

        let _clock = clock::test_offset_guard();
        for with_dial in [false, true] {
            let a_key = StaticSecret::random_from_rng(OsRng);
            let b_key = StaticSecret::random_from_rng(OsRng);
            let a_pub = PublicKey::from(&a_key);
            let b_pub = PublicKey::from(&b_key);
            let peer_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let peer_at = peer_socket.local_addr().unwrap();
            let a_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let mut config = crate::testing::config(a_key, b_pub, "10.7.0.1", "10.7.0.2", peer_at);
            config.peer.endpoint.host = "peer.test".into();
            let (queries, mut answers) =
                mpsc::unbounded_channel::<oneshot::Sender<Vec<SocketAddr>>>();
            let lookup: Lookup = Arc::new(move |_| {
                let (answer, result) = oneshot::channel();
                queries.send(answer).unwrap();
                Box::pin(async move { Ok(result.await.unwrap()) })
            });
            let resolver = Resolver::with_lookup(config.peer.endpoint.clone(), lookup);
            let mut sockets = Sockets::default();
            sockets.insert(a_udp).unwrap();
            let a = Tunnel::build(config, sockets, None, resolver).unwrap();
            let pending_lookup = timeout(WAIT, answers.recv()).await.unwrap().unwrap();
            let mut responder = Tunn::new(b_key, a_pub, None, None, 0x345678, None);
            let mut refreshing = call(&a);
            let mut progress = a.progress_rx();
            timeout(WAIT, async {
                while progress.borrow_and_update().refreshes_started == 0 {
                    progress.changed().await.unwrap();
                }
            })
            .await
            .unwrap();
            driver_tick(&a).await;
            let ticks_before = a.progress_rx().borrow().ticks;
            clock::advance(Duration::from_secs(121));
            pending_lookup.send(vec![peer_at]).unwrap();
            let mut buf = [0u8; 2048];
            let (len, from) = timeout(WAIT, peer_socket.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let initiation = buf[..len].to_vec();
            let dial = with_dial.then(|| {
                let a = a.clone();
                tokio::spawn(async move { a.connect(b_port(80)).await })
            });
            if with_dial {
                timeout(WAIT, async {
                    while a.progress_rx().borrow().syn_packets == 0 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            }
            assert_eq!(
                a.progress_rx().borrow().ticks,
                ticks_before,
                "the first tick ran before the initiation and dial"
            );
            let mut work = [0u8; 2048];
            let answer = match responder.decapsulate(Some(from.ip()), &initiation, &mut work) {
                TunnResult::WriteToNetwork(packet) => packet.to_vec(),
                other => panic!("peer response: {other:?}"),
            };
            driver_tick(&a).await;
            peer_socket.send_to(&answer, from).await.unwrap();
            timeout(Duration::from_millis(700), &mut refreshing)
                .await
                .expect("fresh answer stayed pending")
                .unwrap()
                .unwrap();
            assert!(matches!(a.status().handshake, HandshakeState::Live(_)));
            if let Some(dial) = dial {
                dial.abort();
            }
        }
    }

    /// The old-socket second starts at the initiation's send, not the call.
    #[tokio::test]
    async fn refresh_half_a_second_after_send_waits_only_the_remaining_half() {
        let _clock = clock::test_offset_guard();
        let peer = RefreshPeer::new().await;
        let dial = {
            let a = peer.a.clone();
            tokio::spawn(async move { a.connect(b_port(80)).await })
        };
        let (first, old_port) = peer.initiation().await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let asked = std::time::Instant::now();
        let refreshing = call(&peer.a);
        let (copy, new_port) = timeout(Duration::from_secs(2), async {
            loop {
                let initiation = peer.initiation().await;
                if initiation.1 != old_port {
                    break initiation;
                }
            }
        })
        .await
        .expect("refresh sent no copy");
        assert_eq!(copy[4..8], first[4..8]);
        assert_ne!(new_port, old_port);
        assert!(
            asked.elapsed() < Duration::from_millis(750),
            "wait restarted its second at the call: {:?}",
            asked.elapsed()
        );
        refreshing.abort();
        dial.abort();
    }

    #[test]
    fn sending_another_index_preserves_a_deferred_retry() {
        let mut held = Some(DeferredInitiation {
            bytes: vec![1, 0, 0, 0, 2, 0, 0, 0],
            gap: REKEY_TIMEOUT,
            target: None,
        });
        DeferredInitiation::retire_on_matching_send(&mut held, &[1, 0, 0, 0, 1, 0, 0, 0]);
        assert!(held.is_some(), "another index retired the deferred retry");
        DeferredInitiation::retire_on_matching_send(&mut held, &[1, 0, 0, 0, 2, 0, 0, 0]);
        assert!(held.is_none(), "the matching send kept the deferred retry");
    }

    #[tokio::test]
    async fn deferred_copy_reuses_its_gap_on_reoffer() {
        let _clock = clock::test_offset_guard();
        let peer = RefreshPeer::new().await;
        let refreshing = call(&peer.a);
        let (first, _) = peer.initiation().await;
        let before = peer.a.progress_rx().borrow().initiations_sent;
        peer.a
            .inner
            .defer_test_tx
            .send(DeferredInitiation {
                bytes: first,
                gap: Duration::ZERO,
                target: None,
            })
            .unwrap();
        peer.a.inner.shared.kick();
        driver_tick(&peer.a).await;
        driver_tick(&peer.a).await;
        assert_eq!(
            peer.a.progress_rx().borrow().initiations_sent,
            before + 1,
            "reoffer delayed a copy whose deferred gap was already satisfied"
        );
        refreshing.abort();
    }

    #[tokio::test]
    async fn response_freshness_uses_the_five_second_gap_boundary() {
        let _clock = clock::test_offset_guard();
        for (gap, completes) in [(3, true), (6, false)] {
            let mut peer = RefreshPeer::new().await;
            let mut refreshing = call(&peer.a);
            let (init, from) = peer.initiation().await;
            let answer = answer_of(&mut peer, &init, from);
            driver_tick(&peer.a).await;
            clock::advance(Duration::from_secs(gap));
            peer.deliver(&answer, from).await;
            let done = timeout(Duration::from_millis(700), &mut refreshing)
                .await
                .is_ok();
            assert_eq!(done, completes, "answer at {gap}s completed={done}");
            if !done {
                assert!(matches!(peer.a.status().handshake, HandshakeState::Live(_)));
                refreshing.abort();
            }
        }
    }

    #[tokio::test]
    async fn receive_failure_drains_the_other_socket_before_its_tick() {
        use crate::x25519::{PublicKey, StaticSecret};

        let key = StaticSecret::random_from_rng(OsRng);
        let peer = PublicKey::from(&StaticSecret::random_from_rng(OsRng));
        let inbound = UdpSocket::bind("[::1]:0").await.unwrap();
        let endpoint = UdpSocket::bind("[::1]:0").await.unwrap();
        let to = inbound.local_addr().unwrap();
        let tunnel = Tunnel::start_on(
            crate::testing::config(
                key,
                peer,
                "10.7.0.1",
                "10.7.0.2",
                endpoint.local_addr().unwrap(),
            ),
            inbound,
            endpoint.local_addr().unwrap(),
        )
        .unwrap();
        driver_tick(&tunnel).await;
        DRAIN_COUNT.set(0);
        RECEIVE_ERROR.set(Some((
            Arc::as_ptr(&tunnel.inner.shared) as usize,
            io::ErrorKind::Other,
        )));
        tunnel.inner.shared.kick();
        timeout(Duration::from_millis(150), async {
            while RECEIVE_ERROR.get().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("receive failure was not selected");
        endpoint.send_to(&[0x5a; 64], to).await.unwrap();
        driver_tick(&tunnel).await;
        assert!(
            DRAIN_COUNT.get() > 0,
            "the remaining socket was not drained"
        );
    }

    #[tokio::test]
    async fn a_wake_tick_dates_the_freshness_gap() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let mut refreshing = call(&peer.a);
        let (old, old_port) = peer.initiation().await;
        let old_answer = answer_of(&mut peer, &old, old_port);
        driver_tick(&peer.a).await;
        clock::advance(REKEY_TIMEOUT + Duration::from_secs(1));
        driver_tick(&peer.a).await;
        peer.deliver(&old_answer, old_port).await;
        assert!(timeout(Duration::from_millis(300), &mut refreshing)
            .await
            .is_err());
        let (fresh, source) = timeout(WAIT, peer.initiation()).await.unwrap();
        assert_ne!(&fresh[4..8], &old[4..8]);
        let fresh_answer = answer_of(&mut peer, &fresh, source);
        peer.deliver(&fresh_answer, source).await;
        timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_newer_deferred_index_prevents_adoption_of_the_old_one() {
        let _clock = clock::test_offset_guard();
        let peer = RefreshPeer::new().await;
        let dial = {
            let tunnel = peer.a.clone();
            tokio::spawn(async move { tunnel.connect(b_port(80)).await })
        };
        let (old, _) = peer.initiation().await;
        let newer = {
            let mut work = [0u8; 2048];
            let mut wire = peer.a.inner.wire.lock();
            match wire.tunn.format_handshake_initiation(&mut work, true) {
                TunnResult::WriteToNetwork(bytes) => bytes.to_vec(),
                other => panic!("newer initiation: {other:?}"),
            }
        };
        assert_ne!(&old[4..8], &newer[4..8]);
        peer.a
            .inner
            .defer_test_tx
            .send(DeferredInitiation {
                bytes: newer,
                gap: REKEY_TIMEOUT,
                target: None,
            })
            .unwrap();
        driver_tick(&peer.a).await;
        let sent_before = peer.a.progress_rx().borrow().initiations_sent;
        let refreshing = call(&peer.a);
        let mut progress = peer.a.progress_rx();
        timeout(WAIT, async {
            while progress.borrow_and_update().refreshes_started < 1 {
                progress.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            peer.a.progress_rx().borrow().initiations_sent,
            sent_before,
            "the old index was adopted despite a newer deferred initiation"
        );
        let mut buf = [0u8; 2048];
        if let Ok(Ok((len, _))) =
            timeout(Duration::from_millis(300), peer.socket.recv_from(&mut buf)).await
        {
            assert!(
                len != 148 || buf[4..8] != old[4..8],
                "the old index was adopted"
            );
        }
        refreshing.abort();
        dial.abort();
    }

    /// The call's initiation is answered before a freeze and the answer
    /// waits. After the wake the refresh's own lookup ends first, with a
    /// second address. A copy of the same initiation does not make the old
    /// answer fresh enough to complete the call.
    #[tokio::test]
    async fn copy_to_a_second_answer_does_not_make_a_pre_freeze_answer_fresh() {
        use crate::resolver::Lookup;
        use crate::x25519::{PublicKey, StaticSecret};
        use tokio::sync::{mpsc, oneshot};

        let _clock = clock::test_offset_guard();
        let mut report = Vec::new();
        let mut bad = 0;
        for freeze in [0u64, 100, 200] {
            let a_key = StaticSecret::random_from_rng(OsRng);
            let b_key = StaticSecret::random_from_rng(OsRng);
            let a_pub = PublicKey::from(&a_key);
            let b_pub = PublicKey::from(&b_key);
            let old = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let new = UdpSocket::bind("[::1]:0").await.unwrap();
            let old_at = old.local_addr().unwrap();
            let new_at = new.local_addr().unwrap();
            let a_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let mut config = crate::testing::config(a_key, b_pub, "10.7.0.1", "10.7.0.2", old_at);
            config.peer.endpoint.host = "peer.test".into();
            let (queries, mut answers) =
                mpsc::unbounded_channel::<oneshot::Sender<Vec<SocketAddr>>>();
            let lookup: Lookup = Arc::new(move |_| {
                let (answer, result) = oneshot::channel();
                queries.send(answer).unwrap();
                Box::pin(async move { Ok(result.await.unwrap()) })
            });
            let resolver = Resolver::with_lookup(config.peer.endpoint.clone(), lookup);
            let mut sockets = Sockets::default();
            sockets.insert(a_udp).unwrap();
            let a = Tunnel::build(config, sockets, Some(old_at), resolver).unwrap();
            let mut resolution = a.inner.resolution.clone();
            answers.recv().await.unwrap().send(vec![old_at]).unwrap();
            timeout(WAIT, resolution.changed()).await.unwrap().unwrap();
            let mut responder = Tunn::new(b_key, a_pub, None, None, 0x234567, None);
            let mut refreshing = call(&a);
            let mut buf = [0u8; 2048];
            let (len, from1) = timeout(WAIT, old.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(len, 148);
            let init1 = buf[..len].to_vec();
            let pending_lookup = timeout(WAIT, answers.recv()).await.unwrap().unwrap();
            let mut work = [0u8; 2048];
            let answer1 = match responder.decapsulate(Some(from1.ip()), &init1, &mut work) {
                TunnResult::WriteToNetwork(packet) => packet.to_vec(),
                other => panic!("peer response: {other:?}"),
            };
            driver_tick(&a).await;
            assert!(!refreshing.is_finished());
            let ticks_before = a.progress_rx().borrow().ticks;
            clock::advance(Duration::from_secs(freeze));
            pending_lookup.send(vec![old_at, new_at]).unwrap();
            let (len, _) = timeout(WAIT, new.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let same_index = len == 148 && buf[4..8] == init1[4..8];
            old.send_to(&answer1, from1).await.unwrap();
            let outcome = match timeout(Duration::from_secs(1), &mut refreshing).await {
                Ok(joined) => format!("{:?}", joined.unwrap()),
                Err(_) => {
                    refreshing.abort();
                    "pending".to_string()
                }
            };
            let ticks_between = a.progress_rx().borrow().ticks - ticks_before;
            let at_answer = a.status().handshake;
            driver_tick(&a).await;
            driver_tick(&a).await;
            let after = a.status().handshake;
            if freeze > 0 && outcome == "Ok(())" {
                bad += 1;
            }
            report.push(format!(
                "freeze {freeze}s: copy of the same index to the second address={same_index} refresh={outcome} (ticks before the outcome={ticks_between}) status={at_answer:?}; two ticks later={after:?}"
            ));
        }
        let report = report.join("; ");

        assert_eq!(bad, 0, "copy-restamp: {report}");
    }

    /// A replayed copy does not move the retry floor, and a later index
    /// can still complete the refresh after the peer rejects that replay.
    #[tokio::test]
    async fn next_index_after_an_unanswered_adopted_copy_keeps_the_five_second_cadence() {
        let _clock = clock::test_offset_guard();
        let mut report = Vec::new();
        let mut late = 0;
        for delay_ms in [1000u64, 4000] {
            let mut peer = RefreshPeer::new().await;
            let dial = {
                let a = peer.a.clone();
                tokio::spawn(async move { a.connect(b_port(80)).await })
            };
            let (first, from0) = peer.initiation().await;
            let _answer_to_first_copy = answer_of(&mut peer, &first, from0);
            let sent = Instant::now();
            driver_tick(&peer.a).await;
            clock::advance(Duration::from_millis(delay_ms));
            let refreshing = call(&peer.a);
            let asked = Instant::now();
            let (copy, from1) = peer.initiation().await;
            let adopted = copy == first && from1 != from0;
            let mut work = [0u8; 2048];
            assert!(
                matches!(
                    peer.responder
                        .decapsulate(Some(from1.ip()), &copy, &mut work),
                    TunnResult::Err(WireGuardError::WrongTai64nTimestamp)
                ),
                "the peer accepted a replayed initiation"
            );
            let mut next = None;
            while sent.elapsed() < Duration::from_secs(14) && next.is_none() {
                clock::advance(Duration::from_millis(100));
                next = initiations_after_tick(&peer)
                    .await
                    .into_iter()
                    .find(|(bytes, _)| bytes[4..8] != first[4..8]);
            }
            let since_first = sent.elapsed();
            let since_call = asked.elapsed();
            let found = next.is_some();
            if !adopted || next.is_none() || since_first > Duration::from_millis(6000) {
                late += 1;
            }
            if let Some((bytes, source)) = next {
                let answer = answer_of(&mut peer, &bytes, source);
                peer.deliver(&answer, source).await;
                timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
            } else {
                refreshing.abort();
            }
            report.push(format!(
                "refresh {delay_ms} ms after the first send: adopted={adopted}; next index {} {since_first:?} after the first send, {since_call:?} after the call",
                if found { "left" } else { "absent" }
            ));
            dial.abort();
        }
        let report = report.join("; ");

        assert_eq!(late, 0, "adopted-floor: {report}");
    }

    /// A deferred initiation from an expired attempt cannot leave after
    /// a peer handshake establishes another session.
    #[tokio::test]
    async fn deferred_bytes_are_not_sent_after_expiry_and_a_peer_handshake() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let dial = {
            let a = peer.a.clone();
            tokio::spawn(async move { a.connect(b_port(80)).await })
        };
        let (old, from) = peer.initiation().await;
        dial.abort();
        let _ = dial.await;
        driver_tick(&peer.a).await;
        driver_tick(&peer.a).await;
        peer.a
            .inner
            .defer_test_tx
            .send(DeferredInitiation {
                bytes: old.clone(),
                gap: REKEY_TIMEOUT,
                target: None,
            })
            .unwrap();
        clock::advance(Duration::from_secs(541));
        peer.a.inner.shared.kick();
        driver_tick(&peer.a).await;
        let expired = peer.a.inner.wire.lock().tunn.is_expired();
        let mut buf = [0u8; 2048];
        let mut early_old = false;
        while let Ok((len, _)) = peer.socket.try_recv_from(&mut buf) {
            if buf[..len] == old[..] {
                early_old = true;
            }
        }
        let mut work = [0u8; 2048];
        let peer_init = match peer.responder.format_handshake_initiation(&mut work, false) {
            TunnResult::WriteToNetwork(packet) => packet.to_vec(),
            other => panic!("peer initiation: {other:?}"),
        };
        peer.deliver(&peer_init, from).await;
        let response = timeout(WAIT, async {
            loop {
                let (len, _) = peer.socket.recv_from(&mut buf).await.unwrap();
                if len == 92 && buf[..4] == [2, 0, 0, 0] {
                    return buf[..len].to_vec();
                }
                if buf[..len] == old[..] {
                    early_old = true;
                }
            }
        })
        .await
        .expect("the tunnel answers the peer's initiation");
        let keepalive = match peer
            .responder
            .decapsulate(Some(from.ip()), &response, &mut work)
        {
            TunnResult::WriteToNetwork(packet) => packet.to_vec(),
            other => panic!("peer handshake completion: {other:?}"),
        };
        peer.deliver(&keepalive, from).await;
        let mut seen_old = false;
        let mut others = 0;
        for _ in 0..4 {
            clock::advance(Duration::from_secs(2));
            for (bytes, _) in initiations_after_tick(&peer).await {
                if bytes == old {
                    seen_old = true;
                } else {
                    others += 1;
                }
            }
        }
        let status = peer.a.status().handshake;
        let text = format!(
            "deferred-after-peer-handshake: core expired at the first tick={expired}; old bytes sent before the peer's handshake={early_old}, after it={seen_old}; other initiations={others}; status={status:?}"
        );

        assert!(expired && !early_old && !seen_old, "{text}");
    }

    /// Expiry booked after the refresh does not mint a second index for its
    /// first retry or make the first index unanswerable.
    #[tokio::test]
    async fn first_retry_after_an_expiry_booked_one_tick_late_mints_one_index() {
        let _clock = clock::test_offset_guard();
        let mut report = Vec::new();
        let mut wrong_step = 0;
        let mut refresh_first_trials = 0;
        for trial in 0..6 {
            // Odd trials are the control: the tick sees the expiry itself.
            let tick_first = trial % 2 == 1;
            let mut peer = RefreshPeer::new().await;
            let first = call(&peer.a);
            let (init, from) = peer.initiation().await;
            let answer = answer_of(&mut peer, &init, from);
            peer.deliver(&answer, from).await;
            timeout(WAIT, first).await.unwrap().unwrap().unwrap();
            driver_tick(&peer.a).await;
            let ticks_before = peer.a.progress_rx().borrow().ticks;
            clock::advance(Duration::from_secs(541));
            if tick_first {
                driver_tick(&peer.a).await;
            }
            let ticks_at_call = peer.a.progress_rx().borrow().ticks;
            let mut second = call(&peer.a);
            let (k1, from1) = peer.initiation().await;
            let refresh_first = !tick_first
                && ticks_at_call == ticks_before
                && peer.a.progress_rx().borrow().ticks == ticks_before;
            if refresh_first {
                refresh_first_trials += 1;
            }
            let answer1 = answer_of(&mut peer, &k1, from1);
            let sent = Instant::now();
            let mut k2 = None;
            while sent.elapsed() < Duration::from_secs(8) && k2.is_none() {
                clock::advance(Duration::from_millis(50));
                k2 = initiations_after_tick(&peer)
                    .await
                    .into_iter()
                    .find(|(bytes, _)| bytes[4..8] != k1[4..8]);
            }
            let waited = sent.elapsed();
            let step = k2.as_ref().map(|(bytes, _)| bytes[4].wrapping_sub(k1[4]));
            peer.deliver(&answer1, from1).await;
            let outcome = match timeout(Duration::from_millis(700), &mut second).await {
                Ok(joined) => format!("{:?}", joined.unwrap()),
                Err(_) => {
                    second.abort();
                    "pending".to_string()
                }
            };
            assert_eq!(outcome, "Ok(())", "first index stopped being answerable");
            if step != Some(1) {
                wrong_step += 1;
            }
            report.push(format!(
                "trial {trial}: tick before the refresh={tick_first} refresh before any tick={refresh_first} retry after {waited:?} index step={step:?} answer to the first initiation -> {outcome}"
            ));
        }
        let report = report.join("; ");

        assert_eq!(wrong_step, 0, "late-booked-expiry: {report}");
        assert!(refresh_first_trials > 0, "no refresh-first trial: {report}");
    }

    /// No sleep or clock jump is needed for a driver thread
    /// that does not run for a while between the call's initiation and
    /// its answer.
    #[tokio::test]
    async fn a_driver_stall_between_initiation_and_answer_does_not_cost_a_handshake() {
        let _clock = clock::test_offset_guard();
        let mut report = Vec::new();
        let mut refused = 0;
        for stall_ms in [600u64, 1300] {
            let mut peer = RefreshPeer::new().await;
            let mut refreshing = call(&peer.a);
            let (init1, from1) = peer.initiation().await;
            let answer1 = answer_of(&mut peer, &init1, from1);
            let sent = Instant::now();
            driver_tick(&peer.a).await;
            std::thread::sleep(Duration::from_millis(stall_ms));
            peer.deliver(&answer1, from1).await;
            let outcome = match timeout(Duration::from_secs(1), &mut refreshing).await {
                Ok(joined) => format!("{:?}", joined.unwrap()),
                Err(_) => "pending".to_string(),
            };
            let status = peer.a.status().handshake;
            let mut done_after = None;
            if outcome == "pending" {
                refused += 1;
                let mut next = None;
                while sent.elapsed() < Duration::from_secs(12) && next.is_none() {
                    clock::advance(Duration::from_millis(250));
                    next = initiations_after_tick(&peer)
                        .await
                        .into_iter()
                        .find(|(bytes, _)| bytes[4..8] != init1[4..8]);
                }
                if let Some((init2, from2)) = next {
                    let answer2 = answer_of(&mut peer, &init2, from2);
                    peer.deliver(&answer2, from2).await;
                    if let Ok(joined) = timeout(Duration::from_secs(2), &mut refreshing).await {
                        if joined.unwrap().is_ok() {
                            done_after = Some(sent.elapsed());
                        }
                    }
                }
                refreshing.abort();
            }
            report.push(format!(
                "stall {stall_ms} ms: refresh on the first answer={outcome} status={status:?} completed after a second handshake at {done_after:?} of protocol time"
            ));
        }
        let report = report.join("; ");

        assert_eq!(refused, 0, "driver-stall: {report}");
    }

    /// An authenticated answer retires bytes held by the driver for a retry.
    #[tokio::test]
    async fn answered_initiation_discards_a_deferred_retry() {
        let _clock = clock::test_offset_guard();
        let mut peer = RefreshPeer::new().await;
        let refreshing = call(&peer.a);
        let (first, source) = peer.initiation().await;
        let answer = answer_of(&mut peer, &first, source);
        peer.a
            .inner
            .defer_test_tx
            .send(DeferredInitiation {
                bytes: first,
                gap: REKEY_TIMEOUT,
                target: Some(peer.socket.local_addr().unwrap()),
            })
            .unwrap();
        driver_tick(&peer.a).await;
        peer.deliver(&answer, source).await;
        timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
        for _ in 0..7 {
            clock::advance(Duration::from_secs(1));
            let sent = initiations_after_tick(&peer).await;
            assert!(
                sent.is_empty(),
                "a deferred initiation left after its answer"
            );
        }
    }

    /// An old-port answer keeps the session live, while only a response
    /// through the replacement socket completes the refresh.
    #[tokio::test]
    async fn refresh_waits_for_the_reached_peers_answer_before_swapping() {
        let _clock = clock::test_offset_guard();
        for (answer_before_call, crossing) in [(false, false), (false, true), (true, false)] {
            let mut peer = RefreshPeer::new().await;
            let dial = {
                let a = peer.a.clone();
                tokio::spawn(async move { a.connect(b_port(80)).await })
            };
            let (first, old_port) = peer.initiation().await;
            let answer = answer_of(&mut peer, &first, old_port);
            peer.deliver(&answer, old_port).await;
            timeout(WAIT, async {
                while peer.a.progress_rx().borrow().initiator_handshakes < 1 {
                    driver_tick(&peer.a).await;
                }
            })
            .await
            .unwrap();
            driver_tick(&peer.a).await;
            clock::advance(Duration::from_secs(121));
            let (timer_init, timer_port) = peer.initiation().await;
            let timer_sent = Instant::now();
            assert_eq!(timer_port, old_port);
            let timer_answer = answer_of(&mut peer, &timer_init, timer_port);
            let peer_init = if crossing {
                let mut work = [0u8; 2048];
                match peer.responder.format_handshake_initiation(&mut work, false) {
                    TunnResult::WriteToNetwork(packet) => Some(packet.to_vec()),
                    other => panic!("peer initiation: {other:?}"),
                }
            } else {
                None
            };
            if answer_before_call {
                peer.deliver(&timer_answer, timer_port).await;
                timeout(WAIT, async {
                    while peer.a.progress_rx().borrow().initiator_handshakes < 2 {
                        driver_tick(&peer.a).await;
                    }
                })
                .await
                .unwrap();
            }
            let started = std::time::Instant::now();
            let mut refreshing = call(&peer.a);
            if !answer_before_call {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if let Some(peer_init) = peer_init {
                    peer.deliver(&peer_init, timer_port).await;
                    let mut buf = [0u8; 2048];
                    timeout(WAIT, async {
                        loop {
                            let (len, _) = peer.socket.recv_from(&mut buf).await.unwrap();
                            if len == 92 && buf[..4] == [2, 0, 0, 0] {
                                break;
                            }
                        }
                    })
                    .await
                    .expect("peer initiation was not handled during the wait");
                    assert!(!peer
                        .a
                        .inner
                        .wire
                        .lock()
                        .tunn
                        .initiator_attempt_in_progress());
                }
                peer.deliver(&timer_answer, timer_port).await;
                if crossing {
                    timeout(Duration::from_secs(2), async {
                        while peer.a.progress_rx().borrow().initiator_handshakes < 2 {
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                    })
                    .await
                    .expect("the old-port answer was lost after the peer's initiation");
                }
            }
            assert!(
                timeout(Duration::from_millis(200), &mut refreshing)
                    .await
                    .is_err(),
                "the old-port answer completed refresh"
            );
            assert!(matches!(peer.a.status().handshake, HandshakeState::Live(_)));
            assert!(started.elapsed() < Duration::from_secs(1));
            let mut buf = [0u8; 2048];
            let (len, new_port) = timeout(Duration::from_secs(1), async {
                loop {
                    let (len, source) = peer.socket.recv_from(&mut buf).await.unwrap();
                    if source != old_port && len >= 32 && buf[..4] == [4, 0, 0, 0] {
                        return (len, source);
                    }
                }
            })
            .await
            .expect("the new port sends a keepalive");
            let mut work = [0u8; 2048];
            assert!(matches!(
                peer.responder
                    .decapsulate(Some(new_port.ip()), &buf[..len], &mut work),
                TunnResult::Done
            ));
            let mut answered = false;
            for _ in 0..30 {
                clock::advance(Duration::from_millis(250));
                for (initiation, from) in initiations_after_tick(&peer).await {
                    if from != old_port && initiation[4..8] != timer_init[4..8] {
                        let answer = answer_of(&mut peer, &initiation, from);
                        peer.deliver(&answer, from).await;
                        answered = true;
                        break;
                    }
                }
                if answered {
                    break;
                }
            }
            assert!(answered, "refresh sent no fresh initiation");
            assert!(
                (Duration::from_secs(5)..Duration::from_secs(7)).contains(&timer_sent.elapsed()),
                "own initiation missed the five-second floor: {:?}",
                timer_sent.elapsed()
            );
            timeout(WAIT, refreshing).await.unwrap().unwrap().unwrap();
            dial.abort();
        }
    }
}
