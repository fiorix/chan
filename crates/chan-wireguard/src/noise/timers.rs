// Copyright (c) 2019 Cloudflare, Inc. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

use super::errors::WireGuardError;
use crate::clock::Instant;
use crate::noise::{Tunn, TunnResult};
use std::mem;
use std::ops::{Index, IndexMut};

use std::time::Duration;

// Some constants, represent time in seconds
// https://www.wireguard.com/papers/wireguard.pdf#page=14
pub(crate) const REKEY_AFTER_TIME: Duration = Duration::from_secs(120);
const REJECT_AFTER_TIME: Duration = Duration::from_secs(180);
pub(crate) const REKEY_ATTEMPT_TIME: Duration = Duration::from_secs(90);
pub(crate) const REKEY_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);
const COOKIE_EXPIRATION_TIME: Duration = Duration::from_secs(120);

#[derive(Debug)]
pub enum TimerName {
    /// Current time, caught up before packet and timer handling
    TimeCurrent,
    /// Time from which the last established session is aged
    TimeSessionEstablished,
    /// Time the last attempt for a new handshake began
    TimeLastHandshakeStarted,
    /// Time we last received and authenticated a packet
    TimeLastPacketReceived,
    /// Time we last send a packet
    TimeLastPacketSent,
    /// Time we last received and authenticated a DATA packet
    TimeLastDataPacketReceived,
    /// Time we last send a DATA packet
    TimeLastDataPacketSent,
    /// Time the first unanswered DATA packet was sent
    TimeFirstUnansweredDataSent,
    /// Time we last received a cookie
    TimeCookieReceived,
    /// Time we last sent persistent keepalive
    TimePersistentKeepalive,
    Top,
}

use self::TimerName::*;

/// Core timer and handshake quiescence state exposed for tests.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct TimerState {
    pub(crate) handshake_in_progress: bool,
    pub(crate) want_handshake: bool,
    pub(crate) want_keepalive: bool,
    pub(crate) sent_data_on_session: bool,
    pub(crate) since_last_packet_sent: Duration,
    time_started: Instant,
    last_tick: Duration,
}

#[cfg(test)]
impl TimerState {
    /// Whether `Tunn::update_timers` ran at or after `at`.
    pub(crate) fn ticked_through(self, at: Instant) -> bool {
        self.last_tick >= at.duration_since(self.time_started)
    }
}

#[derive(Debug)]
pub struct Timers {
    /// Is the owner of the timer the initiator or the responder for the last handshake?
    is_initiator: bool,
    /// Start time of the tunnel
    time_started: Instant,
    timers: [Duration; TimerName::Top as usize],
    #[cfg(test)]
    last_tick: Duration,
    pub(super) session_timers: [Duration; super::N_SESSIONS],
    /// Did we receive data without sending anything back?
    want_keepalive: bool,
    /// Did we send data without hearing back?
    want_handshake: bool,
    persistent_keepalive: usize,
    /// Should this timer call reset rr function (if not a shared rr instance)
    pub(super) should_reset_rr: bool,
}

impl Timers {
    pub(super) fn new(persistent_keepalive: Option<u16>, reset_rr: bool) -> Timers {
        Timers {
            is_initiator: false,
            time_started: Instant::now(),
            timers: Default::default(),
            #[cfg(test)]
            last_tick: Duration::ZERO,
            session_timers: Default::default(),
            want_keepalive: Default::default(),
            want_handshake: Default::default(),
            persistent_keepalive: usize::from(persistent_keepalive.unwrap_or(0)),
            should_reset_rr: reset_rr,
        }
    }

    fn is_initiator(&self) -> bool {
        self.is_initiator
    }

    // We don't really clear the timers, but we set them to the current time to
    // so the reference time frame is the same
    pub(super) fn clear(&mut self) {
        let now = Instant::now().duration_since(self.time_started);
        for t in &mut self.timers[..] {
            *t = now;
        }
        self.want_handshake = false;
        self.want_keepalive = false;
    }

    #[cfg(test)]
    pub(super) fn state(&self, handshake_in_progress: bool) -> TimerState {
        let now = Instant::now().duration_since(self.time_started);
        TimerState {
            handshake_in_progress,
            want_handshake: self.want_handshake,
            want_keepalive: self.want_keepalive,
            sent_data_on_session: self[TimeLastDataPacketSent] >= self[TimeSessionEstablished],
            since_last_packet_sent: now.saturating_sub(self[TimeLastPacketSent]),
            time_started: self.time_started,
            last_tick: self.last_tick,
        }
    }
}

impl Index<TimerName> for Timers {
    type Output = Duration;
    fn index(&self, index: TimerName) -> &Duration {
        &self.timers[index as usize]
    }
}

impl IndexMut<TimerName> for Timers {
    fn index_mut(&mut self, index: TimerName) -> &mut Duration {
        &mut self.timers[index as usize]
    }
}

impl Tunn {
    pub(super) fn timer_tick(&mut self, timer_name: TimerName) {
        // Only a data packet starts either count, as in the kernel: a
        // received keepalive is not answered with one, and a sent keepalive
        // does not start the fifteen seconds that end in a new handshake.
        // Any authenticated packet, either way, ends the count.
        match timer_name {
            TimeLastPacketReceived => self.timers.want_handshake = false,
            TimeLastDataPacketReceived => self.timers.want_keepalive = true,
            TimeLastPacketSent => self.timers.want_keepalive = false,
            TimeLastDataPacketSent => {
                if !self.timers.want_handshake {
                    self.timers[TimeFirstUnansweredDataSent] = self.timers[TimeCurrent];
                }
                self.timers.want_handshake = true;
            }
            _ => {}
        }

        let time = self.timers[TimeCurrent];
        self.timers[timer_name] = time;
    }

    pub(super) fn timer_tick_session_established(
        &mut self,
        is_initiator: bool,
        session_idx: usize,
        initiated_at: Option<Instant>,
    ) {
        let established = initiated_at
            .map(|sent| sent.duration_since(self.timers.time_started))
            .unwrap_or(self.timers[TimeCurrent]);
        self.timers[TimeSessionEstablished] = established;
        self.timers.session_timers[session_idx % crate::noise::N_SESSIONS] = established;
        self.timers.is_initiator = is_initiator;
    }

    // We don't really clear the timers, but we set them to the current time to
    // so the reference time frame is the same
    fn clear_all(&mut self) {
        for session in &mut self.sessions {
            *session = None;
        }

        self.packet_queue.clear();

        self.timers.clear();
        self.expiry_applied_since_last_tick = true;
    }

    fn update_session_timers(&mut self, time_now: Duration) {
        let timers = &mut self.timers;

        for (i, t) in timers.session_timers.iter_mut().enumerate() {
            if time_now - *t > REJECT_AFTER_TIME {
                if let Some(session) = self.sessions[i].take() {
                    tracing::debug!(
                        message = "SESSION_EXPIRED(REJECT_AFTER_TIME)",
                        session = session.receiving_index
                    );
                }
                *t = time_now;
            }
        }
    }

    /// Bring packet and timer handling to the same clock before either can
    /// stamp a new event. Session rejection precedes core expiry as on a tick.
    pub(super) fn catch_up_timers(&mut self) -> bool {
        let now = Instant::now().duration_since(self.timers.time_started);
        self.timers[TimeCurrent] = now;
        self.update_session_timers(now);

        if !self.handshake.is_expired()
            && now - self.timers[TimeSessionEstablished] >= REJECT_AFTER_TIME * 3
        {
            tracing::debug!("CONNECTION_EXPIRED(REJECT_AFTER_TIME * 3)");
            self.handshake.set_expired();
            self.clear_all();
            return true;
        }
        false
    }

    /// A new local request may start a fresh attempt after the old attempt's
    /// 90-second limit. Incoming answers do not call this: an authenticated
    /// answer remains useful until a tick actually retires its attempt.
    pub(super) fn expire_old_attempt(&mut self) -> bool {
        if self.handshake.timer().is_some()
            && self.timers[TimeCurrent] - self.timers[TimeLastHandshakeStarted]
                >= REKEY_ATTEMPT_TIME
        {
            tracing::debug!("CONNECTION_EXPIRED(REKEY_ATTEMPT_TIME)");
            self.handshake.set_expired();
            self.clear_all();
            return true;
        }
        false
    }

    /// Advance the timer machine to now. The caller ticks this about every
    /// 250 ms; the result is a handshake or keepalive to send, an expiry
    /// error, or nothing.
    pub fn update_timers<'a>(&mut self, dst: &'a mut [u8]) -> TunnResult<'a> {
        let mut handshake_initiation_required = false;
        let mut keepalive_required = false;

        let expired = self.catch_up_timers();
        let now = self.timers[TimeCurrent];
        #[cfg(test)]
        {
            self.timers.last_tick = now;
        }
        if self.timers.should_reset_rr {
            self.rate_limiter.reset_count();
        }
        let attempt_expired = !expired && !self.handshake.is_expired() && self.expire_old_attempt();
        self.expiry_applied_since_last_tick = false;
        if expired || self.handshake.is_expired() || attempt_expired {
            return TunnResult::Err(WireGuardError::ConnectionExpired);
        }

        // Load timers only once:
        let session_established = self.timers[TimeSessionEstablished];
        let aut_packet_sent = self.timers[TimeLastPacketSent];
        let data_packet_received = self.timers[TimeLastDataPacketReceived];
        let data_packet_sent = self.timers[TimeLastDataPacketSent];
        let first_unanswered_data_sent = self.timers[TimeFirstUnansweredDataSent];
        let persistent_keepalive = self.timers.persistent_keepalive;

        {
            // Clear cookie after COOKIE_EXPIRATION_TIME
            if self.handshake.has_cookie()
                && now - self.timers[TimeCookieReceived] >= COOKIE_EXPIRATION_TIME
            {
                self.handshake.clear_cookie();
            }

            if let Some(time_init_sent) = self.handshake.timer() {
                // Handshake Initiation Retransmission
                if time_init_sent.elapsed() >= REKEY_TIMEOUT {
                    // The tick's clock read may precede `time_init_sent`.
                    // A handshake initiation is retried after REKEY_TIMEOUT + jitter ms,
                    // if a response has not been received, where jitter is some random
                    // value between 0 and 333 ms.
                    tracing::debug!("HANDSHAKE(REKEY_TIMEOUT)");
                    handshake_initiation_required = true;
                }
            } else {
                if self.timers.is_initiator() {
                    // After sending a packet, if the sender was the original initiator
                    // of the handshake and if the current session key is REKEY_AFTER_TIME
                    // ms old, we initiate a new handshake. If the sender was the original
                    // responder of the handshake, it does not re-initiate a new handshake
                    // after REKEY_AFTER_TIME ms like the original initiator does.
                    //
                    // The first queued data packet follows establishment at once;
                    // equal stamps still count as data sent on this session.
                    if session_established <= data_packet_sent
                        && now - session_established >= REKEY_AFTER_TIME
                    {
                        tracing::debug!("HANDSHAKE(REKEY_AFTER_TIME (on send))");
                        handshake_initiation_required = true;
                    }

                    // After receiving a packet, if the receiver was the original initiator
                    // of the handshake and if the current session key is REJECT_AFTER_TIME
                    // - KEEPALIVE_TIMEOUT - REKEY_TIMEOUT ms old, we initiate a new
                    // handshake.
                    if session_established <= data_packet_received
                        && now - session_established
                            >= REJECT_AFTER_TIME - KEEPALIVE_TIMEOUT - REKEY_TIMEOUT
                    {
                        tracing::debug!(
                            "HANDSHAKE(REJECT_AFTER_TIME - KEEPALIVE_TIMEOUT - \
                        REKEY_TIMEOUT \
                        (on receive))"
                        );
                        handshake_initiation_required = true;
                    }
                }

                // If we have sent a packet to a given peer but have not received a
                // packet after from that peer for (KEEPALIVE + REKEY_TIMEOUT) ms,
                // we initiate a new handshake.
                //
                // The unanswered window starts with the first data send,
                // including one made after a clock jump but before a tick.
                if now - first_unanswered_data_sent >= KEEPALIVE_TIMEOUT + REKEY_TIMEOUT
                    && mem::take(&mut self.timers.want_handshake)
                {
                    tracing::debug!("HANDSHAKE(KEEPALIVE + REKEY_TIMEOUT)");
                    handshake_initiation_required = true;
                }

                if !handshake_initiation_required {
                    // If a packet has been received from a given peer, but we have not sent one back
                    // to the given peer in KEEPALIVE ms, we send an empty packet.
                    if data_packet_received >= aut_packet_sent
                        && now - aut_packet_sent >= KEEPALIVE_TIMEOUT
                        && mem::take(&mut self.timers.want_keepalive)
                    {
                        tracing::debug!("KEEPALIVE(KEEPALIVE_TIMEOUT)");
                        keepalive_required = true;
                    }

                    // Persistent KEEPALIVE
                    if persistent_keepalive > 0
                        && (now - self.timers[TimePersistentKeepalive]
                            >= Duration::from_secs(persistent_keepalive as _))
                    {
                        tracing::debug!("KEEPALIVE(PERSISTENT_KEEPALIVE)");
                        self.timer_tick(TimePersistentKeepalive);
                        keepalive_required = true;
                    }
                }
            }
        }

        // A keepalive is authenticated transport too: an initiator renews
        // its key when one is due after REKEY_AFTER_TIME, even with no IP
        // payload. It still does not start the unanswered-data timer.
        if handshake_initiation_required
            || (keepalive_required
                && self.timers.is_initiator()
                && now - session_established >= REKEY_AFTER_TIME)
        {
            return self.format_handshake_initiation(dst, true);
        }

        if keepalive_required {
            return self.encapsulate(&[], dst);
        }

        TunnResult::Done
    }

    pub fn time_since_last_handshake(&self) -> Option<Duration> {
        let current_session = self.current;
        if self.sessions[current_session % super::N_SESSIONS].is_some() {
            let duration_since_tun_start = Instant::now().duration_since(self.timers.time_started);
            let duration_since_session_established = self.timers[TimeSessionEstablished];

            Some(duration_since_tun_start - duration_since_session_established)
        } else {
            None
        }
    }

    pub fn persistent_keepalive(&self) -> Option<u16> {
        let keepalive = self.timers.persistent_keepalive;

        if keepalive > 0 {
            Some(keepalive as u16)
        } else {
            None
        }
    }
}
