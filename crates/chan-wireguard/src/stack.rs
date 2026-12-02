//! The TCP/IP stack inside the process: smoltcp over a device that is two
//! packet queues, the socket bookkeeping the streams and the driver share,
//! and the port allocator.
//!
//! Nothing here touches the network. The driver moves packets between the
//! device's queues and the protocol core; the streams copy bytes in and out
//! of socket buffers under the one lock and register their wakers with the
//! socket when they must wait.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rand_core::{OsRng, RngCore};
use smoltcp::iface::{Config as InterfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, DeviceCapabilities, Medium};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as StackInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpListenEndpoint};
#[cfg(test)]
use tokio::sync::watch;
use tokio::sync::Notify;

use crate::config::Cidr;

/// Per-direction socket buffer. A WAN round trip of 100 ms at this window
/// still moves a few MiB/s per connection, which is more than the h2
/// tunnel above it needs; a smaller buffer caps every transfer at a crawl.
const SOCKET_BUFFER: usize = 256 * 1024;

/// Packets the interface may queue for the driver before it must wait for
/// a drain. The interface pauses egress when the device refuses a transmit
/// token, so this bounds the memory one poll can take.
const OUTBOUND_CAPACITY: usize = 128;

/// Decrypted packets waiting for the next poll. Past this the datagram is
/// dropped and TCP retransmits, which is what a saturated link does too.
const INBOUND_CAPACITY: usize = 256;

/// How long a released socket may wait for its peer to finish closing
/// before it is reset and removed. A clean close reaches the end of
/// TIME-WAIT well inside this; a peer that never answers the FIN would
/// otherwise pin the socket and its port forever.
const LINGER: Duration = Duration::from_secs(15);

/// Maximum advance one poll may add to smoltcp's monotonic clock.
///
/// The driver polls at least every 250 ms (`TICK`) while running, so a 2 s cap
/// gives 8x headroom over normal ticks and is not reached during ordinary busy
/// execution. Any poll gap wider than 2 s advances the stack clock by 2 s:
/// - Keepalive (60 s) and abort timeout (300 s): run at wall time while polls
///   stay <= 2 s apart; under severe starvation with wider poll gaps they
///   stretch by `gap / 2 s` (for example 1.5x at 3 s polls), and repeated
///   unanswered freeze-and-poll cycles require 150 cycles (300 s of capped
///   polled time) before aborting rather than letting frozen wall time reap a
///   live stream.
/// - Retransmission timer (1 s initial/minimum RTO, 60 s max) and zero-window
///   probe: unaffected while polls stay <= 2 s apart; on wake from a freeze
///   wider than 2 s, advancing 2 s fires only a pending timer with 2 s or less
///   remaining (such as the 1 s initial or 2 s first-backoff RTO). A segment
///   whose retransmission timer had already backed off past 2 s, or a backed-off
///   zero-window probe, waits out the rest of its timer in polled time after
///   wake, up to about a minute (smoltcp's 60 s max RTO); under load gaps wider
///   than 2 s, those later backed-off timers stretch by `gap / 2 s`.
/// - Delayed ACK (10 ms default): far below 2 s, so normal scheduling is
///   unchanged and any stall or freeze >= 10 ms flushes the ACK on wake.
/// - `poll_delay`: computed from smoltcp's bounded clock (`poll_at - now`), so
///   it matches wall time while running and schedules the remaining polled wait
///   after a freeze instead of expiring immediately.
/// - `LINGER` (15 s in `reap`): stays on `Instant::now()` directly and is
///   unaffected by this cap.
const MAX_POLL_STEP: Duration = Duration::from_secs(2);

const EPHEMERAL_FIRST: u16 = 49152;
const EPHEMERAL_COUNT: u32 = u16::MAX as u32 - EPHEMERAL_FIRST as u32 + 1;

/// The smoltcp device: IP packets in from the tunnel, IP packets out to it.
pub(crate) struct Device {
    mtu: usize,
    inbound: VecDeque<Vec<u8>>,
    outbound: VecDeque<Vec<u8>>,
}

impl Device {
    fn new(mtu: usize) -> Self {
        Self {
            mtu,
            inbound: VecDeque::new(),
            outbound: VecDeque::new(),
        }
    }

    /// Queue a decrypted packet from the peer for the next poll.
    pub(crate) fn push_inbound(&mut self, packet: Vec<u8>) {
        if self.inbound.len() >= INBOUND_CAPACITY {
            tracing::trace!("inbound queue full, dropping a packet");
            return;
        }
        self.inbound.push_back(packet);
    }

    /// Everything the interface emitted since the last drain, oldest first.
    pub(crate) fn drain_outbound(&mut self) -> Vec<Vec<u8>> {
        self.outbound.drain(..).collect()
    }

    /// Whether the last poll stopped because the outbound queue was full,
    /// in which case the interface has more to send once it is drained.
    pub(crate) fn outbound_saturated(&self) -> bool {
        self.outbound.len() >= OUTBOUND_CAPACITY
    }
}

pub(crate) struct RxToken(Vec<u8>);

impl phy::RxToken for RxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

pub(crate) struct TxToken<'a>(&'a mut VecDeque<Vec<u8>>);

impl phy::TxToken for TxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut packet = vec![0u8; len];
        let result = f(&mut packet);
        self.0.push_back(packet);
        result
    }
}

impl phy::Device for Device {
    type RxToken<'a>
        = RxToken
    where
        Self: 'a;
    type TxToken<'a>
        = TxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, _now: StackInstant) -> Option<(RxToken, TxToken<'_>)> {
        // The reply token is handed out past the outbound bound on purpose:
        // ingress then always completes in one poll, and the bound still
        // holds for egress through `transmit`.
        let packet = self.inbound.pop_front()?;
        Some((RxToken(packet), TxToken(&mut self.outbound)))
    }

    fn transmit(&mut self, _now: StackInstant) -> Option<TxToken<'_>> {
        (self.outbound.len() < OUTBOUND_CAPACITY).then_some(TxToken(&mut self.outbound))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        caps
    }
}

struct Entry {
    port: u16,
    /// Set when the owning stream or listener is gone; the driver removes
    /// the socket once it is closed, or resets it after the linger.
    released_at: Option<Instant>,
}

/// The interface, its sockets and what the crate keeps beside them.
pub(crate) struct Stack {
    iface: Interface,
    pub(crate) device: Device,
    pub(crate) sockets: SocketSet<'static>,
    entries: HashMap<SocketHandle, Entry>,
    /// Local ports in use, with how many sockets hold each (a listener's
    /// backlog shares one).
    ports: HashMap<u16, usize>,
    next_port: u16,
    last_raw: Instant,
    #[cfg(test)]
    last_test_offset: Duration,
    stack_time: Duration,
    /// Set once the driver is gone. Every stream operation then fails
    /// instead of waiting for a poll that never comes.
    pub(crate) closed: bool,
    #[cfg(test)]
    test: Option<Arc<TestStackHandle>>,
}

impl Stack {
    pub(crate) fn new(addresses: &[Cidr], mtu: usize) -> io::Result<Self> {
        let mut device = Device::new(mtu);
        let mut config = InterfaceConfig::new(HardwareAddress::Ip);
        config.random_seed = OsRng.next_u64();
        let mut iface = Interface::new(config, &mut device, StackInstant::ZERO);

        for cidr in addresses {
            if !IpAddress::from(cidr.addr).is_unicast() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("tunnel address {cidr} is not a unicast address"),
                ));
            }
        }
        let mut overflow = false;
        iface.update_ip_addrs(|slots| {
            for cidr in addresses {
                if slots
                    .push(IpCidr::new(cidr.addr.into(), cidr.prefix))
                    .is_err()
                {
                    overflow = true;
                }
            }
        });
        if overflow {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the stack holds at most two tunnel addresses",
            ));
        }

        // The IP medium sends to any destination the route table admits
        // and never uses the gateway value, but without a default route a
        // socket to a prefix outside the tunnel addresses sends nothing.
        // The tunnel's own address stands in as the gateway.
        let routes = iface.routes_mut();
        if let Some(v4) = addresses.iter().find_map(|c| match c.addr {
            IpAddr::V4(a) => Some(a),
            IpAddr::V6(_) => None,
        }) {
            routes
                .add_default_ipv4_route(v4)
                .map_err(|_| io::Error::other("route table full"))?;
        }
        if let Some(v6) = addresses.iter().find_map(|c| match c.addr {
            IpAddr::V6(a) => Some(a),
            IpAddr::V4(_) => None,
        }) {
            routes
                .add_default_ipv6_route(v6)
                .map_err(|_| io::Error::other("route table full"))?;
        }

        let next_port = EPHEMERAL_FIRST + (OsRng.next_u32() % EPHEMERAL_COUNT) as u16;
        Ok(Self {
            iface,
            device,
            sockets: SocketSet::new(Vec::new()),
            entries: HashMap::new(),
            ports: HashMap::new(),
            next_port,
            last_raw: Instant::now(),
            #[cfg(test)]
            last_test_offset: test_clock::current(),
            stack_time: Duration::ZERO,
            closed: false,
            #[cfg(test)]
            test: None,
        })
    }

    /// Advance smoltcp's monotonic clock from the last poll, capping each
    /// poll's advance at `MAX_POLL_STEP` so TCP timers count polled time rather
    /// than unpolled freeze gaps.
    fn advance_clock(&mut self) -> StackInstant {
        #[cfg(test)]
        let raw_now = if test_clock::is_raw_frozen() {
            self.last_raw
        } else {
            Instant::now()
        };
        #[cfg(not(test))]
        let raw_now = Instant::now();
        self.advance_clock_at(raw_now)
    }

    fn advance_clock_at(&mut self, raw_now: Instant) -> StackInstant {
        let delta = raw_now.saturating_duration_since(self.last_raw);
        self.last_raw = raw_now;
        #[cfg(test)]
        let delta = {
            let offset_now = test_clock::current();
            let offset_delta = offset_now.saturating_sub(self.last_test_offset);
            self.last_test_offset = offset_now;
            delta.saturating_add(offset_delta)
        };
        let step = delta.min(MAX_POLL_STEP);
        self.stack_time = self.stack_time.saturating_add(step);
        let micros = i64::try_from(self.stack_time.as_micros()).unwrap_or(i64::MAX);
        StackInstant::from_micros(micros)
    }

    /// Run the interface over the queued packets and the sockets, release
    /// what finished closing, and say how long the interface can wait
    /// before it needs polling again (`None` for no timer pending).
    pub(crate) fn poll(&mut self) -> Option<Duration> {
        let now = self.advance_clock();
        self.iface.poll(now, &mut self.device, &mut self.sockets);
        self.reap();
        let delay = self
            .iface
            .poll_delay(now, &self.sockets)
            .map(|delay| Duration::from_micros(delay.total_micros()));
        #[cfg(test)]
        if let Some(test) = &self.test {
            test.note_poll(self.last_test_offset);
        }
        delay
    }

    fn reap(&mut self) {
        let now = Instant::now();
        let mut done = Vec::new();
        for (&handle, entry) in &self.entries {
            let Some(released_at) = entry.released_at else {
                continue;
            };
            let socket = self.sockets.get_mut::<tcp::Socket>(handle);
            let state = socket.state();
            // A closed socket still holding its endpoints has a reset to
            // send first; the tuple clears once it left.
            if state == tcp::State::Closed && socket.remote_endpoint().is_none() {
                done.push(handle);
            } else if state == tcp::State::Closed {
                continue;
            } else if socket.can_recv() || now.duration_since(released_at) >= LINGER {
                // Data for a reader that is gone, or a peer that never
                // finished closing: a reset, as a closed OS socket answers.
                socket.abort();
            }
        }
        for handle in done {
            self.remove(handle);
        }
    }

    fn remove(&mut self, handle: SocketHandle) {
        self.sockets.remove(handle);
        if let Some(entry) = self.entries.remove(&handle) {
            self.free_port(entry.port);
        }
    }

    /// Mark the driver gone: wake every waiter so it reads the closed flag
    /// instead of sleeping on a socket nothing polls any more.
    pub(crate) fn shut_down(&mut self) {
        self.closed = true;
        #[cfg(test)]
        if let Some(test) = &self.test {
            test.note_closed();
        }
        for &handle in self.entries.keys() {
            self.sockets.get_mut::<tcp::Socket>(handle).abort();
        }
    }

    fn free_port_candidate(&mut self) -> io::Result<u16> {
        for _ in 0..EPHEMERAL_COUNT {
            let port = self.next_port;
            self.next_port = if port == u16::MAX {
                EPHEMERAL_FIRST
            } else {
                port + 1
            };
            if !self.ports.contains_key(&port) {
                return Ok(port);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "no free ephemeral port in the tunnel",
        ))
    }

    fn reserve_port(&mut self, port: u16) {
        *self.ports.entry(port).or_insert(0) += 1;
    }

    fn free_port(&mut self, port: u16) {
        if let Some(count) = self.ports.get_mut(&port) {
            *count -= 1;
            if *count == 0 {
                self.ports.remove(&port);
            }
        }
    }

    fn new_socket() -> tcp::Socket<'static> {
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0u8; SOCKET_BUFFER]),
            tcp::SocketBuffer::new(vec![0u8; SOCKET_BUFFER]),
        );
        // The traffic above is request-response h2 frames; holding a small
        // frame back for a full segment adds a round trip to every one.
        socket.set_nagle_enabled(false);
        // Without congestion control a socket sends its peer's whole window
        // in one burst, which overruns any path with less buffering than
        // that, a UDP socket on the same host included.
        socket.set_congestion_control(tcp::CongestionControl::Cubic);
        socket
    }

    fn add_socket(&mut self, socket: tcp::Socket<'static>, port: u16) -> SocketHandle {
        let handle = self.sockets.add(socket);
        self.entries.insert(
            handle,
            Entry {
                port,
                released_at: None,
            },
        );
        handle
    }

    /// Start a connection from `local` on a fresh ephemeral port. The
    /// socket is in SYN-SENT when this returns; the driver sends the SYN at
    /// its next poll.
    pub(crate) fn connect(
        &mut self,
        remote: SocketAddr,
        local: IpAddr,
    ) -> io::Result<(SocketHandle, SocketAddr)> {
        let port = self.free_port_candidate()?;
        let mut socket = Self::new_socket();
        let local_endpoint = IpListenEndpoint {
            addr: Some(local.into()),
            port,
        };
        socket
            .connect(self.iface.context(), remote, local_endpoint)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        self.reserve_port(port);
        let handle = self.add_socket(socket, port);
        Ok((handle, SocketAddr::new(local, port)))
    }

    /// Open `backlog` listening sockets on `port` (0 picks a free one) so
    /// SYNs arriving together each find a socket instead of a reset.
    pub(crate) fn listen(
        &mut self,
        port: u16,
        backlog: usize,
    ) -> io::Result<(u16, Vec<SocketHandle>)> {
        let port = if port == 0 {
            self.free_port_candidate()?
        } else if self.ports.contains_key(&port) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("port {port} is in use in the tunnel"),
            ));
        } else {
            port
        };
        let handles = (0..backlog)
            .map(|_| self.add_listening(port))
            .collect::<io::Result<Vec<_>>>()?;
        Ok((port, handles))
    }

    /// One more listening socket on `port`, replacing one that accepted.
    pub(crate) fn add_listening(&mut self, port: u16) -> io::Result<SocketHandle> {
        let mut socket = Self::new_socket();
        socket
            .listen(IpListenEndpoint { addr: None, port })
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        self.reserve_port(port);
        Ok(self.add_socket(socket, port))
    }

    /// The owner is gone; the driver removes the socket once it closes.
    pub(crate) fn release(&mut self, handle: SocketHandle) {
        if let Some(entry) = self.entries.get_mut(&handle) {
            entry.released_at = Some(Instant::now());
        }
    }
}

/// What the driver and the streams share: the stack under its lock and
/// the kick that asks the driver to poll it.
pub(crate) struct Shared {
    pub(crate) stack: Mutex<Stack>,
    #[cfg(not(test))]
    kick: Notify,
    #[cfg(test)]
    test: Arc<TestStackHandle>,
}

impl Shared {
    pub(crate) fn new(#[cfg_attr(not(test), allow(unused_mut))] mut stack: Stack) -> Self {
        #[cfg(not(test))]
        {
            Self {
                stack: Mutex::new(stack),
                kick: Notify::new(),
            }
        }
        #[cfg(test)]
        {
            let test = Arc::new(TestStackHandle::new());
            stack.test = Some(Arc::clone(&test));
            test_clock::register(&test);
            Self {
                stack: Mutex::new(stack),
                test,
            }
        }
    }

    /// Ask the driver to poll: bytes were queued, a socket was opened or
    /// closed, or a window opened. A kick before the driver waits is
    /// remembered, so none is lost.
    pub(crate) fn kick(&self) {
        #[cfg(not(test))]
        self.kick.notify_one();
        #[cfg(test)]
        self.test.kick.notify_one();
    }

    /// Resolves at the next kick, or at once for one already delivered.
    pub(crate) async fn kicked(&self) {
        #[cfg(not(test))]
        self.kick.notified().await;
        #[cfg(test)]
        self.test.kick.notified().await;
    }
}

#[cfg(test)]
struct TestStackHandle {
    kick: Notify,
    poll_seq: watch::Sender<u64>,
    last_polled_offset: Mutex<Duration>,
    closed: AtomicBool,
}

#[cfg(test)]
impl TestStackHandle {
    fn new() -> Self {
        Self {
            kick: Notify::new(),
            poll_seq: watch::channel(0).0,
            last_polled_offset: Mutex::new(Duration::ZERO),
            closed: AtomicBool::new(false),
        }
    }

    fn note_poll(&self, offset: Duration) {
        *self.last_polled_offset.lock() = offset;
        self.poll_seq.send_modify(|seq| *seq += 1);
    }

    fn note_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.poll_seq.send_modify(|seq| *seq += 1);
    }
}

#[cfg(test)]
pub(crate) fn test_clock_guard() -> test_clock::Guard {
    test_clock::Guard::new(false)
}

/// Guard that freezes real `Instant::now()` advances on `Stack::advance_clock`
/// for this test thread so simulated-time assertions never depend on wall-clock
/// scheduling latency.
#[cfg(test)]
pub(crate) fn frozen_test_clock_guard() -> test_clock::Guard {
    test_clock::Guard::new(true)
}

/// Advance smoltcp's clock on this test thread by `by`, kick every live tunnel
/// driver on the thread, and wait until each has polled at the new offset.
#[cfg(test)]
pub(crate) async fn advance_and_poll_for_test(by: Duration) {
    let target = test_clock::advance(by);
    let handles = test_clock::live_handles();
    let mut waiters: Vec<(Arc<TestStackHandle>, watch::Receiver<u64>)> = handles
        .into_iter()
        .map(|handle| {
            let rx = handle.poll_seq.subscribe();
            handle.kick.notify_one();
            (handle, rx)
        })
        .collect();
    tokio::time::timeout(crate::testing::WAIT, async {
        for (handle, rx) in &mut waiters {
            while !handle.closed.load(Ordering::SeqCst)
                && *handle.last_polled_offset.lock() < target
            {
                handle.kick.notify_one();
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }
    })
    .await
    .expect("live tunnel stacks did not poll after clock advance");
}

/// Advance smoltcp's clock on this test thread by `total` in driver-tick
/// (`TICK`, 250 ms) polls so every step stays below the per-poll cap and counts
/// in full as polled time.
#[cfg(test)]
pub(crate) async fn advance_polled_for_test(mut total: Duration) {
    while !total.is_zero() {
        let step = total.min(crate::tunnel::TICK);
        advance_and_poll_for_test(step).await;
        total -= step;
    }
}

/// Kick every live tunnel driver on this test thread and wait for one fresh
/// stack poll from each, ensuring already-queued inbound packets are processed.
#[cfg(test)]
pub(crate) async fn kick_and_wait_poll_for_test() {
    let handles = test_clock::live_handles();
    let mut waiters: Vec<(Arc<TestStackHandle>, watch::Receiver<u64>, u64)> = handles
        .into_iter()
        .map(|handle| {
            let rx = handle.poll_seq.subscribe();
            let before = *rx.borrow();
            handle.kick.notify_one();
            (handle, rx, before)
        })
        .collect();
    tokio::time::timeout(crate::testing::WAIT, async {
        for (handle, rx, before) in &mut waiters {
            while !handle.closed.load(Ordering::SeqCst) && *rx.borrow_and_update() <= *before {
                handle.kick.notify_one();
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }
    })
    .await
    .expect("live tunnel stacks did not complete a poll");
}

/// Per-thread stack clock offset and driver-kick registry for tests, so TCP
/// keepalive and timeout durations can be exercised without waiting minutes.
#[cfg(test)]
mod test_clock {
    use std::cell::{Cell, RefCell};
    use std::sync::{Arc, Weak};
    use std::time::Duration;

    use super::TestStackHandle;

    thread_local! {
        static OFFSET: Cell<Duration> = const { Cell::new(Duration::ZERO) };
        static RAW_FROZEN: Cell<bool> = const { Cell::new(false) };
        static STACKS: RefCell<Vec<Weak<TestStackHandle>>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn current() -> Duration {
        OFFSET.with(Cell::get)
    }

    pub(super) fn is_raw_frozen() -> bool {
        RAW_FROZEN.with(Cell::get)
    }

    pub(super) fn register(handle: &Arc<TestStackHandle>) {
        STACKS.with(|stacks| {
            let mut stacks = stacks.borrow_mut();
            stacks.retain(|entry| entry.strong_count() > 0);
            stacks.push(Arc::downgrade(handle));
        });
    }

    pub(super) fn live_handles() -> Vec<Arc<TestStackHandle>> {
        STACKS.with(|stacks| {
            let mut stacks = stacks.borrow_mut();
            let mut live = Vec::new();
            stacks.retain(|entry| match entry.upgrade() {
                Some(handle) if !handle.closed.load(std::sync::atomic::Ordering::SeqCst) => {
                    live.push(handle);
                    true
                }
                _ => false,
            });
            live
        })
    }

    pub(super) fn advance(by: Duration) -> Duration {
        OFFSET.with(|offset| {
            let next = offset.get() + by;
            offset.set(next);
            next
        })
    }

    /// Resets the stack test clock offset, raw-freeze flag, and registry on
    /// drop so one test never leaks simulated time into the next test on the
    /// same thread.
    pub(crate) struct Guard;

    impl Guard {
        pub(super) fn new(freeze_raw: bool) -> Self {
            OFFSET.with(|offset| offset.set(Duration::ZERO));
            RAW_FROZEN.with(|frozen| frozen.set(freeze_raw));
            STACKS.with(|stacks| stacks.borrow_mut().clear());
            Self
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            OFFSET.with(|offset| offset.set(Duration::ZERO));
            RAW_FROZEN.with(|frozen| frozen.set(false));
            STACKS.with(|stacks| stacks.borrow_mut().clear());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{cidr, A_ADDR};

    #[test]
    fn stack_clock_caps_raw_instant_gaps_and_preserves_sub_cap_steps() {
        let _guard = test_clock_guard();
        let mut stack = Stack::new(&[cidr(A_ADDR)], 1420).unwrap();
        let base = stack.last_raw;

        // Sub-cap raw Instant steps count in full with zero test offset.
        let t1 = base + Duration::from_millis(250);
        assert_eq!(
            stack.advance_clock_at(t1),
            StackInstant::from_millis(250),
            "250 ms raw poll gap below cap must count in full"
        );
        let t2 = t1 + Duration::from_millis(1500);
        assert_eq!(
            stack.advance_clock_at(t2),
            StackInstant::from_millis(1750),
            "1500 ms raw poll gap below cap must count in full"
        );
        let t3 = t2 + Duration::from_secs(2);
        assert_eq!(
            stack.advance_clock_at(t3),
            StackInstant::from_millis(3750),
            "exact 2 s cap raw gap must count in full"
        );

        // Raw Instant gaps past the 2 s cap advance by exactly 2 s (including
        // small stalls, sub-75 s freezes, and multi-minute freezes).
        let t4 = t3 + Duration::from_secs(3);
        assert_eq!(
            stack.advance_clock_at(t4),
            StackInstant::from_millis(5750),
            "3 s raw poll gap must cap at 2 s"
        );
        let t5 = t4 + Duration::from_secs(70);
        assert_eq!(
            stack.advance_clock_at(t5),
            StackInstant::from_millis(7750),
            "70 s raw freeze gap must cap at 2 s"
        );
        let t6 = t5 + Duration::from_secs(600);
        assert_eq!(
            stack.advance_clock_at(t6),
            StackInstant::from_millis(9750),
            "600 s raw freeze gap must cap at 2 s"
        );

        // A non-monotonic raw Instant saturates at zero advance.
        assert_eq!(
            stack.advance_clock_at(base),
            StackInstant::from_millis(9750),
            "clock must stay monotonic when raw_now precedes last_raw"
        );
        // Reset last_raw forward without adding time, then verify test offset
        // and combined raw+offset deltas share the same cap.
        stack.last_raw = t6;
        let _ = test_clock::advance(Duration::from_secs(70));
        assert_eq!(
            stack.advance_clock_at(t6),
            StackInstant::from_millis(11750),
            "70 s test-offset freeze gap must cap at 2 s"
        );

        let _ = test_clock::advance(Duration::from_millis(1500));
        let t7 = t6 + Duration::from_millis(1500);
        assert_eq!(
            stack.advance_clock_at(t7),
            StackInstant::from_millis(13750),
            "combined 1.5 s raw + 1.5 s test-offset gap must cap at 2 s"
        );
    }

    #[test]
    fn frozen_test_clock_ignores_real_elapsed_time() {
        let _guard = frozen_test_clock_guard();
        let mut stack = Stack::new(&[cidr(A_ADDR)], 1420).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            stack.advance_clock(),
            StackInstant::ZERO,
            "real wall time must not advance stack_time while raw clock is frozen"
        );
        let _ = test_clock::advance(Duration::from_secs(1));
        assert_eq!(stack.advance_clock(), StackInstant::from_millis(1000));
        let _ = test_clock::advance(Duration::from_secs(70));
        assert_eq!(stack.advance_clock(), StackInstant::from_millis(3000));
    }
}
