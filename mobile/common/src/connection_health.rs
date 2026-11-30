//! A connected devserver's connection health, read from the replies to the
//! pings the app sends on the devserver's window feed.
//!
//! The devserver answers each `{"type":"ping"}` text frame on the feed with
//! a `{"type":"pong"}` that carries no id, in the order the pings reached
//! it, so a queue of send times pairs each pong with its ping. The feed's
//! pump (`window_feed`) reports what its socket did to the
//! [`ConnectionReading`], which keeps no socket, timer or clock of its own:
//! every report carries the [`Stamp`] it happened at, so a test drives the
//! reading with stamps it makes.
//!
//! One reading serves one connection to a devserver across the feed
//! sockets the connection opens in turn: the history, the latest reply time,
//! the last contact and the reconnecting face all span sockets. Only the
//! devserver's own text frames, its window sets and its pongs, count as
//! contact: a WebSocket Pong can come from a gateway's proxy in front of a
//! devserver that has stopped answering.

use std::collections::VecDeque;
use std::time::{Duration, Instant, SystemTime};

use chan_server::{ConnectionFace, ConnectionHealth, CONNECTION_SAMPLE_CAP};
use tokio::sync::watch;

/// A reply waiting this long makes the connection slow. Well above a healthy
/// round trip through a gateway, so jitter does not trip it.
const SLOW_WAIT: Duration = Duration::from_millis(1_000);
/// Replies at or over this make the connection slow once [`RTT_RUN`] in a row
/// reach it: the delay at which an echoed keystroke visibly lags. The
/// launcher's chart floor (`CONNECTION_CHART_FLOOR_MS`) is this number.
const SLOW_RTT_MS: u64 = 400;
/// Replies must come back under this, [`RTT_RUN`] in a row with none
/// overdue, for the connection to leave slow. Lower than the entry threshold
/// so a connection that hovers around it does not change face on every pong.
/// A slow face whose latest reply is under it, with no wait served, reads
/// [`recovering`](ConnectionHealth::recovering).
const OK_RTT_MS: u64 = 300;
/// How many replies in a row a threshold takes, so that one outlier neither
/// enters nor leaves slow.
const RTT_RUN: usize = 2;
/// Silence this long while a reply waits, counted from its ping or from the
/// devserver's latest frame after it, makes the connection stalled: it
/// carries nothing.
const STALLED_WAIT: Duration = Duration::from_millis(4_000);
/// The longest reply worth timing. A reply later than this crossed a jump of
/// the clock or a hang, and neither is the connection's reply time.
const MAX_RTT_MS: u64 = 45_000;
/// How many waiting pings keep their send time. A devserver whose pongs stop
/// while its sets keep the socket open would otherwise hold one for every
/// ping the cadence sends.
const PENDING_CAP: usize = 32;
/// The ping cadence after a socket's first reply while the app is in the
/// foreground: three minutes of it fill the history.
pub(crate) const FOCUSED_CADENCE: Duration = Duration::from_secs(3);
/// The ping cadence after a socket's first reply while the app is not
/// focused.
pub(crate) const UNFOCUSED_CADENCE: Duration = Duration::from_secs(20);
/// How often the pump reports the time while
/// [`waits`](ConnectionReading::waits) holds, so a gap between reports shows
/// that the process did not run.
pub(crate) const WAKE_TICK: Duration = Duration::from_secs(2);
/// A gap between reports longer than this, while the pump reports the time
/// every [`WAKE_TICK`], is a sleep of the device on a clock that counts one
/// (or a frozen process): the pings in flight are not timed. Before the
/// devserver has answered nothing reports the time, and a gap shows nothing.
const WAKE_GAP: Duration = Duration::from_secs(6);
/// A step of the wall clock against the monotonic one larger than this,
/// across a ping's wait, is a sleep on a monotonic clock that pauses during
/// one (or the wall clock set): the ping is not timed.
const CLOCK_STEP_MS: i128 = 2_000;

/// The ping cadence after a socket's first reply.
pub(crate) fn cadence(focused: bool) -> Duration {
    if focused {
        FOCUSED_CADENCE
    } else {
        UNFOCUSED_CADENCE
    }
}

/// A moment as the reading takes it: the monotonic instant it times waits
/// with, and the wall-clock time the launcher reads, in Unix milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub mono: Instant,
    pub wall_ms: u64,
}

impl Stamp {
    /// This moment `by` later on both clocks.
    #[cfg(test)]
    pub(crate) fn plus(self, by: Duration) -> Stamp {
        Stamp {
            mono: self.mono + by,
            wall_ms: self.wall_ms + millis(by),
        }
    }
}

/// Where the reading's stamps come from.
pub(crate) trait Clock: Send + Sync {
    fn now(&self) -> Stamp;
}

/// The process's clocks. The monotonic one is tokio's, so a test on a paused
/// runtime moves it.
pub(crate) struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Stamp {
        let wall_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(millis)
            .unwrap_or(0);
        Stamp {
            mono: tokio::time::Instant::now().into_std(),
            wall_ms,
        }
    }
}

fn millis(span: Duration) -> u64 {
    u64::try_from(span.as_millis()).unwrap_or(u64::MAX)
}

/// The pings waiting for a pong, in the order their pongs come: `ahead` of
/// them untimed, then the send stamps in `timed`, oldest first, then `behind`
/// more untimed. Only the timed ones take memory, at most [`PENDING_CAP`];
/// an untimed ping is a count, which is all the pairing needs.
#[derive(Debug, Default)]
struct PendingPings {
    ahead: u32,
    timed: VecDeque<Stamp>,
    behind: u32,
}

impl PendingPings {
    fn push(&mut self, sent: Stamp) {
        if self.timed.is_empty() {
            self.ahead = self.ahead.saturating_add(self.behind);
            self.behind = 0;
        }
        if self.behind > 0 || self.timed.len() >= PENDING_CAP {
            self.behind = self.behind.saturating_add(1);
        } else {
            self.timed.push_back(sent);
        }
    }

    fn pop(&mut self) -> Option<Option<Stamp>> {
        if self.ahead > 0 {
            self.ahead -= 1;
            return Some(None);
        }
        if let Some(sent) = self.timed.pop_front() {
            return Some(Some(sent));
        }
        if self.behind > 0 {
            self.behind -= 1;
            return Some(None);
        }
        None
    }

    fn untime(&mut self, count: usize) {
        let count = count.min(self.timed.len());
        if count == 0 {
            return;
        }
        self.timed.drain(..count);
        self.ahead = self
            .ahead
            .saturating_add(u32::try_from(count).unwrap_or(u32::MAX));
        if self.timed.is_empty() {
            self.ahead = self.ahead.saturating_add(self.behind);
            self.behind = 0;
        }
    }
}

/// What the reading keeps of the feed socket open now.
#[derive(Debug, Default)]
struct Socket {
    open: bool,
    answered: bool,
    sets: u32,
    last_frame: Option<Stamp>,
}

/// One devserver connection's reading. See the module docs.
#[derive(Debug, Default)]
pub(crate) struct ConnectionReading {
    pending: PendingPings,
    answered: bool,
    socket: Socket,
    reconnecting: bool,
    rtts: VecDeque<u64>,
    class: Option<ConnectionFace>,
    rtt_ms: Option<u64>,
    last_contact: Option<u64>,
    samples: VecDeque<Option<u64>>,
    shown: Option<(ConnectionFace, u64)>,
    observed: Option<Instant>,
    reports_due: bool,
}

impl ConnectionReading {
    /// A feed socket opened. Its pings, replies and frames start afresh; the
    /// history, the latest reply time and the last contact carry over.
    pub(crate) fn opened(&mut self, now: Stamp) -> bool {
        self.observe(now);
        self.pending = PendingPings::default();
        self.socket = Socket {
            open: true,
            ..Socket::default()
        };
        self.rtts.clear();
        self.class = None;
        self.settle(now)
    }

    /// A ping is leaving. Reported before the frame goes to the socket, so a
    /// pong that comes back at once finds it.
    pub(crate) fn ping_sent(&mut self, now: Stamp) -> bool {
        self.observe(now);
        self.pending.push(now);
        self.settle(now)
    }

    /// A pong arrived. Answers whether the face changed or a served wait ended.
    pub(crate) fn pong(&mut self, now: Stamp) -> bool {
        self.observe(now);
        self.contact(now);
        let answered_before = self.answered;
        self.answered = true;
        self.socket.answered = true;
        self.reconnecting = false;
        let mut wait_ended = false;
        if let Some(Some(sent)) = self.pending.pop() {
            let took = millis(now.mono.saturating_duration_since(sent.mono));
            wait_ended = answered_before && took >= millis(SLOW_WAIT);
            if took <= MAX_RTT_MS {
                self.rtts.push_back(took);
                if self.rtts.len() > RTT_RUN {
                    self.rtts.pop_front();
                }
                self.rtt_ms = Some(took);
                self.sample(Some(took));
            }
        }
        let changed = self.settle(now);
        changed || wait_ended
    }

    /// A window set arrived.
    pub(crate) fn set_arrived(&mut self, now: Stamp) -> bool {
        self.observe(now);
        self.contact(now);
        self.socket.sets = self.socket.sets.saturating_add(1);
        self.settle(now)
    }

    /// The open feed socket ended. Once the devserver has answered on this
    /// connection, each ping still waiting with its send stamp is a miss.
    pub(crate) fn lost(&mut self, now: Stamp) -> bool {
        self.observe(now);
        if self.answered {
            for _ in 0..self.pending.timed.len() {
                self.sample(None);
            }
        }
        self.pending = PendingPings::default();
        self.socket = Socket::default();
        self.rtts.clear();
        self.class = None;
        self.reconnecting = true;
        self.settle(now)
    }

    /// Time passed with nothing else to report.
    pub(crate) fn tick(&mut self, now: Stamp) -> bool {
        self.observe(now);
        self.settle(now)
    }

    /// Whether the pump reports the time every [`WAKE_TICK`].
    pub(crate) fn waits(&self) -> bool {
        self.answered && !self.unanswered_sets() && !self.pending.timed.is_empty()
    }

    /// Whether the open feed socket has delivered a pong.
    pub(crate) fn socket_answered(&self) -> bool {
        self.socket.answered
    }

    fn unanswered_sets(&self) -> bool {
        self.socket.open && !self.socket.answered && self.socket.sets >= 2
    }

    /// The reading at `now`, or `None` with no face to show.
    pub(crate) fn health(&mut self, now: Stamp) -> Option<ConnectionHealth> {
        self.observe(now);
        self.settle(now);
        let (face, since) = self.shown?;
        let wait_since = self
            .pending
            .timed
            .front()
            .filter(|sent| {
                self.answered && now.mono.saturating_duration_since(sent.mono) >= SLOW_WAIT
            })
            .map(|sent| sent.wall_ms);
        Some(ConnectionHealth {
            face,
            recovering: face == ConnectionFace::Slow
                && wait_since.is_none()
                && self.rtt_ms.unwrap_or(0) < OK_RTT_MS,
            since,
            rtt_ms: self.rtt_ms,
            wait_since,
            last_contact: self.last_contact,
            samples: self.samples.iter().copied().collect(),
        })
    }

    fn contact(&mut self, now: Stamp) {
        self.socket.last_frame = Some(now);
        self.last_contact = Some(now.wall_ms);
    }

    fn sample(&mut self, rtt_ms: Option<u64>) {
        self.samples.push_back(rtt_ms);
        while self.samples.len() > CONNECTION_SAMPLE_CAP {
            self.samples.pop_front();
        }
    }

    fn observe(&mut self, now: Stamp) {
        if !self.pending.timed.is_empty() {
            let slept = self.reports_due
                && self
                    .observed
                    .is_some_and(|at| now.mono.saturating_duration_since(at) > WAKE_GAP);
            let crossed = if slept {
                self.pending.timed.len()
            } else {
                self.pending
                    .timed
                    .iter()
                    .take_while(|sent| stepped(**sent, now))
                    .count()
            };
            self.pending.untime(crossed);
        }
        self.observed = Some(now.mono);
    }

    fn settle(&mut self, now: Stamp) -> bool {
        self.reports_due = self.waits();
        let next = self.face(now);
        let changed = self.shown.map(|(face, _)| face) != next.map(|(face, _)| face);
        if changed {
            let began = self.shown.map(|(_, since)| since);
            self.shown = next.map(|(face, due)| {
                let since = match due {
                    Some(due) if began.is_none_or(|began| due >= began) => due.min(now.wall_ms),
                    _ => now.wall_ms,
                };
                (face, since)
            });
        }
        changed
    }

    fn face(&mut self, now: Stamp) -> Option<(ConnectionFace, Option<u64>)> {
        if self.reconnecting || !self.answered {
            if self.unanswered_sets() {
                return None;
            }
            let face = if self.reconnecting {
                ConnectionFace::Reconnecting
            } else {
                ConnectionFace::Unknown
            };
            return Some((face, None));
        }
        let (class, due) = classify(
            self.class.unwrap_or(ConnectionFace::Unknown),
            self.pending.timed.front().copied(),
            self.socket.last_frame,
            &self.rtts,
            now,
        );
        self.class = Some(class);
        Some((class, due))
    }
}

fn stepped(from: Stamp, to: Stamp) -> bool {
    let mono = i128::try_from(to.mono.saturating_duration_since(from.mono).as_millis())
        .unwrap_or(i128::MAX);
    let wall = i128::from(to.wall_ms) - i128::from(from.wall_ms);
    (wall - mono).abs() > CLOCK_STEP_MS
}

fn classify(
    prev: ConnectionFace,
    oldest: Option<Stamp>,
    last_frame: Option<Stamp>,
    rtts: &VecDeque<u64>,
    now: Stamp,
) -> (ConnectionFace, Option<u64>) {
    if let Some(sent) = oldest {
        let quiet = match last_frame {
            Some(frame) if frame.mono > sent.mono => frame,
            _ => sent,
        };
        if now.mono.saturating_duration_since(quiet.mono) >= STALLED_WAIT {
            return (
                ConnectionFace::Stalled,
                Some(quiet.wall_ms + millis(STALLED_WAIT)),
            );
        }
        if now.mono.saturating_duration_since(sent.mono) >= SLOW_WAIT {
            return (ConnectionFace::Slow, Some(sent.wall_ms + millis(SLOW_WAIT)));
        }
    }
    if rtts.back().is_some_and(|&ms| ms >= millis(SLOW_WAIT)) {
        return (ConnectionFace::Slow, None);
    }
    let full = rtts.len() == RTT_RUN;
    let face = if matches!(prev, ConnectionFace::Slow | ConnectionFace::Stalled) {
        if full && rtts.iter().all(|&ms| ms < OK_RTT_MS) {
            ConnectionFace::Healthy
        } else {
            ConnectionFace::Slow
        }
    } else if full && rtts.iter().all(|&ms| ms >= SLOW_RTT_MS) {
        ConnectionFace::Slow
    } else {
        ConnectionFace::Healthy
    };
    (face, None)
}

/// What paces the pings of every devserver's feed: whether the app is in the
/// foreground, and how many times a ping now was asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProbePace {
    pub focused: bool,
    pub nudges: u64,
}

impl ProbePace {
    fn take_focus(&mut self, focused: bool) -> bool {
        if focused && !self.focused {
            self.nudges = self.nudges.wrapping_add(1);
        }
        let changed = self.focused != focused;
        self.focused = focused;
        changed
    }
}

/// The mobile app's [`ProbePace`], shared by every connected devserver feed.
/// Starts focused because the single-webview mobile app boots in the foreground;
/// background/foreground transitions flip focus and returning to Computers
/// nudges a fresh ping.
pub(crate) struct ProbePacer {
    pace: watch::Sender<ProbePace>,
}

impl Default for ProbePacer {
    fn default() -> Self {
        Self {
            pace: watch::channel(ProbePace {
                focused: true,
                nudges: 0,
            })
            .0,
        }
    }
}

impl ProbePacer {
    pub(crate) fn subscribe(&self) -> watch::Receiver<ProbePace> {
        self.pace.subscribe()
    }

    pub(crate) fn set_focused(&self, focused: bool) {
        self.pace.send_if_modified(|pace| pace.take_focus(focused));
    }

    pub(crate) fn ping_now(&self) {
        self.pace
            .send_modify(|pace| pace.nudges = pace.nudges.wrapping_add(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WALL0: u64 = 1_700_000_000_000;

    struct Hand {
        now: Stamp,
    }

    impl Hand {
        fn new() -> Self {
            Hand {
                now: Stamp {
                    mono: Instant::now(),
                    wall_ms: WALL0,
                },
            }
        }

        fn at(&self) -> Stamp {
            self.now
        }

        fn wait(&mut self, ms: u64) -> Stamp {
            self.now = self.now.plus(Duration::from_millis(ms));
            self.now
        }

        fn sleep_paused(&mut self, ms: u64) -> Stamp {
            self.now.wall_ms += ms;
            self.now
        }
    }

    fn answered(hand: &mut Hand, rtt: u64) -> ConnectionReading {
        let mut reading = ConnectionReading::default();
        reading.opened(hand.at());
        reading.ping_sent(hand.at());
        reading.set_arrived(hand.at());
        hand.wait(rtt);
        reading.pong(hand.at());
        reading
    }

    #[test]
    fn reading_tracks_replies_misses_waits_and_sleep_untiming() {
        let mut hand = Hand::new();
        let mut reading = answered(&mut hand, 35);
        let health = reading.health(hand.at()).unwrap();
        assert_eq!(health.face, ConnectionFace::Healthy);
        assert_eq!(health.rtt_ms, Some(35));
        assert_eq!(health.samples, [Some(35)]);

        let sent = hand.wait(3_000);
        reading.ping_sent(sent);
        let slow = reading.health(hand.wait(1_200)).unwrap();
        assert_eq!(slow.face, ConnectionFace::Slow);
        assert_eq!(slow.wait_since, Some(sent.wall_ms));

        reading.lost(hand.wait(100));
        let reconn = reading.health(hand.at()).unwrap();
        assert_eq!(reconn.face, ConnectionFace::Reconnecting);
        assert_eq!(reconn.samples, [Some(35), None]);

        // Across a sleep (wall clock steps ahead of monotonic), pending pings
        // are untimed rather than recorded as misses or inflated RTTs.
        reading.opened(hand.wait(500));
        reading.ping_sent(hand.at());
        reading.pong(hand.wait(25));
        reading.ping_sent(hand.wait(3_000));
        let woke = hand.sleep_paused(30_000);
        reading.lost(woke);
        let after_sleep = reading.health(woke).unwrap();
        assert_eq!(after_sleep.samples, [Some(35), None, Some(25)]);
    }

    #[test]
    fn pacer_starts_focused_and_nudges_on_foreground_and_ping_now() {
        let pacer = ProbePacer::default();
        let pace = pacer.subscribe();
        assert_eq!(
            *pace.borrow(),
            ProbePace {
                focused: true,
                nudges: 0
            }
        );
        pacer.set_focused(true);
        assert_eq!(pace.borrow().nudges, 0, "staying focused sends no nudge");
        pacer.set_focused(false);
        assert_eq!(
            *pace.borrow(),
            ProbePace {
                focused: false,
                nudges: 0
            }
        );
        pacer.set_focused(true);
        assert_eq!(
            *pace.borrow(),
            ProbePace {
                focused: true,
                nudges: 1
            }
        );
        pacer.ping_now();
        assert_eq!(pace.borrow().nudges, 2);
    }
}
