// Copyright (c) 2019 Cloudflare, Inc. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

//! The sans-IO WireGuard peer: [`Tunn`] turns IP packets into datagrams and
//! back, runs the Noise_IKpsk2 handshake and the rekey, keepalive and
//! expiry timers, and never touches a socket or a clock of the caller's.

pub mod errors;
pub mod handshake;
pub mod rate_limiter;

mod session;
mod timers;
pub(crate) use timers::REKEY_TIMEOUT;
#[cfg(test)]
pub(crate) use timers::{TimerState, KEEPALIVE_TIMEOUT};

use crate::noise::errors::WireGuardError;
use crate::noise::handshake::Handshake;
use crate::noise::rate_limiter::RateLimiter;
use crate::noise::timers::{TimerName, Timers};
use crate::x25519;

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

/// The default value to use for rate limiting, when no other rate limiter is defined
const PEER_HANDSHAKE_RATE_LIMIT: u64 = 10;

const IPV4_MIN_HEADER_SIZE: usize = 20;
const IPV4_LEN_OFF: usize = 2;
const IPV4_SRC_IP_OFF: usize = 12;
const IPV4_DST_IP_OFF: usize = 16;
const IPV4_IP_SZ: usize = 4;

const IPV6_MIN_HEADER_SIZE: usize = 40;
const IPV6_LEN_OFF: usize = 4;
const IPV6_SRC_IP_OFF: usize = 8;
const IPV6_DST_IP_OFF: usize = 24;
const IPV6_IP_SZ: usize = 16;

const IP_LEN_SZ: usize = 2;

const MAX_QUEUE_DEPTH: usize = 256;
/// number of sessions in the ring, better keep a PoT
const N_SESSIONS: usize = 8;

/// What the caller does next after feeding [`Tunn`] a packet or a tick.
#[derive(Debug)]
pub enum TunnResult<'a> {
    Done,
    Err(WireGuardError),
    WriteToNetwork(&'a mut [u8]),
    WriteToTunnelV4(&'a mut [u8], Ipv4Addr),
    WriteToTunnelV6(&'a mut [u8], Ipv6Addr),
}

impl From<WireGuardError> for TunnResult<'_> {
    fn from(err: WireGuardError) -> Self {
        TunnResult::Err(err)
    }
}

/// Tunnel represents a point-to-point WireGuard connection
pub struct Tunn {
    /// The handshake currently in progress
    handshake: handshake::Handshake,
    /// The N_SESSIONS most recent sessions, index is session id modulo N_SESSIONS
    sessions: [Option<session::Session>; N_SESSIONS],
    /// Index of most recently used session
    current: usize,
    /// Queue to store blocked packets
    packet_queue: VecDeque<Vec<u8>>,
    /// Keeps tabs on the expiring timers
    timers: timers::Timers,
    tx_bytes: usize,
    rx_bytes: usize,
    rate_limiter: Arc<RateLimiter>,
    expiry_applied_since_last_tick: bool,
}

type MessageType = u32;
const HANDSHAKE_INIT: MessageType = 1;
const HANDSHAKE_RESP: MessageType = 2;
const COOKIE_REPLY: MessageType = 3;
const DATA: MessageType = 4;

const HANDSHAKE_INIT_SZ: usize = 148;
const HANDSHAKE_RESP_SZ: usize = 92;
const COOKIE_REPLY_SZ: usize = 64;
const DATA_OVERHEAD_SZ: usize = 32;

#[derive(Debug)]
pub struct HandshakeInit<'a> {
    sender_idx: u32,
    unencrypted_ephemeral: &'a [u8; 32],
    encrypted_static: &'a [u8],
    encrypted_timestamp: &'a [u8],
}

#[derive(Debug)]
pub struct HandshakeResponse<'a> {
    sender_idx: u32,
    pub receiver_idx: u32,
    unencrypted_ephemeral: &'a [u8; 32],
    encrypted_nothing: &'a [u8],
}

#[derive(Debug)]
pub struct PacketCookieReply<'a> {
    pub receiver_idx: u32,
    nonce: &'a [u8],
    encrypted_cookie: &'a [u8],
}

#[derive(Debug)]
pub struct PacketData<'a> {
    pub receiver_idx: u32,
    counter: u64,
    encrypted_encapsulated_packet: &'a [u8],
}

/// Describes a packet from network
#[derive(Debug)]
pub enum Packet<'a> {
    HandshakeInit(HandshakeInit<'a>),
    HandshakeResponse(HandshakeResponse<'a>),
    PacketCookieReply(PacketCookieReply<'a>),
    PacketData(PacketData<'a>),
}

impl Tunn {
    #[inline(always)]
    pub fn parse_incoming_packet(src: &[u8]) -> Result<Packet<'_>, WireGuardError> {
        if src.len() < 4 {
            return Err(WireGuardError::InvalidPacket);
        }

        // Checks the type, as well as the reserved zero fields
        let packet_type = u32::from_le_bytes(src[0..4].try_into().unwrap());

        Ok(match (packet_type, src.len()) {
            (HANDSHAKE_INIT, HANDSHAKE_INIT_SZ) => Packet::HandshakeInit(HandshakeInit {
                sender_idx: u32::from_le_bytes(src[4..8].try_into().unwrap()),
                unencrypted_ephemeral: <&[u8; 32] as TryFrom<&[u8]>>::try_from(&src[8..40])
                    .expect("length already checked above"),
                encrypted_static: &src[40..88],
                encrypted_timestamp: &src[88..116],
            }),
            (HANDSHAKE_RESP, HANDSHAKE_RESP_SZ) => Packet::HandshakeResponse(HandshakeResponse {
                sender_idx: u32::from_le_bytes(src[4..8].try_into().unwrap()),
                receiver_idx: u32::from_le_bytes(src[8..12].try_into().unwrap()),
                unencrypted_ephemeral: <&[u8; 32] as TryFrom<&[u8]>>::try_from(&src[12..44])
                    .expect("length already checked above"),
                encrypted_nothing: &src[44..60],
            }),
            (COOKIE_REPLY, COOKIE_REPLY_SZ) => Packet::PacketCookieReply(PacketCookieReply {
                receiver_idx: u32::from_le_bytes(src[4..8].try_into().unwrap()),
                nonce: &src[8..32],
                encrypted_cookie: &src[32..64],
            }),
            (DATA, DATA_OVERHEAD_SZ..=usize::MAX) => Packet::PacketData(PacketData {
                receiver_idx: u32::from_le_bytes(src[4..8].try_into().unwrap()),
                counter: u64::from_le_bytes(src[8..16].try_into().unwrap()),
                encrypted_encapsulated_packet: &src[16..],
            }),
            _ => return Err(WireGuardError::InvalidPacket),
        })
    }

    pub fn is_expired(&self) -> bool {
        self.handshake.is_expired()
    }

    /// Whether a cookie reply from the peer is held for the next retry.
    #[cfg(test)]
    pub(crate) fn has_cookie(&self) -> bool {
        self.handshake.has_cookie()
    }

    /// Current handshake and passive-keepalive timer state of the core.
    #[cfg(test)]
    pub(crate) fn timer_state(&self) -> TimerState {
        self.timers.state(self.handshake.is_in_progress())
    }

    #[cfg(test)]
    pub(crate) fn queued_packets(&self) -> usize {
        self.packet_queue.len()
    }

    pub fn dst_address(packet: &[u8]) -> Option<IpAddr> {
        if packet.is_empty() {
            return None;
        }

        match packet[0] >> 4 {
            4 if packet.len() >= IPV4_MIN_HEADER_SIZE => {
                let addr_bytes: [u8; IPV4_IP_SZ] = packet
                    [IPV4_DST_IP_OFF..IPV4_DST_IP_OFF + IPV4_IP_SZ]
                    .try_into()
                    .unwrap();
                Some(IpAddr::from(addr_bytes))
            }
            6 if packet.len() >= IPV6_MIN_HEADER_SIZE => {
                let addr_bytes: [u8; IPV6_IP_SZ] = packet
                    [IPV6_DST_IP_OFF..IPV6_DST_IP_OFF + IPV6_IP_SZ]
                    .try_into()
                    .unwrap();
                Some(IpAddr::from(addr_bytes))
            }
            _ => None,
        }
    }

    /// Create a new tunnel using own private key and the peer public key
    pub fn new(
        static_private: x25519::StaticSecret,
        peer_static_public: x25519::PublicKey,
        preshared_key: Option<[u8; 32]>,
        persistent_keepalive: Option<u16>,
        index: u32,
        rate_limiter: Option<Arc<RateLimiter>>,
    ) -> Self {
        let static_public = x25519::PublicKey::from(&static_private);

        Tunn {
            handshake: Handshake::new(
                static_private,
                static_public,
                peer_static_public,
                index << 8,
                preshared_key,
            ),
            sessions: Default::default(),
            current: Default::default(),
            tx_bytes: Default::default(),
            rx_bytes: Default::default(),

            packet_queue: VecDeque::new(),
            timers: Timers::new(persistent_keepalive, rate_limiter.is_none()),

            rate_limiter: rate_limiter.unwrap_or_else(|| {
                Arc::new(RateLimiter::new(&static_public, PEER_HANDSHAKE_RATE_LIMIT))
            }),
            expiry_applied_since_last_tick: false,
        }
    }

    pub(crate) fn initiator_attempt_in_progress(&self) -> bool {
        self.handshake.timer().is_some()
    }

    pub(crate) fn newest_unanswered_initiation(&self) -> Option<crate::clock::Instant> {
        self.handshake.newest_unanswered_initiation()
    }

    pub(crate) fn can_adopt_initiation(&self) -> bool {
        self.handshake
            .timer()
            .is_some_and(|sent| sent.elapsed() < timers::REKEY_ATTEMPT_TIME)
    }

    pub(crate) fn note_initiation_sent(&mut self, index: u32, at: crate::clock::Instant) {
        self.handshake.note_initiation_sent(index, at);
    }

    pub(crate) fn expiry_applied_since_last_tick(&self) -> bool {
        self.expiry_applied_since_last_tick
    }

    /// Encapsulate a single packet from the tunnel interface.
    /// Returns TunnResult.
    ///
    /// # Panics
    /// Panics if dst buffer is too small.
    /// Size of dst should be at least src.len() + 32, and no less than 148 bytes.
    pub fn encapsulate<'a>(&mut self, src: &[u8], dst: &'a mut [u8]) -> TunnResult<'a> {
        self.catch_up_timers();
        let current = self.current;
        if let Some(ref session) = self.sessions[current % N_SESSIONS] {
            // Send the packet using an established session
            let packet = session.format_packet_data(src, dst);
            self.timer_tick(TimerName::TimeLastPacketSent);
            // Exclude Keepalive packets from timer update.
            if !src.is_empty() {
                self.timer_tick(TimerName::TimeLastDataPacketSent);
            }
            self.tx_bytes += src.len();
            return TunnResult::WriteToNetwork(packet);
        }

        // If there is no session, queue the packet for future retry
        self.queue_packet(src);
        // Initiate a new handshake if none is in progress
        self.format_handshake_initiation(dst, false)
    }

    /// Receives a UDP datagram from the network and parses it.
    /// Returns TunnResult.
    ///
    /// If the result is of type TunnResult::WriteToNetwork, should repeat the call with empty datagram,
    /// until TunnResult::Done is returned. If batch processing packets, it is OK to defer until last
    /// packet is processed.
    pub fn decapsulate<'a>(
        &mut self,
        src_addr: Option<IpAddr>,
        datagram: &[u8],
        dst: &'a mut [u8],
    ) -> TunnResult<'a> {
        if datagram.is_empty() {
            // Indicates a repeated call
            return self.send_queued_packet(dst);
        }

        let mut cookie = [0u8; COOKIE_REPLY_SZ];
        let packet = match self
            .rate_limiter
            .verify_packet(src_addr, datagram, &mut cookie)
        {
            Ok(packet) => packet,
            Err(TunnResult::WriteToNetwork(cookie)) => {
                dst[..cookie.len()].copy_from_slice(cookie);
                return TunnResult::WriteToNetwork(&mut dst[..cookie.len()]);
            }
            Err(TunnResult::Err(e)) => return TunnResult::Err(e),
            _ => unreachable!(),
        };

        self.handle_verified_packet(packet, dst)
    }

    fn handle_verified_packet<'a>(&mut self, packet: Packet, dst: &'a mut [u8]) -> TunnResult<'a> {
        self.catch_up_timers();
        match packet {
            Packet::HandshakeInit(p) => self.handle_handshake_init(p, dst),
            Packet::HandshakeResponse(p) => self.handle_handshake_response(p, dst),
            Packet::PacketCookieReply(p) => self.handle_cookie_reply(p),
            Packet::PacketData(p) => self.handle_data(p, dst),
        }
        .unwrap_or_else(TunnResult::from)
    }

    fn handle_handshake_init<'a>(
        &mut self,
        p: HandshakeInit,
        dst: &'a mut [u8],
    ) -> Result<TunnResult<'a>, WireGuardError> {
        tracing::debug!(
            message = "Received handshake_initiation",
            remote_idx = p.sender_idx
        );

        let (packet, session) = self.handshake.receive_handshake_initialization(p, dst)?;

        // Store new session in ring buffer
        let index = session.local_index();
        self.sessions[index % N_SESSIONS] = Some(session);

        self.timer_tick(TimerName::TimeLastPacketReceived);
        self.timer_tick(TimerName::TimeLastPacketSent);
        self.timer_tick_session_established(false, index, None); // New session established, we are not the initiator

        tracing::debug!(message = "Sending handshake_response", local_idx = index);

        Ok(TunnResult::WriteToNetwork(packet))
    }

    fn handle_handshake_response<'a>(
        &mut self,
        p: HandshakeResponse,
        dst: &'a mut [u8],
    ) -> Result<TunnResult<'a>, WireGuardError> {
        tracing::debug!(
            message = "Received handshake_response",
            local_idx = p.receiver_idx,
            remote_idx = p.sender_idx
        );

        let (session, initiated_at) = self.handshake.receive_handshake_response(p)?;

        let keepalive_packet = session.format_packet_data(&[], dst);
        // Store new session in ring buffer
        let l_idx = session.local_index();
        let index = l_idx % N_SESSIONS;
        self.sessions[index] = Some(session);

        self.timer_tick(TimerName::TimeLastPacketReceived);
        if self.handshake.timer().is_some() {
            self.timer_tick(TimerName::TimeLastHandshakeStarted);
        }
        self.timer_tick_session_established(true, index, Some(initiated_at)); // New session established, we are the initiator
        self.set_current_session(l_idx);

        tracing::debug!("Sending keepalive");

        Ok(TunnResult::WriteToNetwork(keepalive_packet)) // Send a keepalive as a response
    }

    fn handle_cookie_reply<'a>(
        &mut self,
        p: PacketCookieReply,
    ) -> Result<TunnResult<'a>, WireGuardError> {
        tracing::debug!(
            message = "Received cookie_reply",
            local_idx = p.receiver_idx
        );

        self.handshake.receive_cookie_reply(p)?;
        self.timer_tick(TimerName::TimeLastPacketReceived);
        self.timer_tick(TimerName::TimeCookieReceived);

        tracing::debug!("Did set cookie");

        Ok(TunnResult::Done)
    }

    /// Update the index of the currently used session, if needed
    fn set_current_session(&mut self, new_idx: usize) {
        let cur_idx = self.current;
        if cur_idx == new_idx {
            // There is nothing to do, already using this session, this is the common case
            return;
        }
        if self.sessions[cur_idx % N_SESSIONS].is_none()
            || self.timers.session_timers[new_idx % N_SESSIONS]
                >= self.timers.session_timers[cur_idx % N_SESSIONS]
        {
            self.current = new_idx;
            tracing::debug!(message = "New session", session = new_idx);
        }
    }

    /// Decrypts a data packet, and stores the decapsulated packet in dst.
    fn handle_data<'a>(
        &mut self,
        packet: PacketData,
        dst: &'a mut [u8],
    ) -> Result<TunnResult<'a>, WireGuardError> {
        let r_idx = packet.receiver_idx as usize;
        let idx = r_idx % N_SESSIONS;

        // Get the (probably) right session
        let decapsulated_packet = {
            let session = self.sessions[idx].as_ref();
            let session = session.ok_or_else(|| {
                tracing::trace!(message = "No current session available", remote_idx = r_idx);
                WireGuardError::NoCurrentSession
            })?;
            session.receive_packet_data(packet, dst)?
        };

        self.set_current_session(r_idx);

        self.timer_tick(TimerName::TimeLastPacketReceived);

        Ok(self.validate_decapsulated_packet(decapsulated_packet))
    }

    /// Formats a new handshake initiation message and store it in dst. If force_resend is true will send
    /// a new handshake, even if a handshake is already in progress (for example when a handshake times out)
    pub fn format_handshake_initiation<'a>(
        &mut self,
        dst: &'a mut [u8],
        force_resend: bool,
    ) -> TunnResult<'a> {
        self.catch_up_timers();
        self.expire_old_attempt();
        if self.handshake.is_in_progress() && !force_resend {
            return TunnResult::Done;
        }

        if self.handshake.is_expired() {
            self.timers.clear();
        }

        let starting_new_handshake = !self.handshake.is_in_progress();

        match self.handshake.format_handshake_initiation(dst) {
            Ok(packet) => {
                tracing::debug!("Sending handshake_initiation");

                if starting_new_handshake {
                    self.timer_tick(TimerName::TimeLastHandshakeStarted);
                }
                self.timer_tick(TimerName::TimeLastPacketSent);
                TunnResult::WriteToNetwork(packet)
            }
            Err(e) => TunnResult::Err(e),
        }
    }

    /// Check if an IP packet is v4 or v6, truncate to the length indicated by the length field
    /// Returns the truncated packet and the source IP as TunnResult
    fn validate_decapsulated_packet<'a>(&mut self, packet: &'a mut [u8]) -> TunnResult<'a> {
        let (computed_len, src_ip_address) = match packet.len() {
            0 => return TunnResult::Done, // This is keepalive, and not an error
            _ if packet[0] >> 4 == 4 && packet.len() >= IPV4_MIN_HEADER_SIZE => {
                let len_bytes: [u8; IP_LEN_SZ] = packet[IPV4_LEN_OFF..IPV4_LEN_OFF + IP_LEN_SZ]
                    .try_into()
                    .unwrap();
                let addr_bytes: [u8; IPV4_IP_SZ] = packet
                    [IPV4_SRC_IP_OFF..IPV4_SRC_IP_OFF + IPV4_IP_SZ]
                    .try_into()
                    .unwrap();
                (
                    u16::from_be_bytes(len_bytes) as usize,
                    IpAddr::from(addr_bytes),
                )
            }
            _ if packet[0] >> 4 == 6 && packet.len() >= IPV6_MIN_HEADER_SIZE => {
                let len_bytes: [u8; IP_LEN_SZ] = packet[IPV6_LEN_OFF..IPV6_LEN_OFF + IP_LEN_SZ]
                    .try_into()
                    .unwrap();
                let addr_bytes: [u8; IPV6_IP_SZ] = packet
                    [IPV6_SRC_IP_OFF..IPV6_SRC_IP_OFF + IPV6_IP_SZ]
                    .try_into()
                    .unwrap();
                (
                    u16::from_be_bytes(len_bytes) as usize + IPV6_MIN_HEADER_SIZE,
                    IpAddr::from(addr_bytes),
                )
            }
            _ => return TunnResult::Err(WireGuardError::InvalidPacket),
        };

        if computed_len > packet.len() {
            return TunnResult::Err(WireGuardError::InvalidPacket);
        }

        self.timer_tick(TimerName::TimeLastDataPacketReceived);
        self.rx_bytes += computed_len;

        match src_ip_address {
            IpAddr::V4(addr) => TunnResult::WriteToTunnelV4(&mut packet[..computed_len], addr),
            IpAddr::V6(addr) => TunnResult::WriteToTunnelV6(&mut packet[..computed_len], addr),
        }
    }

    /// Get a packet from the queue, and try to encapsulate it
    fn send_queued_packet<'a>(&mut self, dst: &'a mut [u8]) -> TunnResult<'a> {
        if let Some(packet) = self.dequeue_packet() {
            match self.encapsulate(&packet, dst) {
                TunnResult::Err(_) => {
                    // On error, return packet to the queue
                    self.requeue_packet(packet);
                }
                r => return r,
            }
        }
        TunnResult::Done
    }

    /// Push packet to the back of the queue
    fn queue_packet(&mut self, packet: &[u8]) {
        if self.packet_queue.len() < MAX_QUEUE_DEPTH {
            // Drop if too many are already in queue
            self.packet_queue.push_back(packet.to_vec());
        }
    }

    /// Push packet to the front of the queue
    fn requeue_packet(&mut self, packet: Vec<u8>) {
        if self.packet_queue.len() < MAX_QUEUE_DEPTH {
            // Drop if too many are already in queue
            self.packet_queue.push_front(packet);
        }
    }

    fn dequeue_packet(&mut self) -> Option<Vec<u8>> {
        self.packet_queue.pop_front()
    }

    fn estimate_loss(&self) -> f32 {
        let session_idx = self.current;

        let mut weight = 9.0;
        let mut cur_avg = 0.0;
        let mut total_weight = 0.0;

        for i in 0..N_SESSIONS {
            if let Some(ref session) = self.sessions[(session_idx.wrapping_sub(i)) % N_SESSIONS] {
                let (expected, received) = session.current_packet_cnt();

                let loss = if expected == 0 {
                    0.0
                } else {
                    1.0 - received as f32 / expected as f32
                };

                cur_avg += loss * weight;
                total_weight += weight;
                weight /= 3.0;
            }
        }

        if total_weight == 0.0 {
            0.0
        } else {
            cur_avg / total_weight
        }
    }

    /// Return stats from the tunnel:
    /// * Time since last handshake in seconds
    /// * Data bytes sent
    /// * Data bytes received
    /// * Estimated loss
    /// * Last handshake round trip in milliseconds
    pub fn stats(&self) -> (Option<Duration>, usize, usize, f32, Option<u32>) {
        let time = self.time_since_last_handshake();
        let tx_bytes = self.tx_bytes;
        let rx_bytes = self.rx_bytes;
        let loss = self.estimate_loss();
        let rtt = self.handshake.last_rtt;

        (time, tx_bytes, rx_bytes, loss, rtt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock;
    use crate::noise::timers::{KEEPALIVE_TIMEOUT, REKEY_AFTER_TIME, REKEY_TIMEOUT};
    use rand_core::{OsRng, RngCore};

    fn create_two_tuns() -> (Tunn, Tunn) {
        let my_secret_key = x25519_dalek::StaticSecret::random_from_rng(OsRng);
        let my_public_key = x25519_dalek::PublicKey::from(&my_secret_key);
        let my_idx = OsRng.next_u32();

        let their_secret_key = x25519_dalek::StaticSecret::random_from_rng(OsRng);
        let their_public_key = x25519_dalek::PublicKey::from(&their_secret_key);
        let their_idx = OsRng.next_u32();

        let my_tun = Tunn::new(my_secret_key, their_public_key, None, None, my_idx, None);

        let their_tun = Tunn::new(their_secret_key, my_public_key, None, None, their_idx, None);

        (my_tun, their_tun)
    }

    fn create_handshake_init(tun: &mut Tunn) -> Vec<u8> {
        let mut dst = vec![0u8; 2048];
        let handshake_init = tun.format_handshake_initiation(&mut dst, false);
        assert!(matches!(handshake_init, TunnResult::WriteToNetwork(_)));
        let handshake_init = if let TunnResult::WriteToNetwork(sent) = handshake_init {
            sent
        } else {
            unreachable!();
        };

        handshake_init.into()
    }

    fn create_handshake_response(tun: &mut Tunn, handshake_init: &[u8]) -> Vec<u8> {
        let mut dst = vec![0u8; 2048];
        let handshake_resp = tun.decapsulate(None, handshake_init, &mut dst);
        assert!(matches!(handshake_resp, TunnResult::WriteToNetwork(_)));

        let handshake_resp = if let TunnResult::WriteToNetwork(sent) = handshake_resp {
            sent
        } else {
            unreachable!();
        };

        handshake_resp.into()
    }

    fn parse_handshake_resp(tun: &mut Tunn, handshake_resp: &[u8]) -> Vec<u8> {
        let mut dst = vec![0u8; 2048];
        let keepalive = tun.decapsulate(None, handshake_resp, &mut dst);
        assert!(matches!(keepalive, TunnResult::WriteToNetwork(_)));

        let keepalive = if let TunnResult::WriteToNetwork(sent) = keepalive {
            sent
        } else {
            unreachable!();
        };

        keepalive.into()
    }

    fn parse_keepalive(tun: &mut Tunn, keepalive: &[u8]) {
        let mut dst = vec![0u8; 2048];
        let keepalive = tun.decapsulate(None, keepalive, &mut dst);
        assert!(matches!(keepalive, TunnResult::Done));
    }

    fn create_two_tuns_and_handshake() -> (Tunn, Tunn) {
        let (mut my_tun, mut their_tun) = create_two_tuns();
        let init = create_handshake_init(&mut my_tun);
        let resp = create_handshake_response(&mut their_tun, &init);
        let keepalive = parse_handshake_resp(&mut my_tun, &resp);
        parse_keepalive(&mut their_tun, &keepalive);

        (my_tun, their_tun)
    }

    /// An IPv4 UDP datagram 192.168.1.2:5678 -> 192.168.1.3:23 with a
    /// four-byte payload, header checksum included.
    fn create_ipv4_udp_packet() -> Vec<u8> {
        let payload = [0u8, 1, 2, 3];
        let udp_len = 8 + payload.len();
        let total_len = 20 + udp_len;
        let mut packet = Vec::with_capacity(total_len);
        packet.extend_from_slice(&[0x45, 0]);
        packet.extend_from_slice(&(total_len as u16).to_be_bytes());
        packet.extend_from_slice(&[0, 0, 0, 0]); // identification, flags, fragment offset
        packet.extend_from_slice(&[5, 17, 0, 0]); // ttl, protocol UDP, checksum placeholder
        packet.extend_from_slice(&[192, 168, 1, 2]);
        packet.extend_from_slice(&[192, 168, 1, 3]);
        let checksum = {
            let mut sum: u32 = 0;
            for word in packet[..20].chunks(2) {
                sum += u32::from(u16::from_be_bytes([word[0], word[1]]));
            }
            while sum > 0xffff {
                sum = (sum & 0xffff) + (sum >> 16);
            }
            !(sum as u16)
        };
        packet[10..12].copy_from_slice(&checksum.to_be_bytes());
        packet.extend_from_slice(&5678u16.to_be_bytes());
        packet.extend_from_slice(&23u16.to_be_bytes());
        packet.extend_from_slice(&(udp_len as u16).to_be_bytes());
        packet.extend_from_slice(&[0, 0]); // UDP checksum optional over IPv4
        packet.extend_from_slice(&payload);
        assert_eq!(packet.len(), total_len);
        packet
    }

    fn update_timer_results_in_handshake(tun: &mut Tunn) {
        let mut dst = vec![0u8; 2048];
        let result = tun.update_timers(&mut dst);
        assert!(matches!(result, TunnResult::WriteToNetwork(_)));
        let packet_data = if let TunnResult::WriteToNetwork(data) = result {
            data
        } else {
            unreachable!();
        };
        let packet = Tunn::parse_incoming_packet(packet_data).unwrap();
        assert!(matches!(packet, Packet::HandshakeInit(_)));
    }

    #[test]
    fn handshake_stamps_survive_a_clock_jump_on_either_side_of_a_tick() {
        let _clock = clock::test_offset_guard();
        for jump in [6, 89, 91, 121, 185, 541] {
            for tick_before_answer in [false, true] {
                let (mut client, mut peer) = create_two_tuns_and_handshake();
                let mut work = [0u8; 2048];
                let old_session = client.current % N_SESSIONS;
                clock::advance(Duration::from_secs(jump));
                let init = match client.format_handshake_initiation(&mut work, true) {
                    TunnResult::WriteToNetwork(packet) => packet.to_vec(),
                    other => panic!("new initiation at {jump}s: {other:?}"),
                };
                if jump >= 185 {
                    assert!(
                        client.sessions[old_session].is_none(),
                        "old session survived {jump}s catch-up"
                    );
                }
                if jump == 541 {
                    assert!(
                        client.timers[TimerName::TimeSessionEstablished]
                            >= Duration::from_secs(541),
                        "old core was not cleared before the new request"
                    );
                }
                let answer = create_handshake_response(&mut peer, &init);
                if tick_before_answer {
                    assert!(
                        !matches!(client.update_timers(&mut work), TunnResult::Err(_)),
                        "new handshake expired before its answer at {jump}s"
                    );
                }
                let confirmation = parse_handshake_resp(&mut client, &answer);
                parse_keepalive(&mut peer, &confirmation);
                for _ in 0..2 {
                    assert!(
                        !matches!(client.update_timers(&mut work), TunnResult::Err(_)),
                        "new session expired after answer at {jump}s"
                    );
                }
                assert!(!client.is_expired(), "expired after {jump}s jump");
                assert!(
                    client
                        .time_since_last_handshake()
                        .is_some_and(|age| age < Duration::from_secs(5)),
                    "new session has an old stamp after {jump}s jump"
                );
            }
        }
    }

    #[test]
    fn responder_stamps_new_session_after_a_jump() {
        let _clock = clock::test_offset_guard();
        for jump in [6, 89, 91, 121, 185, 541] {
            let (mut client, mut peer) = create_two_tuns_and_handshake();
            let mut work = [0u8; 2048];
            clock::advance(Duration::from_secs(jump));
            let init = create_handshake_init(&mut client);
            let answer = create_handshake_response(&mut peer, &init);
            let confirmation = parse_handshake_resp(&mut client, &answer);
            parse_keepalive(&mut peer, &confirmation);
            for _ in 0..2 {
                assert!(!matches!(peer.update_timers(&mut work), TunnResult::Err(_)));
            }
            assert!(!peer.is_expired(), "responder expired after {jump}s jump");
            assert!(peer
                .time_since_last_handshake()
                .is_some_and(|age| age < Duration::from_secs(5)));
        }
    }

    #[test]
    fn sent_data_after_a_jump_gets_a_fresh_unanswered_packet_window() {
        let _clock = clock::test_offset_guard();
        let (mut client, _) = create_two_tuns_and_handshake();
        let mut work = [0u8; 2048];
        clock::advance(Duration::from_secs(16));
        let packet = create_ipv4_udp_packet();
        assert!(matches!(
            client.encapsulate(&packet, &mut work),
            TunnResult::WriteToNetwork(_)
        ));
        assert!(matches!(client.update_timers(&mut work), TunnResult::Done));
        clock::advance(Duration::from_secs(8));
        assert!(matches!(client.update_timers(&mut work), TunnResult::Done));
        clock::advance(Duration::from_secs(7));
        assert!(matches!(
            client.update_timers(&mut work),
            TunnResult::WriteToNetwork(_)
        ));
    }

    #[test]
    fn unanswered_data_rekeys_fifteen_seconds_after_first_send() {
        let _clock = clock::test_offset_guard();
        let packet = create_ipv4_udp_packet();
        for sends in [vec![0], vec![0, 5, 10, 15], vec![0, 1, 3, 7, 15]] {
            for initiator in [true, false] {
                let (mut client, mut peer) = create_two_tuns_and_handshake();
                let sender = if initiator { &mut client } else { &mut peer };
                let mut work = [0u8; 2048];
                for second in 0..=15 {
                    if sends.contains(&second) {
                        assert!(matches!(
                            sender.encapsulate(&packet, &mut work),
                            TunnResult::WriteToNetwork(_)
                        ));
                    }
                    let initiation = matches!(
                        sender.update_timers(&mut work),
                        TunnResult::WriteToNetwork(bytes) if matches!(Tunn::parse_incoming_packet(bytes), Ok(Packet::HandshakeInit(_)))
                    );
                    assert_eq!(
                        initiation,
                        second == 15,
                        "sends={sends:?} initiator={initiator} second={second}"
                    );
                    if second < 15 {
                        clock::advance(Duration::from_secs(1));
                    }
                }
            }
        }
    }

    #[test]
    fn a_valid_late_answer_can_finish_an_old_attempt_before_a_tick() {
        let _clock = clock::test_offset_guard();
        let (mut client, mut peer) = create_two_tuns();
        let init = create_handshake_init(&mut client);
        clock::advance(Duration::from_secs(91));
        let answer = create_handshake_response(&mut peer, &init);
        let confirmation = parse_handshake_resp(&mut client, &answer);
        parse_keepalive(&mut peer, &confirmation);
        let mut work = [0u8; 2048];
        for _ in 0..2 {
            assert!(!matches!(
                client.update_timers(&mut work),
                TunnResult::Err(_)
            ));
        }
        assert!(client
            .time_since_last_handshake()
            .is_some_and(|age| age >= Duration::from_secs(91)));
    }

    #[test]
    fn a_tick_ends_the_ninety_second_attempt_before_its_late_answer() {
        let _clock = clock::test_offset_guard();
        let (mut client, mut peer) = create_two_tuns();
        let init = create_handshake_init(&mut client);
        clock::advance(Duration::from_secs(91));
        let mut work = [0u8; 2048];
        assert!(matches!(
            client.update_timers(&mut work),
            TunnResult::Err(WireGuardError::ConnectionExpired)
        ));
        let answer = create_handshake_response(&mut peer, &init);
        assert!(matches!(
            client.decapsulate(None, &answer, &mut work),
            TunnResult::Err(_)
        ));
    }

    #[test]
    fn a_new_request_restarts_an_attempt_older_than_ninety_seconds() {
        let _clock = clock::test_offset_guard();
        for force_resend in [false, true] {
            let (mut client, mut peer) = create_two_tuns();
            let _old = create_handshake_init(&mut client);
            clock::advance(Duration::from_secs(91));
            let mut work = [0u8; 2048];
            let new = match client.format_handshake_initiation(&mut work, force_resend) {
                TunnResult::WriteToNetwork(packet) => packet.to_vec(),
                other => panic!("old attempt blocked a new request: {other:?}"),
            };
            assert!(!matches!(
                client.update_timers(&mut work),
                TunnResult::Err(_)
            ));
            let answer = create_handshake_response(&mut peer, &new);
            let confirmation = parse_handshake_resp(&mut client, &answer);
            parse_keepalive(&mut peer, &confirmation);
            assert!(!matches!(
                client.update_timers(&mut work),
                TunnResult::Err(_)
            ));
            assert!(!client.is_expired());
        }
    }

    #[test]
    fn a_plain_tick_still_rekeys_and_eventually_expires() {
        let _clock = clock::test_offset_guard();
        for jump in [119, 185, 530] {
            let (mut client, mut peer) = create_two_tuns_and_handshake();
            let mut work = [0u8; 2048];
            let packet = create_ipv4_udp_packet();
            let sealed = match client.encapsulate(&packet, &mut work) {
                TunnResult::WriteToNetwork(sealed) => sealed.to_vec(),
                other => panic!("send data before rekey: {other:?}"),
            };
            assert!(matches!(
                peer.decapsulate(None, &sealed, &mut work),
                TunnResult::WriteToTunnelV4(..)
            ));
            let reply = match peer.encapsulate(&[], &mut work) {
                TunnResult::WriteToNetwork(reply) => reply.to_vec(),
                other => panic!("answer sent data before rekey: {other:?}"),
            };
            assert!(matches!(
                client.decapsulate(None, &reply, &mut work),
                TunnResult::Done
            ));
            clock::advance(Duration::from_secs(jump));
            if jump == 119 {
                assert!(matches!(client.update_timers(&mut work), TunnResult::Done));
                clock::advance(Duration::from_secs(1));
            }
            assert!(
                matches!(
                    client.update_timers(&mut work),
                    TunnResult::WriteToNetwork(_)
                ),
                "plain tick did not rekey at {jump}s"
            );
        }
        let (mut client, _) = create_two_tuns_and_handshake();
        let mut work = [0u8; 2048];
        clock::advance(Duration::from_secs(541));
        assert!(matches!(
            client.update_timers(&mut work),
            TunnResult::Err(WireGuardError::ConnectionExpired)
        ));
        assert!(client.is_expired());
    }

    #[test]
    fn create_two_tunnels_linked_to_eachother() {
        let (_my_tun, _their_tun) = create_two_tuns();
    }

    #[test]
    fn handshake_init() {
        let (mut my_tun, _their_tun) = create_two_tuns();
        let init = create_handshake_init(&mut my_tun);
        let packet = Tunn::parse_incoming_packet(&init).unwrap();
        assert!(matches!(packet, Packet::HandshakeInit(_)));
    }

    #[test]
    fn handshake_init_and_response() {
        let (mut my_tun, mut their_tun) = create_two_tuns();
        let init = create_handshake_init(&mut my_tun);
        let resp = create_handshake_response(&mut their_tun, &init);
        let packet = Tunn::parse_incoming_packet(&resp).unwrap();
        assert!(matches!(packet, Packet::HandshakeResponse(_)));
    }

    #[test]
    fn full_handshake() {
        let (mut my_tun, mut their_tun) = create_two_tuns();
        let init = create_handshake_init(&mut my_tun);
        let resp = create_handshake_response(&mut their_tun, &init);
        let keepalive = parse_handshake_resp(&mut my_tun, &resp);
        let packet = Tunn::parse_incoming_packet(&keepalive).unwrap();
        assert!(matches!(packet, Packet::PacketData(_)));
    }

    #[test]
    fn full_handshake_plus_timers() {
        let (mut my_tun, mut their_tun) = create_two_tuns_and_handshake();
        // Time has not yet advanced so their is nothing to do
        assert!(matches!(my_tun.update_timers(&mut []), TunnResult::Done));
        assert!(matches!(their_tun.update_timers(&mut []), TunnResult::Done));
    }

    #[test]
    fn new_handshake_after_two_mins() {
        let _guard = clock::test_offset_guard();
        let (mut my_tun, mut their_tun) = create_two_tuns_and_handshake();
        let mut my_dst = [0u8; 1024];

        // Advance time 1 second and "send" 1 packet so that we send a handshake
        // after the timeout
        clock::advance(Duration::from_secs(1));
        assert!(matches!(their_tun.update_timers(&mut []), TunnResult::Done));
        assert!(matches!(
            my_tun.update_timers(&mut my_dst),
            TunnResult::Done
        ));
        let sent_packet_buf = create_ipv4_udp_packet();
        let data = my_tun.encapsulate(&sent_packet_buf, &mut my_dst);
        assert!(matches!(data, TunnResult::WriteToNetwork(_)));

        //Advance to timeout
        clock::advance(REKEY_AFTER_TIME);
        assert!(matches!(their_tun.update_timers(&mut []), TunnResult::Done));
        update_timer_results_in_handshake(&mut my_tun);
    }

    #[test]
    fn persistent_keepalives_rekey_idle_sessions_without_payload() {
        let _clock = clock::test_offset_guard();
        let (mut client, mut peer) = create_two_tuns();
        client.timers = Timers::new(Some(25), true);
        let mut work = [0u8; 2048];
        let mut keepalives = 0;
        let mut handshakes = Vec::new();
        let mut missing = Vec::new();
        for second in 1..=650 {
            clock::advance(Duration::from_secs(1));
            for from_client in [true, false] {
                let result = if from_client {
                    client.update_timers(&mut work)
                } else {
                    peer.update_timers(&mut work)
                };
                let mut packet = match result {
                    TunnResult::WriteToNetwork(packet) => Some(packet.to_vec()),
                    TunnResult::Done => None,
                    other => panic!("healthy idle timer at {second}: {other:?}"),
                };
                let mut from_client = from_client;
                while let Some(bytes) = packet {
                    if from_client && bytes[0] == 1 {
                        handshakes.push(second);
                    }
                    if from_client && bytes[0] == 4 {
                        assert_eq!(bytes.len(), 32);
                        keepalives += 1;
                    }
                    let target = if from_client { &mut peer } else { &mut client };
                    packet = match target.decapsulate(None, &bytes, &mut work) {
                        TunnResult::WriteToNetwork(packet) => Some(packet.to_vec()),
                        TunnResult::Done => None,
                        other => panic!("healthy peer accepts protocol packet: {other:?}"),
                    };
                    from_client = !from_client;
                }
            }
            if second >= 25 && client.time_since_last_handshake().is_none() {
                missing.push(second);
            }
        }
        assert!(keepalives >= 20, "idle keepalives must reach the peer");
        assert!(
            missing.is_empty(),
            "healthy idle keepalives must keep the session live: {missing:?}"
        );
        assert!(
            handshakes.len() >= 5,
            "idle keepalives must renew the session every two minutes: {handshakes:?}"
        );
        for pair in handshakes.windows(2) {
            assert!(
                (120..=145).contains(&(pair[1] - pair[0])),
                "rekey at the first due keepalive after two minutes: {handshakes:?}"
            );
        }
    }

    #[test]
    fn persistent_keepalive_rekey_requires_an_old_initiator_session() {
        let _clock = clock::test_offset_guard();
        for (is_initiator, age, keepalive, expected_type) in [
            (true, 119, Some(25), Some(4)),
            (true, 120, Some(25), Some(1)),
            (false, 120, Some(25), Some(4)),
            (true, 120, None, None),
        ] {
            let (mut client, mut peer) = create_two_tuns();
            client.timers = Timers::new(keepalive, true);
            peer.timers = Timers::new(keepalive, true);
            let mut work = [0u8; 2048];
            clock::advance(Duration::from_secs(1));
            assert!(matches!(client.update_timers(&mut work), TunnResult::Done));
            assert!(matches!(peer.update_timers(&mut work), TunnResult::Done));
            let init = create_handshake_init(&mut client);
            let response = create_handshake_response(&mut peer, &init);
            let confirmation = parse_handshake_resp(&mut client, &response);
            parse_keepalive(&mut peer, &confirmation);
            clock::advance(Duration::from_secs(age));
            let side = if is_initiator { &mut client } else { &mut peer };
            let emitted = match side.update_timers(&mut work) {
                TunnResult::WriteToNetwork(packet) => Some(packet[0]),
                TunnResult::Done => None,
                other => panic!("a live idle timer: {other:?}"),
            };
            assert_eq!(
                emitted, expected_type,
                "initiator={is_initiator}, age={age}, keepalive={keepalive:?}"
            );
        }
    }

    /// The initiator whose first exchange follows establishment without
    /// a timer tick still rekeys at REKEY_AFTER_TIME. chan's connect queues
    /// the SYN before the handshake and sends it when the session is up.
    /// Each packet stamps at its own caught-up time, and data sent on this
    /// session counts for rekey. The passive keepalive is sent at ten
    /// seconds before the rekey, as in a real idle hold.
    #[test]
    fn rekey_after_two_mins_when_the_first_exchange_follows_establishment() {
        let _guard = clock::test_offset_guard();
        let (mut my_tun, mut their_tun) = create_two_tuns_and_handshake();
        let mut my_dst = [0u8; 1024];
        let mut their_dst = [0u8; 1024];
        // No tick between the handshake and the first exchange.
        exchange_within_one_tick(&mut my_tun, &mut their_tun);

        clock::advance(KEEPALIVE_TIMEOUT);
        let TunnResult::WriteToNetwork(keepalive) = my_tun.update_timers(&mut my_dst) else {
            panic!("the receiver of the last data packet owes a keepalive")
        };
        assert_eq!(keepalive.len(), 32, "a keepalive carries no payload");
        // The peer hears it, so it has no unanswered send to re-handshake for.
        assert!(matches!(
            their_tun.decapsulate(None, keepalive, &mut their_dst),
            TunnResult::Done
        ));
        assert!(matches!(
            their_tun.update_timers(&mut their_dst),
            TunnResult::Done
        ));

        clock::advance(REKEY_AFTER_TIME - KEEPALIVE_TIMEOUT);
        assert!(matches!(
            their_tun.update_timers(&mut their_dst),
            TunnResult::Done
        ));
        update_timer_results_in_handshake(&mut my_tun);
    }

    /// A data packet and the peer's answer are exchanged without a timer
    /// tick between them; each packet still stamps when the core handles it.
    fn exchange_within_one_tick(my_tun: &mut Tunn, their_tun: &mut Tunn) {
        let mut my_dst = [0u8; 1024];
        let mut their_dst = [0u8; 1024];
        let packet = create_ipv4_udp_packet();
        let TunnResult::WriteToNetwork(sent) = my_tun.encapsulate(&packet, &mut my_dst) else {
            panic!("a session is up")
        };
        assert!(matches!(
            their_tun.decapsulate(None, sent, &mut their_dst),
            TunnResult::WriteToTunnelV4(..)
        ));
        let TunnResult::WriteToNetwork(reply) = their_tun.encapsulate(&packet, &mut their_dst)
        else {
            panic!("a session is up")
        };
        assert!(matches!(
            my_tun.decapsulate(None, reply, &mut my_dst),
            TunnResult::WriteToTunnelV4(..)
        ));
    }

    /// The side that received the last data packet owes a keepalive ten
    /// seconds later even when its own send and the answer share a tick;
    /// a kernel peer that never gets it re-handshakes five seconds after.
    #[test]
    fn passive_keepalive_after_an_answer_within_the_same_tick() {
        let _guard = clock::test_offset_guard();
        let (mut my_tun, mut their_tun) = create_two_tuns_and_handshake();
        let mut my_dst = [0u8; 1024];
        let mut their_dst = [0u8; 1024];
        clock::advance(Duration::from_secs(1));
        assert!(matches!(
            my_tun.update_timers(&mut my_dst),
            TunnResult::Done
        ));
        assert!(matches!(
            their_tun.update_timers(&mut their_dst),
            TunnResult::Done
        ));
        exchange_within_one_tick(&mut my_tun, &mut their_tun);

        clock::advance(KEEPALIVE_TIMEOUT);
        let TunnResult::WriteToNetwork(keepalive) = my_tun.update_timers(&mut my_dst) else {
            panic!("the receiver of the last data packet owes a keepalive")
        };
        assert!(matches!(
            Tunn::parse_incoming_packet(keepalive).unwrap(),
            Packet::PacketData(_)
        ));
        assert_eq!(keepalive.len(), 32, "a keepalive carries no payload");
        // The side that sent last owes nothing yet.
        assert!(matches!(
            their_tun.update_timers(&mut their_dst),
            TunnResult::Done
        ));
    }

    /// The side that sent the last data packet and heard nothing back for
    /// fifteen seconds starts a new handshake without requiring a tick
    /// between the send and the earlier exchange.
    #[test]
    fn new_handshake_after_an_unanswered_send_within_the_same_tick() {
        let _guard = clock::test_offset_guard();
        let (mut my_tun, mut their_tun) = create_two_tuns_and_handshake();
        let mut my_dst = [0u8; 1024];
        let mut their_dst = [0u8; 1024];
        clock::advance(Duration::from_secs(1));
        assert!(matches!(
            my_tun.update_timers(&mut my_dst),
            TunnResult::Done
        ));
        assert!(matches!(
            their_tun.update_timers(&mut their_dst),
            TunnResult::Done
        ));
        exchange_within_one_tick(&mut my_tun, &mut their_tun);

        clock::advance(KEEPALIVE_TIMEOUT + REKEY_TIMEOUT);
        update_timer_results_in_handshake(&mut their_tun);
    }

    #[test]
    fn handshake_no_resp_rekey_timeout() {
        let _guard = clock::test_offset_guard();
        let (mut my_tun, _their_tun) = create_two_tuns();

        let init = create_handshake_init(&mut my_tun);
        let packet = Tunn::parse_incoming_packet(&init).unwrap();
        assert!(matches!(packet, Packet::HandshakeInit(_)));

        clock::advance(REKEY_TIMEOUT);
        update_timer_results_in_handshake(&mut my_tun)
    }

    #[test]
    fn one_ip_packet() {
        let (mut my_tun, mut their_tun) = create_two_tuns_and_handshake();
        let mut my_dst = [0u8; 1024];
        let mut their_dst = [0u8; 1024];

        let sent_packet_buf = create_ipv4_udp_packet();

        let data = my_tun.encapsulate(&sent_packet_buf, &mut my_dst);
        assert!(matches!(data, TunnResult::WriteToNetwork(_)));
        let data = if let TunnResult::WriteToNetwork(sent) = data {
            sent
        } else {
            unreachable!();
        };

        let data = their_tun.decapsulate(None, data, &mut their_dst);
        assert!(matches!(data, TunnResult::WriteToTunnelV4(..)));
        let recv_packet_buf = if let TunnResult::WriteToTunnelV4(recv, _addr) = data {
            recv
        } else {
            unreachable!();
        };
        assert_eq!(sent_packet_buf, recv_packet_buf);
    }

    #[test]
    fn preshared_key_must_match() {
        let my_secret_key = x25519_dalek::StaticSecret::random_from_rng(OsRng);
        let my_public_key = x25519_dalek::PublicKey::from(&my_secret_key);
        let their_secret_key = x25519_dalek::StaticSecret::random_from_rng(OsRng);
        let their_public_key = x25519_dalek::PublicKey::from(&their_secret_key);

        let mut my_tun = Tunn::new(
            my_secret_key,
            their_public_key,
            Some([7u8; 32]),
            None,
            1,
            None,
        );
        let mut their_tun = Tunn::new(
            their_secret_key,
            my_public_key,
            Some([8u8; 32]),
            None,
            2,
            None,
        );

        let init = create_handshake_init(&mut my_tun);
        let resp = create_handshake_response(&mut their_tun, &init);
        let mut dst = vec![0u8; 2048];
        assert!(matches!(
            my_tun.decapsulate(None, &resp, &mut dst),
            TunnResult::Err(WireGuardError::InvalidAeadTag)
        ));
    }

    /// The answer to the first initiation arrives just after the
    /// five-second retry left, then the answer to the retry. A kernel
    /// responder drops the unconfirmed key pair of the first initiation
    /// when it answers the second, so only the second answer names a
    /// session both ends hold.
    #[test]
    fn answer_to_the_retry_is_accepted_after_the_answer_to_the_previous_initiation() {
        let _clock = clock::test_offset_guard();
        let (mut client, mut peer) = create_two_tuns();
        let mut work = [0u8; 2048];
        let first = create_handshake_init(&mut client);
        // The driver's note of a successful send, for both initiations.
        client.note_initiation_sent(
            u32::from_le_bytes(first[4..8].try_into().unwrap()),
            clock::Instant::now(),
        );
        clock::advance(Duration::from_millis(5200));
        let second = match client.update_timers(&mut work) {
            TunnResult::WriteToNetwork(retry) if is_initiation(retry) => retry.to_vec(),
            other => panic!("no retry at 5.2 s: {other:?}"),
        };
        client.note_initiation_sent(
            u32::from_le_bytes(second[4..8].try_into().unwrap()),
            clock::Instant::now(),
        );
        let answer1 = create_handshake_response(&mut peer, &first);
        let answer2 = create_handshake_response(&mut peer, &second);
        clock::advance(Duration::from_millis(100));
        let _confirmation1 = parse_handshake_resp(&mut client, &answer1);
        let second_result = match client.decapsulate(None, &answer2, &mut work) {
            TunnResult::WriteToNetwork(_) => "accepted".to_string(),
            TunnResult::Err(error) => format!("refused ({error:?})"),
            _ => "something else".to_string(),
        };
        let data = match client.encapsulate(&create_ipv4_udp_packet(), &mut work) {
            TunnResult::WriteToNetwork(packet) => packet.to_vec(),
            other => panic!("client data: {other:?}"),
        };
        let session = if data[4..8] == answer2[4..8] {
            "the retry"
        } else if data[4..8] == answer1[4..8] {
            "the first initiation"
        } else {
            "neither"
        };
        let text = format!(
            "late-first-answer: answer to the retry after the first answer was accepted: {second_result}; the client then sends on the session of {session}"
        );

        assert!(session == "the retry", "{text}");
    }

    #[test]
    fn a_copy_does_not_change_the_initiators_session_date() {
        let _clock = clock::test_offset_guard();
        let (mut client, mut peer) = create_two_tuns();
        let first = create_handshake_init(&mut client);
        let index = u32::from_le_bytes(first[4..8].try_into().unwrap());
        client.note_initiation_sent(index, clock::Instant::now());
        clock::advance(Duration::from_secs(10));
        client.note_initiation_sent(index, clock::Instant::now());
        let answer = create_handshake_response(&mut peer, &first);
        let _ = parse_handshake_resp(&mut client, &answer);
        assert!(client.time_since_last_handshake().unwrap() >= Duration::from_secs(10));
    }

    #[test]
    fn an_initiation_older_than_the_attempt_limit_is_not_adoptable() {
        let _clock = clock::test_offset_guard();
        let (mut client, _) = create_two_tuns();
        let first = create_handshake_init(&mut client);
        let index = u32::from_le_bytes(first[4..8].try_into().unwrap());
        client.note_initiation_sent(index, clock::Instant::now());
        clock::advance(Duration::from_secs(89));
        assert!(client.can_adopt_initiation());
        clock::advance(Duration::from_secs(2));
        assert!(!client.can_adopt_initiation());
    }

    fn is_initiation(packet: &[u8]) -> bool {
        packet.len() == 148 && packet[..4] == [1, 0, 0, 0]
    }

    /// Seconds from the first send until `sender` asks for a new handshake,
    /// with data sealed at the whole seconds in `sends`, a tick every
    /// 250 ms, and nothing ever received.
    fn first_initiation(sender: &mut Tunn, sends: &[u64], limit: u64) -> Option<f64> {
        let mut work = [0u8; 2048];
        let packet = create_ipv4_udp_packet();
        for quarter in 0..limit * 4 {
            if quarter % 4 == 0 && sends.contains(&(quarter / 4)) {
                let initiated = match sender.encapsulate(&packet, &mut work) {
                    TunnResult::WriteToNetwork(out) => is_initiation(out),
                    other => panic!("send at {}s: {other:?}", quarter / 4),
                };
                if initiated {
                    return Some(quarter as f64 / 4.0);
                }
            }
            clock::advance(Duration::from_millis(250));
            let initiated = match sender.update_timers(&mut work) {
                TunnResult::WriteToNetwork(out) => is_initiation(out),
                TunnResult::Err(error) => panic!("tick {quarter}: {error:?}"),
                _ => false,
            };
            if initiated {
                return Some((quarter + 1) as f64 / 4.0);
            }
        }
        None
    }

    #[test]
    fn unanswered_data_is_noticed_in_fifteen_seconds_while_sends_continue() {
        let _clock = clock::test_offset_guard();
        let patterns: Vec<(&str, Vec<u64>)> = vec![
            ("single", vec![0]),
            ("every-5s", (0..200).step_by(5).collect()),
            ("every-10s", (0..200).step_by(10).collect()),
            ("backoff-1-2-4-8-16-32", vec![0, 1, 3, 7, 15, 31, 63, 127]),
        ];
        let mut report = Vec::new();
        let mut late = 0;
        for (name, sends) in &patterns {
            for initiator in [true, false] {
                let (mut a, mut b) = create_two_tuns_and_handshake();
                let sender = if initiator { &mut a } else { &mut b };
                let at = first_initiation(sender, sends, 200);
                if !at.is_some_and(|seconds| seconds <= 15.5) {
                    late += 1;
                }
                let role = if initiator { "initiator" } else { "responder" };
                report.push(format!("{name}/{role}={at:?}"));
            }
        }
        let report = report.join(" ");

        assert_eq!(late, 0, "unanswered-data first initiation (s): {report}");
    }

    #[test]
    fn session_from_a_late_answer_to_the_previous_initiation_survives_the_next_tick() {
        let _clock = clock::test_offset_guard();
        let (mut client, mut peer) = create_two_tuns();
        let mut work = [0u8; 2048];
        let first = create_handshake_init(&mut client);
        clock::advance(Duration::from_millis(89_500));
        let retried = match client.update_timers(&mut work) {
            TunnResult::WriteToNetwork(retry) => is_initiation(retry),
            other => panic!("no retry at 89.5 s: {other:?}"),
        };
        assert!(retried, "the tick at 89.5 s sent something else");
        clock::advance(Duration::from_millis(600));
        let answer = create_handshake_response(&mut peer, &first);
        let confirmation = parse_handshake_resp(&mut client, &answer);
        parse_keepalive(&mut peer, &confirmation);
        let age_at_accept = client.time_since_last_handshake();
        assert!(
            age_at_accept.is_some(),
            "the late answer installed no session"
        );
        let tick_error = matches!(client.update_timers(&mut work), TunnResult::Err(_));
        let age_after = client.time_since_last_handshake();
        let expired = client.is_expired();

        assert!(
            !tick_error && age_after.is_some() && !expired,
            "previous-answer: accepted age={age_at_accept:?}; next tick error={tick_error} session={age_after:?} expired={expired}"
        );
    }

    #[test]
    fn queued_packet_leaves_on_the_session_a_late_previous_answer_installs() {
        let _clock = clock::test_offset_guard();
        let (mut client, mut peer) = create_two_tuns();
        let mut work = [0u8; 2048];
        let packet = create_ipv4_udp_packet();
        let first = match client.encapsulate(&packet, &mut work) {
            TunnResult::WriteToNetwork(out) => out.to_vec(),
            other => panic!("no initiation for the queued packet: {other:?}"),
        };
        assert!(is_initiation(&first));
        assert_eq!(client.queued_packets(), 1);
        clock::advance(Duration::from_millis(89_500));
        assert!(matches!(
            client.update_timers(&mut work),
            TunnResult::WriteToNetwork(_)
        ));
        clock::advance(Duration::from_millis(600));
        let answer = create_handshake_response(&mut peer, &first);
        let _confirmation = parse_handshake_resp(&mut client, &answer);
        let released = match client.decapsulate(None, &[], &mut work) {
            TunnResult::WriteToNetwork(out) => {
                if is_initiation(out) {
                    "a new initiation"
                } else if out.len() >= 32 && out[..4] == [4, 0, 0, 0] {
                    "the sealed packet"
                } else {
                    "something else"
                }
            }
            TunnResult::Done => "nothing",
            other => panic!("queue release: {other:?}"),
        };
        let session = client.time_since_last_handshake();
        let expired = client.is_expired();

        assert!(
            released == "the sealed packet" && session.is_some() && !expired,
            "previous-answer queue: released {released}; session={session:?} expired={expired} queued={}",
            client.queued_packets()
        );
    }

    #[test]
    fn incoming_data_rejects_a_session_older_than_180_seconds_before_authentication() {
        let _clock = clock::test_offset_guard();
        let (mut client, mut peer) = create_two_tuns_and_handshake();
        let mut work = [0u8; 2048];
        let data = match peer.encapsulate(&create_ipv4_udp_packet(), &mut work) {
            TunnResult::WriteToNetwork(packet) => packet.to_vec(),
            other => panic!("peer data: {other:?}"),
        };
        clock::advance(Duration::from_secs(181));
        assert!(matches!(
            client.decapsulate(None, &data, &mut work),
            TunnResult::Err(WireGuardError::NoCurrentSession)
        ));
        assert!(client.time_since_last_handshake().is_none());
    }

    #[test]
    fn cookie_reply_catches_up_core_expiry_before_stamping_its_receive() {
        let _clock = clock::test_offset_guard();
        let (mut client, mut peer) = create_two_tuns();
        let init = create_handshake_init(&mut client);
        let mut work = [0u8; 2048];
        let mut cookie = None;
        for _ in 0..12 {
            if let TunnResult::WriteToNetwork(packet) =
                peer.decapsulate(Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), &init, &mut work)
            {
                if matches!(
                    Tunn::parse_incoming_packet(packet),
                    Ok(Packet::PacketCookieReply(_))
                ) {
                    cookie = Some(packet.to_vec());
                    break;
                }
            }
        }
        let cookie = cookie.expect("rate limiter issued no cookie reply");
        clock::advance(Duration::from_secs(541));
        let _ = client.decapsulate(None, &cookie, &mut work);
        assert!(client.is_expired(), "cookie receive skipped core expiry");
    }

    #[test]
    fn response_after_core_expiry_is_rejected_before_authentication() {
        let _clock = clock::test_offset_guard();
        let (mut client, mut peer) = create_two_tuns();
        let init = create_handshake_init(&mut client);
        let answer = create_handshake_response(&mut peer, &init);
        clock::advance(Duration::from_secs(541));
        let mut work = [0u8; 2048];
        assert!(matches!(
            client.decapsulate(None, &answer, &mut work),
            TunnResult::Err(WireGuardError::UnexpectedPacket)
        ));
        assert!(client.is_expired());
    }

    #[test]
    fn sent_retry_survives_the_tick_after_a_late_previous_answer() {
        let _clock = clock::test_offset_guard();
        let (mut client, mut peer) = create_two_tuns();
        let mut work = [0u8; 2048];
        let first = create_handshake_init(&mut client);
        let index = u32::from_le_bytes(first[4..8].try_into().unwrap());
        client.note_initiation_sent(index, clock::Instant::now());
        clock::advance(Duration::from_millis(89_500));
        let retry = match client.update_timers(&mut work) {
            TunnResult::WriteToNetwork(bytes) if is_initiation(bytes) => bytes.to_vec(),
            other => panic!("no retry: {other:?}"),
        };
        let retry_index = u32::from_le_bytes(retry[4..8].try_into().unwrap());
        client.note_initiation_sent(retry_index, clock::Instant::now());
        clock::advance(Duration::from_millis(100));
        let answer = create_handshake_response(&mut peer, &first);
        let _ = parse_handshake_resp(&mut client, &answer);
        clock::advance(Duration::from_millis(600));
        assert!(!matches!(
            client.update_timers(&mut work),
            TunnResult::Err(_)
        ));
        assert!(client.time_since_last_handshake().is_some());
        assert!(!client.is_expired());
    }

    #[test]
    fn unsent_retry_is_discarded_by_the_previous_answer() {
        let _clock = clock::test_offset_guard();
        let (mut client, mut peer) = create_two_tuns();
        let mut work = [0u8; 2048];
        let first = create_handshake_init(&mut client);
        let index = u32::from_le_bytes(first[4..8].try_into().unwrap());
        client.note_initiation_sent(index, clock::Instant::now());
        clock::advance(Duration::from_millis(5200));
        assert!(matches!(
            client.update_timers(&mut work),
            TunnResult::WriteToNetwork(_)
        ));
        let answer = create_handshake_response(&mut peer, &first);
        let _ = parse_handshake_resp(&mut client, &answer);
        assert!(!client.initiator_attempt_in_progress());
        for _ in 0..80 {
            clock::advance(Duration::from_millis(250));
            assert!(
                !matches!(client.update_timers(&mut work), TunnResult::WriteToNetwork(bytes) if is_initiation(bytes))
            );
        }
    }

    #[test]
    fn newest_unanswered_initiation_uses_only_confirmed_sends_in_both_slots() {
        let _clock = clock::test_offset_guard();
        let (mut client, mut peer) = create_two_tuns();
        let mut work = [0u8; 2048];
        assert!(client.newest_unanswered_initiation().is_none());
        let first = create_handshake_init(&mut client);
        assert!(client.newest_unanswered_initiation().is_none());
        let first_sent = clock::Instant::now();
        client.note_initiation_sent(
            u32::from_le_bytes(first[4..8].try_into().unwrap()),
            first_sent,
        );
        assert_eq!(client.newest_unanswered_initiation(), Some(first_sent));
        clock::advance(Duration::from_millis(5200));
        let retry = match client.format_handshake_initiation(&mut work, true) {
            TunnResult::WriteToNetwork(bytes) => bytes.to_vec(),
            other => panic!("retry: {other:?}"),
        };
        assert_eq!(client.newest_unanswered_initiation(), Some(first_sent));
        let retry_sent = clock::Instant::now();
        client.note_initiation_sent(
            u32::from_le_bytes(retry[4..8].try_into().unwrap()),
            retry_sent,
        );
        assert_eq!(client.newest_unanswered_initiation(), Some(retry_sent));
        clock::advance(Duration::from_millis(300));
        let peer_init = create_handshake_init(&mut peer);
        let _ = create_handshake_response(&mut client, &peer_init);
        assert!(!client.initiator_attempt_in_progress());
        assert_eq!(client.newest_unanswered_initiation(), Some(retry_sent));
        let answer = create_handshake_response(&mut peer, &retry);
        let _ = parse_handshake_resp(&mut client, &answer);
        assert!(client.newest_unanswered_initiation().is_none());
    }
}
