//! Long-lived PTY session registry.
//!
//! A terminal WebSocket is only an attachment. The PTY, child process,
//! replay ring, and lifecycle policy live here so browser reloads can
//! detach and reattach without killing the shell.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(unix)]
use std::io;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use portable_pty::{native_pty_system, Child, PtySize};
use rand::RngCore;
#[cfg(target_os = "linux")]
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::{broadcast, watch, Notify};
use tokio::task::JoinHandle;

use chan_shell::{
    plan_submitted_input, PaneSide, PtyInputPlan, ResolvedSubmit, SubmitAgent,
    MAX_TERMINAL_WRITE_BYTES,
};

use crate::config::{TerminalConfig, TerminalProfile, TerminalTmuxConfig};
use crate::time::{now_unix_millis, now_unix_secs};
use crate::window_presence::{WindowHook, WindowPresence};

mod bytes;
#[cfg(target_os = "linux")]
mod child_identity;
mod pacing;
mod platform;
mod program_status;
mod program_status_query;
mod redraw;
mod request_status;
mod ring;
pub mod shell_profiles;
mod terminal_program;
mod terminal_program_sampling;
mod tmux_connection;
mod tmux_gate;

use bytes::{contains_subslice, VisibleScan};
#[cfg(target_os = "linux")]
pub use child_identity::{current_boot_id, process_start_time, RecordedChildIdentity};
use pacing::Pacing;
pub use pacing::{OutputFlow, OutputProgress, NO_PROGRESS_LIMIT};
#[cfg(windows)]
pub use platform::prime_windows_shell;
#[cfg(unix)]
pub use platform::user_shell;
pub use platform::{
    appimage_host_var, clear_appimage_command_env, hand_appimage_host_env, own_appimage,
    own_apprun_value, without_apprun_blocks, without_foreign_apprun_blocks, APPRUN_SEARCH_PATHS,
    CLI_REEXEC_MARKER, GUI_STACK_REEXEC_LIBRARY, GUI_STACK_REEXEC_MARKER, GUI_STACK_REEXEC_MARKERS,
};
use platform::{
    clear_appimage_env, command_builder, locale_selects_utf8, mcp_env,
    openpty_absorbing_transient_refusal, path_inside_root, process_cwd,
    reject_terminal_spawn_if_fd_pressure, terminal_home_dir,
};
#[cfg(test)]
use platform::{fd_headroom_allows, TERMINAL_SESSION_FD_ESTIMATE};
use program_status::ProgramStatus;
#[cfg(target_os = "linux")]
pub use program_status::StoredProgramStatus;
pub use program_status::{
    ProgramState, ProgramStatusKind, ProgramStatusRecord, ProgramStatusSnapshot,
    ProgramStatusSource,
};
use redraw::force_redraw_with_wobble;
#[cfg(test)]
use redraw::redraw_wobble_size;
pub use request_status::{ChanRequestStatus, ChanStatusLease};
use ring::{RingBuffer, ScreenMark};
#[cfg(target_os = "linux")]
use ring::{RingFile, TerminalState};
pub use terminal_program::ProgramReading;
use terminal_program::{Foreground, TerminalProgram};
pub use tmux_connection::{TmuxConnectionStatus, TmuxOrigin, TmuxSessionStatus, TmuxWindowStatus};
pub use tmux_gate::{TmuxAnswer, TmuxConsentSnapshot, TmuxQuestion, TmuxRequest, TmuxResizeAxis};

const BROADCAST_CAP: usize = 1024;

/// The most one PTY read takes. Each read is one ring push and, while the
/// ring is mirrored into its file, one append there, two to four `pwrite`
/// calls whatever its size, so fewer, larger reads cost fewer calls. How
/// much a read returns is the PTY's to decide: under a writer running flat
/// out a Linux master returns about 4 KiB at a time and seldom 8 KiB or
/// more, so this lifts the cap rather than setting the size.
const PTY_READ_BYTES: usize = 64 * 1024;

/// Let the reader publish buffered completions before exit, but do not wait
/// indefinitely for descendants that retain an open slave descriptor.
const EXIT_READER_DRAIN_BOUND: Duration = Duration::from_millis(500);

/// Ended session ids remembered for reattach refusal. They live in memory
/// only, so a server restart forgets them; the bound keeps a long-running
/// server's memory flat while covering far more ends than a window's redial
/// or reload spans.
const ENDED_SESSION_IDS_CAP: usize = 1024;

/// How a session left the registry, as a reattach naming its id learns it.
#[derive(Debug, Clone)]
enum SessionEnd {
    /// Closed with [`CloseReason::Explicit`].
    Closed,
    /// Removed after its child's exit was recorded.
    Exited(TerminalExit),
}

/// How long `cs terminal close` waits for each closed session's child to be
/// reaped before reporting it as still running. A fresh PTY child gets SIGHUP,
/// a 200 ms grace and then SIGKILL; a child restored across a server restart
/// gets one second after SIGHUP and SIGTERM before SIGKILL.
pub const CLOSE_EXIT_BOUND: Duration = Duration::from_secs(5);

/// Grace an imported child (one restored across a server restart, which this
/// process cannot `wait` on) gets after SIGHUP and SIGTERM before SIGKILL.
#[cfg(target_os = "linux")]
const IMPORTED_CHILD_EXIT_GRACE: Duration = Duration::from_secs(1);

// `cs terminal write` serialization queue (the auto-deliver poke chain).
// Each session has a bounded logical FIFO. When the agent is IDLE (it has
// stopped printing), the drainer delivers the largest safe batch at the head
// and awaits the agent's generation-START before the next drain. The signal is
// the quiescence of VISIBLE output (`last_output_at`): a TUI that repaints an
// unchanged screen writes colour resets and cursor moves with no text, and
// counting those would hold its queue for as long as it runs. A reader waits
// for a view's credit only with the program's output pending, so it has the
// program held mid-output: no delivery happens during that wait and the quiet
// period counts from its end.
const WRITE_QUEUE_CAP: usize = 100;
/// Output-idle threshold: the agent is considered done generating when no
/// visible output has arrived for this long. Conservative to ride over brief
/// mid-stream gaps; tune against real agent streaming.
const WRITE_QUEUE_QUIET_MS: i64 = 800;
/// After a deliver+submit, wait at most this long for the agent's generation
/// to START before allowing the next delivery. Caps the post-submit window
/// so a message that did not trigger generation (e.g. no submit chord) does
/// not wedge the queue.
const WRITE_QUEUE_GEN_START_CAP_MS: i64 = 2000;
/// How often the drainer scans sessions for a deliverable queued write.
const WRITE_QUEUE_DRAIN_TICK: Duration = Duration::from_millis(150);
/// Maximum UTF-8 byte size of one framed notification batch. An oversized
/// head still drains as a singleton so it cannot wedge the FIFO.
const WRITE_QUEUE_BATCH_MAX_BYTES: usize = 64 * 1024;
/// Gap between the two parts of a batched Claude delivery, its only user.
/// Claude Code 2.1.215 passed 3/3 busy-queue runs at 64 KiB for 50, 100, 200,
/// and 400 ms; the smallest passing value also passed 3/3 advisory runs at
/// 256 KiB. Gemini did not preserve a 64 KiB batch under any tested fixed gap
/// below the idle threshold, so it takes a queue entry per part instead.
const WRITE_QUEUE_INPUT_GAP: Duration = Duration::from_millis(50);
/// Live-probe override for `WRITE_QUEUE_INPUT_GAP`, read once per process.
/// `scripts/e2e/terminal-queue-drain.sh --gap` re-runs the paste matrix
/// against a new Claude Code release without a rebuild. A value outside
/// 1..`WRITE_QUEUE_QUIET_MS` ms is ignored, because a gap at or above the idle
/// threshold would let the drainer treat the split as two turns.
const WRITE_QUEUE_INPUT_GAP_ENV: &str = "CHAN_TERMINAL_INPUT_GAP_MS";

fn parse_input_gap(raw: &str) -> Option<Duration> {
    raw.trim()
        .parse::<u64>()
        .ok()
        .filter(|ms| *ms > 0 && i64::try_from(*ms).is_ok_and(|ms| ms < WRITE_QUEUE_QUIET_MS))
        .map(Duration::from_millis)
}

fn write_queue_input_gap() -> Duration {
    static GAP: OnceLock<Duration> = OnceLock::new();
    *GAP.get_or_init(|| {
        std::env::var(WRITE_QUEUE_INPUT_GAP_ENV)
            .ok()
            .and_then(|raw| parse_input_gap(&raw))
            .unwrap_or(WRITE_QUEUE_INPUT_GAP)
    })
}

const REDRAW_WOBBLE_DELAY: Duration = Duration::from_millis(50);
pub const ALT_SCREEN_ATTACH_PRELUDE: &[u8] = b"\x1b[?1049h\x1b[2J\x1b[H";

/// DEC private modes whose loss on a fresh client's reattach breaks INPUT  --
/// key encoding (DECCKM) and mouse-event delivery/encoding -- because the live
/// foreground program set them once at startup and will NOT re-announce after
/// a reattach. Reattaching in alt-screen replays no scrollback, so the original
/// set sequences are gone and the fresh terminal comes up at defaults: arrows
/// stop navigating (DECCKM) and the wheel/clicks stop reaching the program
/// (mouse). We track the set currently on (scanned from PTY output by
/// [`Session::update_screen_and_modes`]) and re-assert it in the attach
/// prelude.
/// Screen-rendering modes
/// (autowrap, cursor visibility) are deliberately NOT tracked: the program's
/// post-attach redraw re-establishes them. Alt-screen (1049/1047/47) is NOT
/// here either -- it is handled by [`ALT_SCREEN_ATTACH_PRELUDE`].
const TRACKED_PRIVATE_MODES: &[u16] = &[
    1,    // DECCKM -- application cursor keys (arrow encoding: \e[A vs \eOA)
    9,    // mouse: X10 button-press tracking
    1000, // mouse: normal button (press/release) tracking
    1001, // mouse: highlight tracking
    1002, // mouse: button-event (drag) tracking
    1003, // mouse: any-event (motion) tracking
    1004, // focus in/out reporting
    1005, // mouse: UTF-8 extended coordinate encoding
    1006, // mouse: SGR extended coordinate encoding
    1015, // mouse: urxvt extended coordinate encoding
    1016, // mouse: SGR pixel coordinate encoding
    BRACKETED_PASTE_MODE,
];
const BRACKETED_PASTE_MODE: u16 = 2004;
/// The private modes that switch between the normal and alternate screens.
fn is_screen_switch(mode: u16) -> bool {
    matches!(mode, 47 | 1047 | 1049)
}

/// A change to the screen or the private modes that the output scan reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModeChange {
    /// A DECSET (`true`) or DECRST (`false`) of one private mode.
    Mode(u16, bool),
    /// A full reset (RIS, `ESC c`): the normal screen and every mode off.
    Reset,
}

impl ModeChange {
    /// The screen this change selects, `true` for the alternate one; `None`
    /// when it selects neither.
    fn screen(self) -> Option<bool> {
        match self {
            Self::Mode(mode, on) if is_screen_switch(mode) => Some(on),
            Self::Mode(..) => None,
            Self::Reset => Some(false),
        }
    }
}

/// A byte below 0x80 the terminal core passes over between an ESC and the
/// byte that ends its escape: a C0 control it executes there, or DEL, which
/// it ignores. CAN and SUB cancel the escape and ESC starts a new one, so
/// they are not among them. The core also passes over a byte of 0xa0 or
/// above there, which ends the escape here: one of the differences
/// [`scan_private_modes`] points at.
fn passed_over_in_an_escape(byte: u8) -> bool {
    matches!(byte, 0x00..=0x17 | 0x19 | 0x1c..=0x1f | 0x7f)
}

/// The most parameters the terminal core keeps for one CSI. It drops a
/// sequence with more whole, at its final byte; an empty parameter counts.
const CSI_MAX_PARAMS: usize = 24;

/// Where the output scan stands inside a sequence it reads: none, or an
/// escape or private-mode CSI begun and not finished. The session carries
/// it from one read to the next in place of the sequence's bytes, for the
/// screen tracker and the mode tracker alike, so they finish a sequence
/// the terminal core finishes across any number of reads at any length,
/// and what the session and each ring chunk's mark carry is this value:
/// 52 bytes, with no allocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum OpenSequence {
    /// No sequence the scan reads is open.
    #[default]
    None,
    /// After an ESC: a `c` next is a full reset and a `[` begins a CSI.
    Escape,
    /// After `ESC [`: a `?` next makes it a private-mode CSI.
    Csi,
    /// Among a private-mode CSI's parameters.
    Params(Params),
}

/// The parameters of a private-mode CSI read so far, as the core keeps
/// them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Params {
    /// The parameters a `;` finished, the first `count` of them; an empty
    /// one is 0.
    finished: [u16; CSI_MAX_PARAMS],
    /// How many parameters a `;` finished. At [`CSI_MAX_PARAMS`] the
    /// sequence has more than the core keeps.
    count: u8,
    /// The parameter being read, saturating at `u16::MAX` as the core's
    /// does.
    value: u16,
    /// Whether the parameter being read has a digit. A last parameter
    /// without one is not a parameter, as in the core.
    digits: bool,
}

impl OpenSequence {
    fn is_open(&self) -> bool {
        !matches!(self, Self::None)
    }

    /// Read `byte` as the terminal core reads it here, passing each change
    /// the byte finishes to `change`. The state changes in place, so a
    /// byte that adds to the parameters copies none of them.
    fn step(&mut self, byte: u8, change: &mut impl FnMut(ModeChange)) {
        match byte {
            // ESC ends any sequence and begins another; CAN and SUB end it.
            0x1b => *self = Self::Escape,
            0x18 | 0x1a => *self = Self::None,
            byte if passed_over_in_an_escape(byte) => {}
            byte => match self {
                Self::None => {}
                Self::Escape => {
                    *self = match byte {
                        b'c' => {
                            change(ModeChange::Reset);
                            Self::None
                        }
                        b'[' => Self::Csi,
                        _ => Self::None,
                    }
                }
                Self::Csi => {
                    *self = if byte == b'?' {
                        Self::Params(Params::default())
                    } else {
                        Self::None
                    }
                }
                Self::Params(params) => match byte {
                    b'0'..=b'9' => {
                        params.value = params
                            .value
                            .saturating_mul(10)
                            .saturating_add(u16::from(byte - b'0'));
                        params.digits = true;
                    }
                    b';' => params.finish(),
                    b'h' | b'l' => {
                        params.apply(byte == b'h', change);
                        *self = Self::None;
                    }
                    // Any other byte ends the sequence as one this scan
                    // reads: an intermediate, another final, a colon, or a
                    // byte past 0x7f.
                    _ => *self = Self::None,
                },
            },
        }
    }
}

impl Params {
    /// Finish the parameter being read, at a `;`. Past the last parameter
    /// the core keeps it ignores a `;`, and the count stays at
    /// [`CSI_MAX_PARAMS`], where the sequence is dropped.
    fn finish(&mut self) {
        if let Some(slot) = self.finished.get_mut(usize::from(self.count)) {
            *slot = self.value;
            self.count += 1;
        }
        self.value = 0;
        self.digits = false;
    }

    /// Pass each parameter to `change` as a DECSET (`on`) or a DECRST, in
    /// order, unless there are more than the core keeps.
    fn apply(&self, on: bool, change: &mut impl FnMut(ModeChange)) {
        if usize::from(self.count) == CSI_MAX_PARAMS {
            return;
        }
        let last = self.digits.then_some(self.value);
        for mode in self.finished[..usize::from(self.count)]
            .iter()
            .copied()
            .chain(last)
        {
            change(ModeChange::Mode(mode, on));
        }
    }
}

/// One of a terminal's two screens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalScreen {
    /// The screen whose lines scroll into history.
    Normal,
    /// The screen a full-screen program draws on.
    Alternate,
}

impl TerminalScreen {
    fn of(alt_screen: bool) -> Self {
        if alt_screen {
            Self::Alternate
        } else {
            Self::Normal
        }
    }
}

/// The screen a view must show to draw `replay`, which starts at the ring's
/// first byte, where the tracker's mark is `mark`. A switch or a full reset
/// the tracker carried into that byte counts as made: the ring dropped its
/// start, so a view reads the rest of it as text, and every byte the replay
/// draws comes after it. A reset is carried from its ESC, past any C0
/// control the terminal passes over after it, so one the ring cut before
/// its `c` selects the normal screen here. `None` where the mark cannot
/// tell.
fn replay_start_screen(mark: &ScreenMark, replay: &[Vec<u8>]) -> Option<bool> {
    let mut open = mark.partial;
    let mut alt_screen = mark.alt_screen;
    if !open.is_open() {
        return alt_screen;
    }
    for chunk in replay {
        let still_open = scan_private_mode_sequences(&mut open, chunk, |change, carried| {
            if carried {
                if let Some(on) = change.screen() {
                    alt_screen = Some(on);
                }
            }
        });
        // Only the carried sequence can change the start screen.
        if !still_open {
            break;
        }
    }
    alt_screen
}

/// Scan ordered DECSET/DECRST parameters and full resets (RIS) in `bytes`,
/// from `open`, the sequence the output before them left open, and leave
/// in `open` the one they leave open. This recognizes private-mode toggles
/// and the reset, not the full terminal grammar, and reads both as the
/// terminal core reads them, except for the streams the table test over the
/// core's recorded readings (`tests/fixtures/core-screen-modes.json`) lists
/// as known differences (`KNOWN_DIFFERENCES` in the alt-screen tests, by
/// class in this crate's `design.md`), each with the reading this scan
/// gives and why. That list is what has been measured, not one known to be
/// complete. The core passes over a C0 control but CAN and SUB, or a DEL,
/// anywhere inside an escape or a CSI: between ESC and `c` or `[`, between
/// `[` and `?`, and among the parameters. CAN and SUB end the sequence
/// there, and ESC ends it and begins another. A reset is `c` after any ESC,
/// the one that ends an OSC or DCS string included. A sequence with more
/// than [`CSI_MAX_PARAMS`] parameters is dropped whole, and one of fewer is
/// finished whatever its length and however the reads split it.
fn scan_private_modes(open: &mut OpenSequence, bytes: &[u8], mut change: impl FnMut(ModeChange)) {
    scan_private_mode_sequences(open, bytes, |found, _| change(found));
}

/// [`scan_private_modes`], also passing with each change whether its
/// sequence is the one `open` held when the scan began. True when that
/// sequence is still open after `bytes`.
fn scan_private_mode_sequences(
    open: &mut OpenSequence,
    bytes: &[u8],
    mut change: impl FnMut(ModeChange, bool),
) -> bool {
    let mut carried = open.is_open();
    let mut rest = bytes;
    while let Some((&byte, after)) = rest.split_first() {
        // Every sequence the scan reads begins at an ESC, which ends the
        // carried one. Outside a sequence no other byte does anything, so
        // the scan goes straight to the next ESC and costs per output byte
        // about what a search for that byte does.
        if !open.is_open() {
            let Some(at) = memchr::memchr(0x1b, rest) else {
                break;
            };
            carried = false;
            *open = OpenSequence::Escape;
            rest = &rest[at + 1..];
            continue;
        }
        carried &= byte != 0x1b;
        open.step(byte, &mut |found| change(found, carried));
        rest = after;
    }
    carried && open.is_open()
}

/// A DSR cursor-position query. Something has to answer this or the PTY stalls:
/// on Windows it is ConPTY's OWN startup handshake -- conhost emits it before
/// it will pump the child's output, so an unanswered query wedges the session
/// with this 4-byte string as the entire scrollback and the child never runs.
/// It is not a shell behavior: `powershell.exe` 5.1 and `cmd.exe` both stall
/// identically. On unix only a foreground program queries, and only when it
/// wants the answer.
const DSR_CURSOR_QUERY: &[u8] = b"\x1b[6n";
/// The minimal CPR the library answers a [`DSR_CURSOR_QUERY`] with when nothing
/// else did. Row/column 1;1 is a deliberate floor rather than a real reading:
/// the library has no terminal grid to measure, and every consumer observed
/// here only needs SOME well-formed answer to proceed. An attached frontend
/// answers with the true position and takes precedence (see
/// [`Session::take_due_dsr_answer`]).
const DSR_CURSOR_REPORT: &[u8] = b"\x1b[1;1R";
/// How long a [`DSR_CURSOR_QUERY`] is left for an attached frontend to answer
/// before the library answers it. Long enough that a live frontend round trip
/// wins the race in ordinary interactive use, short enough that a headless
/// session (tests, a server-side team spawn) is not visibly delayed.
const DSR_ANSWER_GRACE_MS: i64 = 150;
/// The replay tail the restart manifest carries per session, which is all an
/// import without a ring file beside the PTY (a partial store) restores.
#[cfg(target_os = "linux")]
const FDSTORE_REPLAY_BYTES: usize = 128 * 1024;
/// How long a PTY reader that cannot watch its registry's [`ReaderWake`]
/// waits for output before it looks for a stop request again. It bounds how
/// long such a reader keeps a restart seal waiting.
#[cfg(target_os = "linux")]
const READER_STOP_FALLBACK_POLL: Duration = Duration::from_secs(1);
/// Reads a stopping reader may still take from a PTY that keeps producing
/// output, so a child that never pauses cannot hold the seal. What it leaves
/// stays in the PTY for the next process.
#[cfg(target_os = "linux")]
const READER_STOP_DRAIN_READS: usize = 64;

/// Completion handshake for exit and a Linux restart seal. The seal
/// asks the reader to stop and waits until it has recorded its last read, so
/// the final manifest's `seq` ends at the last byte this process took from the
/// PTY (the parked ring file holds the bytes, the manifest a bounded tail),
/// and what the child writes afterwards stays in the PTY for the next process.
#[derive(Debug, Default)]
struct ReaderStop {
    state: Mutex<ReaderStopState>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct ReaderStopState {
    running: bool,
    #[cfg(target_os = "linux")]
    requested: bool,
}

impl ReaderStop {
    fn lock(&self) -> std::sync::MutexGuard<'_, ReaderStopState> {
        self.state.lock().expect("terminal reader stop poisoned")
    }

    #[cfg(target_os = "linux")]
    fn requested(&self) -> bool {
        self.lock().requested
    }

    #[cfg(target_os = "linux")]
    fn request(&self) {
        self.lock().requested = true;
    }

    fn set_running(&self, running: bool) {
        self.lock().running = running;
        self.changed.notify_all();
    }

    /// Whether the reader is stopped (or never ran) by `deadline`.
    #[cfg(target_os = "linux")]
    fn wait(&self, deadline: std::time::Instant) -> bool {
        self.wait_with(deadline, || {})
    }

    fn wait_with(&self, deadline: std::time::Instant, on_wait: impl FnOnce()) -> bool {
        let mut on_wait = Some(on_wait);
        let mut state = self.lock();
        while state.running {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            if let Some(on_wait) = on_wait.take() {
                on_wait();
            }
            state = self
                .changed
                .wait_timeout(state, deadline - now)
                .expect("terminal reader stop poisoned")
                .0;
        }
        true
    }
}

/// One stop descriptor per [`Registry`], the read end of a pipe that every PTY
/// reader thread the registry starts, native and imported, polls beside its
/// master with no timeout. [`Registry::request_parked_reader_stop`] marks the
/// parked sessions' [`ReaderStop`]s and then writes one byte that nobody reads,
/// so the read end stays readable and every reader wakes at once to look at
/// its own session's request. An idle reader takes no other wake.
#[derive(Debug)]
struct ReaderWake {
    /// `None` when the pipe could not be created; every reader then falls back
    /// to `READER_STOP_FALLBACK_POLL`.
    #[cfg(target_os = "linux")]
    pipe: Option<ReaderWakePipe>,
    #[cfg(target_os = "linux")]
    fired: AtomicBool,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct ReaderWakePipe {
    read: filedescriptor::FileDescriptor,
    write: Mutex<filedescriptor::FileDescriptor>,
}

impl ReaderWake {
    fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            pipe: match filedescriptor::Pipe::new() {
                Ok(pipe) => Some(ReaderWakePipe {
                    read: pipe.read,
                    write: Mutex::new(pipe.write),
                }),
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "no PTY reader stop pipe; readers look for a stop request once a second"
                    );
                    None
                }
            },
            #[cfg(target_os = "linux")]
            fired: AtomicBool::new(false),
        }
    }
}

#[cfg(target_os = "linux")]
impl ReaderWake {
    /// The descriptor a reader polls for the wake, if there is one.
    fn fd(&self) -> Option<RawFd> {
        self.pipe.as_ref().map(|pipe| pipe.read.as_raw_fd())
    }

    /// Make the descriptor readable, once; it stays readable from then on.
    fn wake(&self) {
        if self.fired.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(pipe) = self.pipe.as_ref() else {
            return;
        };
        let mut write = pipe.write.lock().expect("terminal reader wake poisoned");
        if let Err(error) = write.write_all(&[1]) {
            tracing::warn!(
                error = %error,
                "PTY reader stop pipe write failed; idle readers keep the seal waiting"
            );
        }
    }
}

/// A PTY reader's own view of its wait: how many reads it took after a stop
/// request, and whether it has seen its registry's wake without a request of
/// its own.
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
struct ReaderWait {
    drained: usize,
    wake_seen: bool,
}

/// Marks a session's PTY reader running for as long as the thread that owns
/// it holds this, whichever way that thread ends.
struct ReaderRunning(Arc<Session>);

impl ReaderRunning {
    fn start(session: &Arc<Session>) -> Self {
        session.reader_stop.set_running(true);
        Self(session.clone())
    }
}

impl Drop for ReaderRunning {
    fn drop(&mut self) {
        self.0.reader_stop.set_running(false);
    }
}

/// The control endpoint or bind failure a new terminal receives at spawn.
#[derive(Debug, Clone)]
pub enum ControlSocketEnv {
    /// No control endpoint was configured.
    None,
    /// The successfully bound endpoint; non-UTF-8 paths cannot be exported.
    Bound(PathBuf),
    /// The server's bind diagnostic, carried as a spawn-time report.
    Failed(String),
}

impl ControlSocketEnv {
    fn add_to_spawn_env(&self, env: &mut ChanSpawnEnv) {
        match self {
            Self::None => {}
            Self::Bound(path) => {
                if let Some(path) = path.to_str() {
                    env.set("CHAN_CONTROL_SOCKET", path);
                }
            }
            Self::Failed(detail) => {
                // A diagnostic must not make the environment invalid for exec.
                env.set("CHAN_CONTROL_SOCKET_ERROR", detail.replace('\0', "\\0"));
            }
        }
    }
}

/// Per-tenant settings every PTY spawn reads: the workspace root, MCP path,
/// control endpoint or bind failure, and terminal config.
#[derive(Debug, Clone)]
pub struct RegistryConfig {
    pub workspace_root: PathBuf,
    pub mcp_socket_path: Option<PathBuf>,
    pub control_socket: ControlSocketEnv,
    pub terminal: TerminalConfig,
}

/// The live settings and devserver identity sampled for one PTY spawn.
struct SessionSpawnConfig {
    config: RegistryConfig,
    library_id: Option<String>,
}

/// What a tenant's terminals run when an open request names no command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TenantProgram {
    /// One command line through the login shell (`$SHELL -lc`), so a connect
    /// script sees the profile-exported PATH and gets a real PTY for its
    /// prompts. Echoed as the session's banner.
    Shell(String),
    /// An argv exec'd as given, execvp style: never joined into a string and
    /// never re-parsed by a shell, so a launcher's `bash -c "<script>"`
    /// reaches the PTY as three items. Non-empty. No banner.
    Exec(Vec<OsString>),
}

/// The program one PTY spawn runs, resolved from the request and the tenant
/// default. The banner rides only the shell arm, so an exec session cannot
/// announce a command line it does not have.
enum SpawnProgram {
    /// `opts.command` (or the interactive shell) through `command_builder`;
    /// `announce` echoes the tenant-default banner.
    Shell { announce: bool },
    /// Exec the argv directly; `opts.command` is `None`.
    Exec(Vec<OsString>),
}

/// A tenant's live terminal sessions, keyed by session id. The `/ws`
/// handler, the control socket and the host create, attach, write to and
/// close sessions through it.
#[derive(Debug)]
pub struct Registry {
    config: RegistryConfig,
    library_id: OnceLock<String>,
    /// Whether this registry's sessions take part in OSC 7501 program status.
    /// Starts from the config and follows [`Registry::set_program_status`].
    /// Each session carries the word under its own output lock.
    program_status: AtomicBool,
    /// The tmux control-mode policy: the master switch and the trusted
    /// foreground names. Starts from the config and follows
    /// [`Registry::set_tmux`]; read once for each PTY spawn and by every live
    /// session's gate on a change.
    tmux: Mutex<TerminalTmuxConfig>,
    /// How the host mints and drops chan windows for a tmux connection's
    /// windows; absent, a connection's panes belong to no window.
    tmux_windows: Mutex<Option<Arc<dyn TmuxWindowHook>>>,
    /// The control session of each live tmux connection, so a pane session's
    /// request of the connection reaches the session that holds it.
    tmux_controls: Mutex<HashMap<TmuxConnectionId, Weak<Session>>>,
    /// Per control session, the window its tab came from and the control
    /// window it moved to, until the source is told to drop the tab: after
    /// the connection's first tmux window is minted, or at its end, so a
    /// desktop whose only window ran `tmux -CC` has a window to show before
    /// that one empties and closes.
    tmux_pending_releases: Mutex<HashMap<String, (String, String)>>,
    /// Last known `terminal.profiles` / `terminal.default_profile`, sampled
    /// once for each PTY spawn. Workspace servers push config changes into
    /// this cell, and a long-lived terminal-only tenant, which has no
    /// settings route or config-change push channel, installs
    /// `terminal_profiles_resolver` to pull them: the boot-time `config`
    /// snapshot cannot answer for a file the user edits later, and the
    /// endpoint that feeds the picker reads the LIVE config. A cell that
    /// only one of the two consults is a picker that lists a shell clicking
    /// it will not open.
    terminal_profiles: Mutex<TerminalProfilePrefs>,
    /// Optional spawn-time profile pull for a terminal-only tenant. Kept
    /// absent on workspace registries, whose config-change path updates
    /// `terminal_profiles` directly.
    terminal_profiles_resolver: Mutex<Option<TerminalProfilesResolver>>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// Ids of sessions closed explicitly or removed after their exit, with
    /// how each ended, most recent last, bounded by [`ENDED_SESSION_IDS_CAP`].
    /// A window that was not attached when its terminal ended (reconnecting,
    /// reloading, restoring a saved layout) still holds the tab and reattaches
    /// by this id; it must learn the tab is closed or its process exited
    /// instead of getting a fresh shell under the tab's name. Written under
    /// the `sessions` lock in the same critical section as the removal, so a
    /// reattach that misses the session always sees the id.
    ended_ids: Mutex<VecDeque<(String, SessionEnd)>>,
    /// Names settled for a create/restart whose PTY is still spawning. A
    /// reservation prevents another caller from receiving the same name
    /// without holding `sessions` across openpty/fork/exec.
    name_reservations: Mutex<HashSet<String>>,
    /// Last PTY process exit observed in this registry. This is sticky at the
    /// tenant/registry level so a control-terminal poller can still see the
    /// script exit after an attached terminal websocket removes the session.
    last_exit: Arc<Mutex<Option<TerminalExit>>>,
    /// Fires whenever the live roster changes (create / close / restart /
    /// broadcast-toggle), and, through the installed window presence, when
    /// a window that holds a session gains its first socket or loses its
    /// last one. The roster
    /// broadcaster task awaits this and republishes a fresh snapshot onto
    /// the `/ws` bus so every window's SPA sees the same cross-window
    /// terminal set. `Notify` coalesces bursts into one wakeup (natural
    /// debounce) and stores a permit when no waiter is parked, so a change
    /// is never missed.
    roster_notify: Arc<Notify>,
    /// Coalesces title and attach requests for the one foreground-name sampler.
    program_refresh: Arc<Notify>,
    /// The tenant's window presence, which the roster reads for each
    /// session's `window_live` (see [`Registry::install_window_presence`]).
    /// Absent, no window reads as live.
    window_presence: OnceLock<Arc<WindowPresence>>,
    /// What this tenant's terminals run on their PTY when an open request
    /// carries no command of its own: a shell command line through the
    /// login shell, or an argv exec'd directly. `None` keeps the user's
    /// default interactive shell. A single-purpose terminal tenant (a
    /// window whose PTY runs a connect script, a default-terminal launch)
    /// sets it once at creation.
    default_program: Mutex<Option<TenantProgram>>,
    /// Window ids (the `?w=` session-blob key) that currently have a durable
    /// saved layout blob. Maintained by the session routes: a `PUT
    /// /api/session?w=W` marks W persisted, a `DELETE` forgets it. Drives the
    /// persistence-based session lifetime (see [`Registry::prune_idle_at`]): a
    /// persisted window's detached sessions survive a client disconnect
    /// indefinitely (browser-tab semantics -- reattach on reconnect), while a
    /// window with no durable blob is an orphan and its detached sessions are
    /// reaped after a grace. The durable blob store is the source of truth;
    /// this set is the in-process cache the pruner consults without touching
    /// disk. It tracks marks for THIS process's lifetime -- sessions never
    /// outlive the process (PTYs die with it), so it needs no startup seed.
    persisted_windows: Mutex<HashSet<String>>,
    /// Sessions a window handed to another window by a cross-window move,
    /// keyed by session id with the window that moved them out. The source
    /// window's discard can reach the registry before the target's attach
    /// rebinds the session, so [`forget_window`](Self::forget_window) spares
    /// these. A move-out that names its session records only that one, so any
    /// other session still bound to the source is reaped with it. An entry ends
    /// when the target attaches or the source's discard consumes it; a target
    /// that never attaches leaves the session to the orphan reap, since its
    /// window is no longer persisted.
    moved_out: Mutex<HashMap<String, String>>,
    /// Optional hook fired when [`reap_exited`](Self::reap_exited) reaps a
    /// session that owns a window: the host installs it (on the SHARED terminal
    /// tenant only) to drop the standalone terminal's window-feed row when its
    /// PTY exits, so it does not linger. A workspace tenant
    /// leaves this unset -- a pane's death must never close its workspace window.
    window_reaper: Mutex<Option<WindowReaper>>,
    /// Serializes window-row hooks, native claims, exit answers, and windowed
    /// publish/rebind transitions without holding `sessions` across blocking
    /// `WindowReaper` or `WindowRegistry` saves, so shutdown (`close_all`) can
    /// always drain live sessions while a reaper save is blocked.
    /// Lock order: `window_lifecycle` -> `sessions` -> leaf locks.
    window_lifecycle: Mutex<()>,
    /// Native exit answers that removed a row in this registry's lifetime.
    /// Checked under `window_lifecycle` and `sessions` at publish/rebind, so a
    /// PTY spawned concurrently with an accepted close cannot enter its reap.
    /// Only an answered native exit adds an id; legacy window ids stay valid.
    native_closed_windows: Mutex<HashSet<String>>,
    /// Optional hook fired on an EXPLICIT window discard (via
    /// [`reap_window_layout`](Self::reap_window_layout)) to delete the standalone
    /// terminal window's durable layout blob from the chan-server `terminal_blob`
    /// store, which chan-library cannot reach directly. The host wires this on
    /// the persisted terminal tenant only. Deliberately NOT fired from
    /// [`reap_exited`](Self::reap_exited): a persisted terminal whose PTY exits
    /// keeps its blob so the window resurrects on reconnect; only an explicit
    /// discard drops it.
    blob_reaper: Mutex<Option<BlobReaper>>,
    /// Systemd fd-store parking hook (see [`Registry::install_fd_parker`]).
    /// `None` on every non-systemd serving path.
    #[cfg(target_os = "linux")]
    fd_parker: Mutex<Option<FdStoreParker>>,
    /// The stop descriptor every PTY reader this registry starts polls.
    reader_wake: Arc<ReaderWake>,
    /// Per-PTY-life epoch source. Each spawn (create OR restart) takes the next
    /// value and stamps it on the session, so a reattach can prove its `since`
    /// cursor was counted in the SAME incarnation: a restart reuses the session
    /// id but resets `seq` to 0, so without the bumped generation a stale client
    /// `since` cursor would desync silently (empty replay, no warning).
    generation_counter: AtomicU64,
    /// Unit-test seam that pins multiple creators after reservation but before
    /// PTY spawn, proving overlap without scheduler timing assumptions.
    #[cfg(test)]
    spawn_barrier: Mutex<Option<Arc<std::sync::Barrier>>>,
}

/// Holds terminal admission until a native exit answer has checked its row.
/// Acquired only for the shared terminal tenant, after the host tenant lock.
/// The callback order is window_lifecycle -> window registry; `sessions` is
/// never held across a window-registry save so shutdown (`close_all`) cannot
/// block on a held reaper.
pub(crate) struct NativeWindowIdle<'a> {
    _lifecycle: MutexGuard<'a, ()>,
    closed: MutexGuard<'a, HashSet<String>>,
    window: String,
}

impl NativeWindowIdle<'_> {
    pub(crate) fn mark_closed(&mut self) {
        self.closed.insert(self.window.clone());
    }
}

/// Host-installed hook to reap a terminal WINDOW row when its session is reaped.
/// Takes the reaped session's `window_id`. See
/// [`Registry::install_window_reaper`]. A newtype so [`Registry`] keeps deriving
/// `Debug` (a bare `dyn Fn` does not implement it).
#[derive(Clone)]
pub struct WindowReaper {
    exited: Arc<WindowExited>,
    active: Arc<WindowActive>,
}

/// Whether a viewer still owns the exited terminal's surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowExit {
    /// Delivering an exit frame must preserve an unclaimed viewer's window.
    Attached,
    /// The last detached session was reaped by the host.
    Detached,
}

type WindowExited = dyn Fn(&str, &str, u64, WindowExit) + Send + Sync;
type WindowActive = dyn Fn(&str, Option<crate::windows::NativeTerminalExit>) + Send + Sync;

impl WindowReaper {
    /// Observe detached reaping by window id, preserving the legacy hook's
    /// attached-viewer behavior.
    pub fn new(f: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self::with_lifecycle(
            move |window, _, _, source| {
                if source == WindowExit::Detached {
                    f(window);
                }
            },
            |_, _| {},
        )
    }

    /// Observe the exact exited incarnation and invalidate a pending exit
    /// when a shell starts or is rebound to a window.
    pub fn with_lifecycle(
        exited: impl Fn(&str, &str, u64, WindowExit) + Send + Sync + 'static,
        active: impl Fn(&str, Option<crate::windows::NativeTerminalExit>) + Send + Sync + 'static,
    ) -> Self {
        Self {
            exited: Arc::new(exited),
            active: Arc::new(active),
        }
    }

    fn call(&self, window_id: &str, session: &str, generation: u64, source: WindowExit) {
        (self.exited)(window_id, session, generation, source)
    }
}

impl std::fmt::Debug for WindowReaper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WindowReaper(..)")
    }
}

/// Host-installed hook to delete a discarded terminal window's durable layout
/// blob (the chan-server `terminal_blob` store, which chan-library can't reach).
/// Takes the discarded `window_id`. See [`Registry::install_blob_reaper`]. A
/// newtype so [`Registry`] keeps deriving `Debug` (a bare `dyn Fn` does not).
#[derive(Clone)]
pub struct BlobReaper(Arc<dyn Fn(&str) + Send + Sync>);

impl BlobReaper {
    /// Wrap a closure taking the discarded window's `window_id`.
    pub fn new(f: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    fn call(&self, window_id: &str) {
        (self.0)(window_id)
    }
}

impl std::fmt::Debug for BlobReaper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BlobReaper(..)")
    }
}

/// The user's declared profiles and their chosen default, as one value so a
/// refresh cannot land half of the pair.
#[derive(Debug, Clone, Default)]
pub struct TerminalProfilePrefs {
    pub profiles: Vec<TerminalProfile>,
    pub default_profile: Option<String>,
}

/// Spawn-time `terminal.profiles` pull for registries that cannot receive a
/// config-change push. `Some` is a successful read; `None` asks the registry
/// to retain its last known value.
#[derive(Clone)]
pub struct TerminalProfilesResolver(Arc<dyn Fn() -> Option<TerminalProfilePrefs> + Send + Sync>);

impl TerminalProfilesResolver {
    pub fn new(f: impl Fn() -> Option<TerminalProfilePrefs> + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    fn resolve(&self) -> Option<TerminalProfilePrefs> {
        (self.0)()
    }
}

impl std::fmt::Debug for TerminalProfilesResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TerminalProfilesResolver(..)")
    }
}

/// Namespace prefix for chan PTY entries in the systemd fd store.
#[cfg(target_os = "linux")]
pub const FDSTORE_FD_PREFIX: &str = "chan.pty.";

/// The fd-store entry name for a session incarnation:
/// `chan.pty.<session_id>.<child_pid>`. Session ids are 32 hex chars and the
/// pid is the last dot-separated segment (0 when the spawn reported no pid),
/// so consumers can parse the pid without knowing the id shape. A restart
/// mints a new name because the child pid changes.
#[cfg(target_os = "linux")]
pub fn fdstore_fd_name(session_id: &str, child_pid: Option<u32>) -> String {
    format!("{FDSTORE_FD_PREFIX}{session_id}.{}", child_pid.unwrap_or(0))
}

/// Namespace prefix for the ring files parked beside chan PTY entries. A
/// different prefix, so no consumer parsing a PTY name for its child pid
/// can mistake a ring file for a PTY.
#[cfg(target_os = "linux")]
pub const FDSTORE_RING_FD_PREFIX: &str = "chan.ring.";

/// The fd-store entry name of a session incarnation's ring file, derived
/// like [`fdstore_fd_name`]: `chan.ring.<session_id>.<child_pid>`.
#[cfg(target_os = "linux")]
pub fn fdstore_ring_fd_name(session_id: &str, child_pid: Option<u32>) -> String {
    format!(
        "{FDSTORE_RING_FD_PREFIX}{session_id}.{}",
        child_pid.unwrap_or(0)
    )
}

/// Store-side half of continuous PTY parking. The devserver implements this
/// against the systemd fd store; the registry drives it from session
/// lifecycle events. Absent (never installed) on every non-systemd serving
/// path, which keeps those paths byte-identical.
#[cfg(target_os = "linux")]
pub trait FdStorePark: Send + Sync {
    /// Store every `(fd_name, fd)` of one session (its PTY master, then its
    /// ring file when it has one) AND durably commit the restart manifest
    /// before returning. The caller has already made the session's
    /// provisional parked state visible, so the commit's snapshot includes
    /// it. `false` means NONE of the fds is stored (the implementation
    /// rolled back) and the caller must clear the provisional state.
    fn park(&self, fds: &[(&str, std::os::fd::BorrowedFd<'_>)]) -> bool;
    /// [`park`](Self::park) without the manifest commit, which the caller
    /// makes once for many parks: the activation reconcile parks every
    /// session that needs it, then activation rewrites the manifest. Until
    /// that commit the manifest does not name these fds, and a boot removes
    /// the stored fds its manifest does not name, so a crash before it
    /// restores those sessions as the previous manifest describes them. The
    /// default parks and commits.
    fn park_deferring_commit(&self, fds: &[(&str, std::os::fd::BorrowedFd<'_>)]) -> bool {
        self.park(fds)
    }
    /// Remove every one of `fd_names` from the store. Manifest republication
    /// may be deferred: a manifest entry without a stored fd is skipped and
    /// cleaned at the next boot, so staleness in this direction is safe.
    fn unpark(&self, fd_names: &[&str]);
    /// Accept an inherited fd that the store already retains under
    /// `fd_name` (boot restore). No store call; `false` refuses adoption
    /// and the caller clears the provisional state.
    fn adopt(&self, fd_name: &str) -> bool;
    /// Manifest-relevant metadata of a parked session changed (e.g. a
    /// cross-window move rebound `window_id`).
    fn changed(&self);
}

/// Cloneable handle to the installed [`FdStorePark`] hook. A newtype so
/// [`Registry`] and `Session` keep deriving `Debug`.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct FdStoreParker(Arc<dyn FdStorePark>);

#[cfg(target_os = "linux")]
impl FdStoreParker {
    pub fn new(hook: impl FdStorePark + 'static) -> Self {
        Self(Arc::new(hook))
    }

    fn park(&self, fds: &[(&str, std::os::fd::BorrowedFd<'_>)], commit: ManifestCommit) -> bool {
        match commit {
            ManifestCommit::Now => self.0.park(fds),
            ManifestCommit::Deferred => self.0.park_deferring_commit(fds),
        }
    }

    fn unpark(&self, fd_names: &[&str]) {
        self.0.unpark(fd_names)
    }

    fn adopt(&self, fd_name: &str) -> bool {
        self.0.adopt(fd_name)
    }

    fn changed(&self) {
        self.0.changed()
    }
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for FdStoreParker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FdStoreParker(..)")
    }
}

/// Whether a park commits the restart manifest itself, or leaves the commit
/// to the caller (see [`FdStorePark::park_deferring_commit`]).
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManifestCommit {
    Now,
    Deferred,
}

/// A session's live fd-store reservation: the entry names plus the hook that
/// manages them, taken exactly once on the first close/exit path to reach it.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct ParkedFd {
    name: String,
    /// The ring file's entry name, when the ring is parked beside the PTY.
    ring_name: Option<String>,
    parker: FdStoreParker,
}

#[cfg(target_os = "linux")]
impl ParkedFd {
    fn names(&self) -> Vec<&str> {
        std::iter::once(self.name.as_str())
            .chain(self.ring_name.as_deref())
            .collect()
    }
}

/// Parse the ordinal from a default `Terminal-N` name for lowest-free
/// numbering. Bare `Terminal` counts as `1` (matching the frontend
/// `nextTerminalTitle` regex `^Terminal(?:-(\d+))?$`). Any non-default name
/// (`build`, a team `lead-2`, ...) returns `None` so it never occupies a
/// numbering slot. `Terminal-0` and malformed forms (`Terminal-`,
/// `Terminal-1x`) are rejected.
fn parse_terminal_ordinal(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("Terminal")?;
    if rest.is_empty() {
        return Some(1);
    }
    rest.strip_prefix('-')?
        .parse::<u64>()
        .ok()
        .filter(|&n| n >= 1)
}

/// The spawn environment keys chan sets for itself. A spawn writes them only
/// by iterating this list, after the caller's entries, so chan's value
/// wins, and a key chan leaves unset for a spawn is removed rather than
/// inherited from the server's own environment. Because a caller's value for
/// one of them could never reach the child, the server refuses a request that
/// sets one ([`chan_overrides_spawn_env`]). Every other key, a caller-set
/// `CHAN_AGENT` or `CHAN_HOME` included, reaches the child as given, except
/// where two spawn steps that also run after the caller's entries change it:
/// when the first of `LC_ALL`, `LC_CTYPE` and `LANG` set, by the caller or
/// else the server, names no UTF-8 codeset, `LANG` becomes `C.UTF-8` and
/// `LC_ALL` and `LC_CTYPE` are removed, a caller's included; and on Windows
/// the profile's PATH needs and chan's bin dir are prepended to the caller's
/// `PATH`.
pub const CHAN_SPAWN_ENV_KEYS: [&str; 16] = [
    "CHAN",
    "CHAN_TERMINAL",
    "CHAN_SESSION_ID",
    // Accepted when it restates the request's own tab name, the value chan
    // sets: the SPA's team dialog and saved team configs carry each member's
    // handle here beside the same name.
    "CHAN_TAB_NAME",
    "CHAN_TAB_GROUP",
    "CHAN_WINDOW_ID",
    "CHAN_CONTROL_SOCKET",
    "CHAN_CONTROL_SOCKET_ERROR",
    "CHAN_LIBRARY_ID",
    "CHAN_WORKSPACE_PATH",
    "CHAN_WORKSPACE_NAME",
    "CHAN_MCP_SERVER_NAME",
    "CHAN_MCP_SOCKET",
    "CHAN_MCP_COMMAND",
    "CHAN_MCP_COMMAND_JSON",
    "CHAN_MCP_SERVER_JSON",
];

/// Whether a child's environment keys ignore case: on Windows portable-pty
/// folds every key it is given with Unicode lowercasing and keeps the later
/// of two that fold alike, so a caller's `Path` or `chan_mcp_socket` is the
/// variable chan's `PATH` or `CHAN_MCP_SOCKET` replaces.
const ENV_KEYS_IGNORE_CASE: bool = cfg!(windows);

/// Whether `a` and `b` name one variable in a child's environment, folded
/// as portable-pty folds them when `ignore_case`.
fn same_env_key(a: &str, b: &str, ignore_case: bool) -> bool {
    a == b || (ignore_case && a.to_lowercase() == b.to_lowercase())
}

/// Whether `key` is one chan sets for itself at spawn
/// ([`CHAN_SPAWN_ENV_KEYS`]), compared as the child's environment compares
/// keys.
pub fn is_chan_spawn_env_key(key: &str) -> bool {
    is_chan_spawn_env_key_on(key, ENV_KEYS_IGNORE_CASE)
}

fn is_chan_spawn_env_key_on(key: &str, ignore_case: bool) -> bool {
    CHAN_SPAWN_ENV_KEYS
        .iter()
        .any(|chan_key| same_env_key(chan_key, key, ignore_case))
}

/// Whether chan's own entry would overwrite a caller's `key=value` in a
/// spawn whose tab is named `tab_name`, so a request carrying it must be
/// refused: any key on [`CHAN_SPAWN_ENV_KEYS`] except a `CHAN_TAB_NAME` that
/// restates the tab name.
pub fn chan_overrides_spawn_env(key: &str, value: &str, tab_name: Option<&str>) -> bool {
    chan_overrides_spawn_env_on(key, value, tab_name, ENV_KEYS_IGNORE_CASE)
}

fn chan_overrides_spawn_env_on(
    key: &str,
    value: &str,
    tab_name: Option<&str>,
    ignore_case: bool,
) -> bool {
    is_chan_spawn_env_key_on(key, ignore_case)
        && !(same_env_key(key, "CHAN_TAB_NAME", ignore_case) && Some(value) == tab_name)
}

/// The value the child gets for `key` from `env`, keys matched as the
/// child's environment matches them. Of keys that fold alike it is the last
/// in the map's order: the spawn applies a caller's entries in that order,
/// and portable-pty keeps the later one.
fn env_value<'a>(
    env: &'a BTreeMap<String, String>,
    key: &str,
    ignore_case: bool,
) -> Option<&'a String> {
    env.iter()
        .rev()
        .find(|(candidate, _)| same_env_key(candidate, key, ignore_case))
        .map(|(_, value)| value)
}

/// chan's own entries for one spawn. It applies exactly the keys of
/// [`CHAN_SPAWN_ENV_KEYS`], so a key chan sets is refused at validation by
/// being on that list; setting one that is not on it is a bug the debug
/// assertion catches in every test whose spawn sets it.
#[derive(Debug, Default)]
struct ChanSpawnEnv(BTreeMap<&'static str, String>);

impl ChanSpawnEnv {
    fn set(&mut self, key: &'static str, value: impl Into<String>) {
        debug_assert!(
            is_chan_spawn_env_key(key),
            "{key} is set at spawn but missing from CHAN_SPAWN_ENV_KEYS"
        );
        self.0.insert(key, value.into());
    }

    /// Set every listed key this spawn has a value for and remove the rest.
    fn apply(&self, cmd: &mut portable_pty::CommandBuilder) {
        for key in CHAN_SPAWN_ENV_KEYS {
            match self.0.get(key) {
                Some(value) => cmd.env(key, value),
                None => cmd.env_remove(key),
            }
        }
    }
}

/// Broadcast group default. A terminal with no explicit group belongs to
/// this group; it is never special-cased, just the value absence resolves
/// to (mirrors the SPA's `terminalTabGroup`).
pub const DEFAULT_TERMINAL_GROUP: &str = "default";

/// The server-authoritative terminal identity used by inventory, targeting,
/// and broadcast routing. Name and group share one mutex-backed value so no
/// reader can observe a pair assembled across two metadata commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTerminalMetadata {
    pub name: Option<String>,
    pub group: String,
}

/// The spawn request for a new session: PTY size, tab identity, owning
/// window, cwd, command, environment and shell profile.
#[derive(Debug, Clone)]
pub struct CreateOptions {
    pub size: PtySize,
    pub tab_name: Option<String>,
    /// Broadcast group label. `None` resolves to `DEFAULT_TERMINAL_GROUP`.
    /// Stored per live session so `cs term list` / `term write` can
    /// resolve groups server-side, and exported as `$CHAN_TAB_GROUP`.
    pub tab_group: Option<String>,
    pub window_id: Option<String>,
    pub mcp_env: bool,
    pub cwd: Option<PathBuf>,
    pub command: Option<String>,
    pub env: BTreeMap<String, String>,
    /// Id of the shell profile to spawn. `None` uses the configured default
    /// profile, and failing that the built-in default shell, so a client that
    /// never names a profile still spawns a shell.
    ///
    /// Carried on the session (not just the request) so a restart reproduces
    /// the shell the tab was opened with.
    pub profile: Option<String>,
}

/// Best-effort SPA layout coordinates supplied by a terminal WebSocket
/// attachment. Grouping them keeps the session creation API from growing one
/// positional argument per layout axis.
#[derive(Debug, Default)]
pub struct TerminalPlacement {
    pub pane_id: Option<String>,
    pub side: Option<PaneSide>,
    pub tab_id: Option<String>,
}

/// Optional per-call overrides for [`Registry::restart`], applied onto the
/// session's own `restart_options()`. `default()` (every field `None`)
/// restarts the session exactly as it was spawned.
#[derive(Debug, Clone, Default)]
pub struct RestartOverrides {
    pub tab_name: Option<String>,
    /// Outer `None` keeps the existing group; `Some(None)` sets the
    /// default group; `Some(Some(g))` sets group `g`.
    pub tab_group: Option<Option<String>>,
    pub window_id: Option<String>,
    /// The team-bootstrap orchestrator overrides command + env to flip the
    /// host's pre-existing PTY into the lead's session (e.g. host's shell ->
    /// lead's `claude` command). When `None`, restart preserves the original
    /// spawn command/env.
    pub command: Option<String>,
    pub env: Option<BTreeMap<String, String>>,
    /// Switch the tab to a different shell profile. `None` restarts with the
    /// profile the session was spawned with -- restart means "same shell
    /// again", so changing it has to be asked for explicitly, exactly like
    /// `command` and `env` above. An exec session runs no shell, so it
    /// ignores a profile.
    pub profile: Option<String>,
}

/// Read-only view of a live terminal session, for the control socket's
/// `cs term list`. The control socket holds a read handle to the
/// `Registry` and renders these grouped by `tab_group`.
#[derive(Debug, Clone)]
pub struct TerminalSessionSummary {
    pub session_id: String,
    /// Retained program reports, including seen completions and chan's requests.
    pub program_status: Arc<ProgramStatusSnapshot>,
    pub tab_name: Option<String>,
    /// Name injected into this PTY incarnation. `None` only when provenance
    /// is genuinely unknown (for example, an imported legacy manifest).
    pub spawn_name: Option<String>,
    /// Resolved group (never empty; `DEFAULT_TERMINAL_GROUP` when unset).
    pub tab_group: String,
    /// The window that owns this session (the `?w=` key), or `None` for a session
    /// created outside a browser window. The control socket resolves it to the
    /// owning window's kind + connected state for `cs term list`.
    pub window_id: Option<String>,
    /// The SPA pane + tab this session was last attached under, threading
    /// window->pane->tab for `cs term list`. Best-effort: `None` until a browser
    /// attaches, and re-bound on split/move.
    pub pane_id: Option<String>,
    pub side: Option<PaneSide>,
    pub tab_id: Option<String>,
    pub cwd: Option<PathBuf>,
    /// Logical messages still waiting in this session's write queue. The same
    /// count the SPA badge shows, so `cs terminal list --json` can observe a
    /// drain from outside a browser.
    pub queue_depth: usize,
    /// The submit agent this session's terminal runs, derived server-side
    /// from its spawn command and `CHAN_AGENT` (the same rule the SPA session
    /// frame uses). `None` is a shell session with no submit chord. Exposed
    /// so a `cs terminal write` sender can discover a target's agent at
    /// runtime instead of guessing it.
    pub agent: Option<SubmitAgent>,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredPtySize {
    pub rows: u16,
    pub cols: u16,
    pub pixel_width: u16,
    pub pixel_height: u16,
}

#[cfg(target_os = "linux")]
impl From<PtySize> for StoredPtySize {
    fn from(size: PtySize) -> Self {
        Self {
            rows: size.rows,
            cols: size.cols,
            pixel_width: size.pixel_width,
            pixel_height: size.pixel_height,
        }
    }
}

#[cfg(target_os = "linux")]
impl From<StoredPtySize> for PtySize {
    fn from(size: StoredPtySize) -> Self {
        Self {
            rows: size.rows,
            cols: size.cols,
            pixel_width: size.pixel_width,
            pixel_height: size.pixel_height,
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FdStoreSessionMeta {
    pub tenant_prefix: String,
    pub session_id: String,
    pub tab_name: Option<String>,
    pub tab_group: Option<String>,
    /// Immutable name/group injected into the current PTY incarnation.
    /// Defaults preserve compatibility with manifests written before spawn
    /// provenance was persisted; missing values remain unknown on import.
    #[serde(default)]
    pub spawn_name: Option<String>,
    #[serde(default)]
    pub spawn_group: Option<String>,
    pub window_id: Option<String>,
    pub pane_id: Option<String>,
    #[serde(default)]
    pub side: Option<PaneSide>,
    pub tab_id: Option<String>,
    pub cwd: Option<PathBuf>,
    pub command: Option<String>,
    pub env: BTreeMap<String, String>,
    /// Shell profile the session was spawned with. `#[serde(default)]` so a
    /// manifest entry without one imports as "no profile", i.e. the built-in
    /// default shell.
    #[serde(default)]
    pub profile: Option<String>,
    pub mcp_env: bool,
    pub child_pid: Option<u32>,
    pub size: StoredPtySize,
    pub seq: u64,
    pub generation: u64,
    pub alt_screen: bool,
    pub private_modes: Vec<u16>,
    /// Restored only beside an intact, exact-position ring from a sealed manifest.
    /// An absent field starts with no status.
    #[serde(default)]
    pub program_status: Option<StoredProgramStatus>,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct FdStoreManifestEntry {
    /// The fd-store entry name this session's PTY master is parked under.
    pub fd_name: String,
    /// The fd-store entry name of the ring file parked beside it, when the
    /// session has one.
    pub ring_fd_name: Option<String>,
    pub meta: FdStoreSessionMeta,
    /// Start time captured before the fresh child can be reaped, or retained
    /// from its verified import. Missing capture stays absent on every write.
    pub child_start_time: Option<u64>,
    /// Bounded tail of the server replay ring, carried through the restart
    /// manifest for an import that has no ring file beside the PTY.
    pub replay: Vec<u8>,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct FdStoreSessionImport {
    pub meta: FdStoreSessionMeta,
    /// Recorded boot and start time, required to verify a present child PID
    /// before the session is adopted. An absent PID needs no child evidence.
    pub child_identity: RecordedChildIdentity,
    pub master_fd: OwnedFd,
    /// The ring file the previous process parked beside the PTY. It wins
    /// over `meta.seq` and `replay` when it reads back intact and ends at or
    /// past that `seq`.
    pub ring_fd: Option<OwnedFd>,
    pub replay: Vec<u8>,
    /// Whether the manifest is the seal's final write, taken once the
    /// session's PTY reader stopped, so its `seq` is where the session
    /// ended. A restore from any other manifest may end behind the session.
    pub sealed_manifest: bool,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FdStoreSkippedSession {
    pub tenant_prefix: String,
    pub session_id: String,
    pub window_id: Option<String>,
    pub child_pid: Option<u32>,
    pub reason: String,
}

#[cfg(target_os = "linux")]
impl FdStoreSkippedSession {
    pub fn from_meta(meta: &FdStoreSessionMeta, reason: impl Into<String>) -> Self {
        Self {
            tenant_prefix: meta.tenant_prefix.clone(),
            session_id: meta.session_id.clone(),
            window_id: meta.window_id.clone(),
            child_pid: meta.child_pid,
            reason: reason.into(),
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FdStoreRestoreReport {
    pub restored: usize,
    pub skipped: Vec<String>,
    pub skipped_sessions: Vec<FdStoreSkippedSession>,
    /// The store names of the ring files restored sessions gave up on: one
    /// that did not open as a ring, or one that could not be reset to mirror
    /// the manifest's ring. The store still holds them, and activation parks
    /// a new ring under the same name, so the caller removes them.
    pub abandoned_ring_fds: Vec<String>,
}

#[cfg(target_os = "linux")]
impl FdStoreRestoreReport {
    pub fn skip_session(&mut self, meta: &FdStoreSessionMeta, reason: impl Into<String>) {
        let reason = reason.into();
        let session_id = if meta.session_id.is_empty() {
            "<missing>"
        } else {
            meta.session_id.as_str()
        };
        self.skipped.push(format!("session {session_id}: {reason}"));
        self.skipped_sessions
            .push(FdStoreSkippedSession::from_meta(meta, reason));
    }
}

/// One live terminal session in the cross-window roster the SPA reads to
/// render broadcast targets + indicators across every window of a tenant.
/// Unlike [`TerminalSessionSummary`] (the `cs term list` view, grouped by
/// `tab_group` with a live `cwd`), this carries the `window_id`, whether a
/// page holds that window, and the per-session `broadcast` toggle, and omits
/// the (expensive) cwd lookup: the roster is pushed on every session change
/// and every presence change of a window that holds a session, so it stays
/// cheap to build. Serialized
/// directly into the `/ws` `terminal_roster` frame and the
/// `GET /api/terminals/roster` seed body.
#[derive(Debug, Clone, Serialize)]
pub struct RosterEntry {
    pub id: String,
    pub tab_name: Option<String>,
    /// What tmux calls the pane a tmux pane session shows, absent for any
    /// other session. `tab_name` is unique among live sessions, so two panes
    /// tmux calls the same differ there by a suffix; this is the name
    /// without it, which a page shows for the pane.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmux_name: Option<String>,
    /// Resolved group (never empty; `DEFAULT_TERMINAL_GROUP` when unset),
    /// matching the SPA's `terminalTabGroup` so a group compares equal on
    /// both sides of the wire.
    pub tab_group: String,
    pub window_id: Option<String>,
    /// Whether a page holds this session's window: the tenant's window
    /// presence has a live `/ws` socket for `window_id`. False for a session
    /// with no window, and for one whose window no page holds, such as a
    /// desktop window its Hide put away or a saved window nothing has opened.
    /// Only a page flips a session's `broadcast`, so a `terminal_broadcast`
    /// command routed to such a window changes nothing, and the SPA leaves
    /// these members out of `Group broadcast` until their window is live.
    pub window_live: bool,
    /// The session's own broadcast toggle, synced from the SPA via the
    /// `set-broadcast` WS frame. Cross-window input is only fanned to
    /// members with this on (see [`Registry::broadcast_input_cross_window`]).
    pub broadcast: bool,
}

/// The tab selector every `*_matching` registry method shares: a `None` axis
/// matches every session, and naming both narrows to the intersection.
fn live_metadata_matches(
    metadata: &LiveTerminalMetadata,
    tab_name: Option<&str>,
    tab_group: Option<&str>,
) -> bool {
    tab_name.is_none_or(|name| metadata.name.as_deref() == Some(name))
        && tab_group.is_none_or(|group| metadata.group == group)
}

/// Result of enqueuing a `cs terminal write` onto the matched sessions'
/// write queues. `queued` is how many sessions accepted it, `full` how many
/// were already at `WRITE_QUEUE_CAP` (the write was dropped for those), and
/// `oversized` how many refused a body above `MAX_TERMINAL_WRITE_BYTES`.
/// `position` is the message depth after the push when EXACTLY one session
/// matched (the caller's 1-based position among the pending messages; `None`
/// for a broadcast or a full single). `diverged` lists each QUEUED session
/// whose server-derived agent disagrees with the agent the sender named, so
/// the control reply can say what was actually applied.
#[derive(Debug, Default, Clone)]
pub struct EnqueueOutcome {
    pub queued: usize,
    pub full: usize,
    pub oversized: usize,
    pub position: Option<usize>,
    pub diverged: Vec<SubmitDivergence>,
}

/// One queued session whose own derived agent disagrees with the agent the
/// sender named in `--submit`. The requested chord is applied either way;
/// this records what the session looks like from the spawn side, so the reply
/// can surface the disagreement without acting on it. `derived: None` is a
/// session whose spawn command names no agent, which is precisely the case a
/// sender overrides when an agent was started by hand inside a shell session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitDivergence {
    /// The session's tab name, or its session id when unnamed, so the reply
    /// can address the target the way the sender selected it.
    pub tab: String,
    pub derived: Option<SubmitAgent>,
}

/// Why a terminal session could not be created or reattached.
#[derive(Debug, thiserror::Error)]
pub enum CreateError {
    #[error("terminal session cap reached")]
    Capped,
    #[error("{0}")]
    FdPressure(FdPressure),
    #[error("{0}")]
    Spawn(anyhow::Error),
    /// A reattach named a session that was explicitly closed. The caller is
    /// told so rather than handed a fresh shell under that id's tab.
    #[error("terminal session was closed")]
    Closed,
    /// A reattach named a session that was removed after its exit. The caller
    /// is told the exit rather than handed a fresh shell under that id's tab.
    #[error("terminal session exited")]
    Exited(TerminalExit),
}

/// A spawn refused for descriptor headroom: the open fds, the process limit,
/// and the headroom a new PTY needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FdPressure {
    pub open: u64,
    pub limit: u64,
    pub required: u64,
}

impl std::fmt::Display for FdPressure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "too many open files to start terminal: {}/{} open, need {} fd headroom",
            self.open, self.limit, self.required
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CloseReason {
    Idle,
    Workspace,
    Shutdown,
    /// The PTY remains in the fd store for the next process to restore.
    #[serde(rename = "parked")]
    Parked,
    Explicit,
    Capped,
}

impl CloseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            CloseReason::Idle => "idle",
            CloseReason::Workspace => "workspace",
            CloseReason::Shutdown => "shutdown",
            CloseReason::Parked => "parked",
            CloseReason::Explicit => "explicit",
            CloseReason::Capped => "capped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum TerminalExit {
    Code { code: u32 },
    Signal { signal: String },
    Unknown,
}

impl TerminalExit {
    fn from_status(status: &portable_pty::ExitStatus) -> Self {
        if let Some(signal) = status.signal() {
            return Self::Signal {
                signal: signal.to_string(),
            };
        }
        Self::Code {
            code: status.exit_code(),
        }
    }

    /// The exit code for the terminal `/ws` exit frame, `None` when there is
    /// no honest one to report. A signal death maps to the generic failure
    /// code 1; `Unknown` stays codeless -- it means the real status is
    /// unobtainable (a restored session's shell was reparented when the old
    /// server died), and inventing a number there mislabels a clean `logout`
    /// as a failure.
    pub fn wire_code(&self) -> Option<u32> {
        match self {
            Self::Code { code } => Some(*code),
            Self::Signal { .. } => Some(1),
            Self::Unknown => None,
        }
    }
}

impl std::fmt::Display for TerminalExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Code { code } => write!(f, "status {code}"),
            Self::Signal { signal } => write!(f, "signal {signal}"),
            Self::Unknown => f.write_str("unknown status"),
        }
    }
}

/// What a session broadcasts to its attached readers.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    Output(Vec<u8>),
    Activity {
        bytes_since_focus: u64,
    },
    Resize(PtySize),
    Exit(TerminalExit),
    Error(String),
    Closed(CloseReason),
    /// The session was RESTARTED in place: its PTY is being replaced under the
    /// SAME session id (the roster keeps the id). Broadcast on the OLD
    /// session's channel just before it is killed, so an attached `/ws` reader
    /// re-attaches to the relaunched session instead of tearing the socket
    /// down -- the SPA tab stays put and transparently shows the new shell (no
    /// `Closed`/`Exit`, so it is never dropped). Consumed server-side in the
    /// `/ws` loop; never serialized to a client frame.
    Restarted,
    /// The write queue's MESSAGE depth changed after an enqueue or drain. The
    /// depth is the absolute logical-message count, so consumers stay
    /// idempotent under duplicate events and multi-window attaches.
    QueueDepth(usize),
    /// A Rich Prompt message began delivery. `depth` is the message depth of
    /// the remainder, broadcast just before the matching `QueueDepth` so a
    /// consumer resolving `id` already has the new count.
    PromptDelivered {
        id: String,
        depth: usize,
    },
}

/// A terminal outcome retained independently of the bounded output channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionLifecycle {
    Exit(TerminalExit),
    Closed(CloseReason),
    Restarted,
}

/// A point where a test can pause one side of a session interleaving. OutputBeforeRingPush holds the output lock so the test can inspect admitted input commands before output becomes visible; the other ring points sit outside that lock. The directory point follows the procfs read and has no ring lock. A hook reproduces the selected schedule without relying on elapsed time.
#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachSeam {
    /// In `Session::attach`, just before it takes the ring lock.
    AttachBeforeRingLock,
    /// In `Session::attach`, just after it releases the ring lock.
    AttachAfterRingLock,
    /// In an attach of a live session by its id, before the session is
    /// looked up.
    ResumeBeforeLookup,
    /// In an attach of a live session by its id, after the resume is
    /// chosen against the session and before that session is attached.
    ResumeBeforeAttach,
    /// In `Session::record_output`, just after it releases the ring lock.
    OutputAfterRingLock,
    /// Before a report takes the lock shared with focus words.
    OutputBeforeRingLock,
    /// After status dispatch and before this read is appended to the ring.
    OutputBeforeRingPush,
    /// Before a focus word takes the output lock.
    FocusBeforeRingLock,
    /// In either controller, before reading termios and writing a status reply.
    QueryBeforeWrite,
    /// In `Session::fdstore_manifest_entry`, just before it takes `seq` and
    /// the replay tail under the ring lock.
    ManifestBeforeReplayTail,
    /// In `Session::cwd`, after reading the process directory and before
    /// checking it against the workspace root.
    CwdBeforeRootCheck,
    /// In a PTY reader thread, between a read and recording its bytes: the
    /// output is out of the PTY and not yet in the ring.
    ReaderBeforeRecord,
    /// The PTY reader is about to release the pacing mutex and wait for credit.
    ReaderWaitingForProgress,
    /// In a PTY reader thread, when its wait for output returns with nothing
    /// to read and no stop request to act on.
    ReaderIdleWake,
    /// In a PTY reader thread that cannot poll, once it has found that no
    /// view holds its next read and before it reads.
    ReaderFoundNoHold,
    /// The exit owner is about to wait for the reader's last admitted read.
    ExitBeforeReaderDrain,
    /// The reader is running and the exit owner is about to release the wait lock.
    ExitWaitingForReader,
    /// The session's exit is readable by other threads; its exit event is
    /// not yet broadcast.
    ExitReadable,
    /// A registry call or an attach is about to read this session's exit,
    /// which waits for an exit owner still in its reader drain.
    RegistryBeforeSessionExit,
    /// Group liveness is known, before removing still-current reports.
    ProgramGroupsBeforeRemoval,
    /// A control report holds the current incarnation, before output admission.
    StatusBeforeOutputLock,
}

#[cfg(any(test, feature = "test-util"))]
type AttachSeamHook = Box<dyn FnOnce() + Send>;

/// Armed hooks, keyed by session id so tests running in parallel never fire
/// each other's hooks. Global rather than per-session because a route-level
/// test reaches the attach through the server's own task and cannot hold the
/// `Session`.
#[cfg(any(test, feature = "test-util"))]
static ATTACH_SEAMS: Mutex<Vec<(String, AttachSeam, AttachSeamHook)>> = Mutex::new(Vec::new());

/// Run `hook` once, the next time session `session_id` reaches `seam`, on the
/// thread that reached it.
#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
pub fn arm_attach_seam(session_id: &str, seam: AttachSeam, hook: impl FnOnce() + Send + 'static) {
    ATTACH_SEAMS.lock().expect("attach seams poisoned").push((
        session_id.to_string(),
        seam,
        Box::new(hook),
    ));
}

#[cfg(any(test, feature = "test-util"))]
fn fire_attach_seam(session_id: &str, seam: AttachSeam) {
    // Take the hook out before running it: a hook re-enters the session (an
    // attach that records output, an output that attaches), which reaches
    // another seam and must not find this lock held.
    let hook = {
        let mut seams = ATTACH_SEAMS.lock().expect("attach seams poisoned");
        seams
            .iter()
            .position(|(id, point, _)| id == session_id && *point == seam)
            .map(|index| seams.remove(index).2)
    };
    if let Some(hook) = hook {
        hook();
    }
}

/// One session `cs terminal close` tore down, and whether its child process
/// was seen to end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedSession {
    pub name: Option<String>,
    pub pid: Option<u32>,
    /// The child was reaped, or its retained pidfd reported exit for a
    /// restored session, within the caller's bound. Descendants may remain.
    pub ended: bool,
}

/// Records, once, whether a session's child process ended after its
/// controller stopped, and lets a closer wait for that record.
#[derive(Debug, Default)]
struct ChildEnded {
    ended: Mutex<Option<bool>>,
    recorded: Condvar,
}

impl ChildEnded {
    fn record(&self, ended: bool) {
        let mut slot = self.ended.lock().expect("terminal child state poisoned");
        if slot.is_none() {
            *slot = Some(ended);
            self.recorded.notify_all();
        }
    }

    /// The recorded outcome, waiting up to `bound` for one. `None` means the
    /// controller has not stopped yet.
    fn wait(&self, bound: Duration) -> Option<bool> {
        let slot = self.ended.lock().expect("terminal child state poisoned");
        let (slot, _timeout) = self
            .recorded
            .wait_timeout_while(slot, bound, |slot| slot.is_none())
            .expect("terminal child state poisoned");
        *slot
    }
}

/// Marks the child ended when the fresh-PTY controller returns. Every return
/// path there follows a reap except one: `Kill` and a failed write go through
/// `terminate_child`, and the exit branch saw `try_wait` report the status.
/// The exception is a failed `try_wait`, after which the child cannot be
/// observed any further; it is counted as ended rather than left pending.
struct ChildEndedOnReturn(Arc<Session>, Arc<Mutex<Option<TerminalExit>>>);

impl Drop for ChildEndedOnReturn {
    fn drop(&mut self) {
        self.0.record_terminal_exit(TerminalExit::Unknown, &self.1);
        self.0.ended.record(true);
    }
}

/// Where an attach's replay starts.
#[derive(Debug, Clone, Copy)]
enum Resume {
    /// After the `since` cursor, or the whole ring for `None`.
    Since(Option<u64>),
    /// Raw delta after a cursor whose screen the client kept, including
    /// alternate-screen bytes: the live socket's recovery, and a redial
    /// whose cursor the live generation proves.
    Live(u64),
    /// The whole ring, for a client echoing a generation that is neither the
    /// live one nor the one a lossy restore continues. That is most often an
    /// earlier life of this session, but not always: after a lossy restore
    /// and a further restore, a client of the process from before both
    /// echoes one while the same program still runs.
    OtherLife,
    /// The whole ring, for a client of the process a lossy restore came from
    /// whose cursor is `since`; see [`RingBuffer::snapshot_past`].
    #[cfg(target_os = "linux")]
    PastLossyRestore { since: u64, restored: u64 },
}

/// One client's attachment to a session: the event receiver plus the replay
/// and prelude state the attach starts from. Dropping the last handle stamps
/// the session's detach time.
#[derive(Debug)]
pub struct AttachHandle {
    id: String,
    session: Arc<Session>,
    /// This attachment's last focus word, withdrawn even when its pump is cancelled.
    focus_epoch: std::sync::atomic::AtomicU64,
    pub rx: broadcast::Receiver<SessionEvent>,
    /// Terminal outcome retained even if output evicts its broadcast event.
    pub lifecycle_rx: watch::Receiver<Option<SessionLifecycle>>,
    progress: Option<OutputProgress>,
    /// Status captured with the replay cursor and its subscription.
    pub initial_program_status: Arc<ProgramStatusSnapshot>,
    /// Publications after `initial_program_status`, independent of output lag.
    pub program_status_rx: watch::Receiver<Arc<ProgramStatusSnapshot>>,
    /// Current title and foreground name, captured with its watch subscription.
    pub initial_program: ProgramReading,
    /// Full replacement readings, retained independently of output lag.
    pub program_rx: watch::Receiver<ProgramReading>,
    /// The tmux consent state captured with the subscription, so a client
    /// that joins while a question stands sees it.
    pub initial_tmux_consent: Arc<TmuxConsentSnapshot>,
    /// Consent snapshots after `initial_tmux_consent`.
    pub tmux_consent_rx: watch::Receiver<Arc<TmuxConsentSnapshot>>,
    pub replay: Vec<Vec<u8>>,
    pub seq: u64,
    /// This session incarnation's epoch, sent in the attach prelude so a
    /// client that redials can prove its `since` cursor was counted in the
    /// SAME PTY life before it resumes from there (a restart bumps it).
    pub generation: u64,
    pub missed_bytes: u64,
    pub alt_screen: bool,
    /// The exit this incarnation recorded before the attach subscribed. A
    /// consumer holding it delivers it and ends there: its event may still
    /// reach `rx`, broadcast after the record, and is not delivered again.
    /// `None` means a later exit arrives on `rx` and is retained by `lifecycle_rx`.
    pub exit: Option<TerminalExit>,
    /// Private-mode bytes applied after replay and before the redraw nudge.
    /// An attach that resumes a client's cursor past missed bytes (a live
    /// recovery, a redial, or a client of the process a lossy restore came
    /// from) cancels partial escapes, restores the screen target without
    /// clearing it, and explicitly resets absent modes: the missed span can
    /// hold the reset of a mode that client's screen still shows. An attach
    /// that continues its view ([`Self::continues_view`]) and missed
    /// nothing adds no bytes that could interrupt a split sequence: its
    /// delta carries every mode change. Any other attach, a fresh view's
    /// included, re-asserts enabled input modes.
    pub mode_reassert: Vec<u8>,
    /// The screen the program had at the replay's first byte, for an attach
    /// whose [`Self::mode_reassert`] is the lost-tail reconciliation: a
    /// redial and a live socket's recovery alike. The missed span can hold
    /// the program's switch away from the screen the view still shows, so a
    /// view that shows the other one switches before the replay; the server
    /// sends no switch. A switch or a full reset the replay's first bytes
    /// finish counts as made there, since the view never sees its start.
    /// `None` for every other attach, and where the ring cannot tell: a ring
    /// restored from the fd store keeps no screen for its bytes before their
    /// first switch or reset, when they make one.
    pub replay_screen: Option<TerminalScreen>,
    /// The replay continues the client's own screen from its cursor, as a
    /// live recovery does: the raw delta, alternate-screen bytes included,
    /// so the view is neither cleared nor moved onto a fresh alternate
    /// screen. A redial whose non-zero cursor the live generation proves
    /// continues its view too. Any other attach on the alternate screen
    /// replays nothing and gets [`ALT_SCREEN_ATTACH_PRELUDE`].
    pub continues_view: bool,
    /// The client's echoed generation requires replacing its kept view:
    /// another life, or the predecessor of a lossy restore whose whole ring
    /// cannot be appended to that view. The route resets the terminal ahead
    /// of the session frame, even for zero missed bytes. A lossy predecessor
    /// with no replay bytes, whether its ring is empty or its alternate-
    /// screen replay is skipped, keeps its view without this reset.
    pub replaces_view: bool,
}

impl AttachHandle {
    /// The session id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The output lease, when this attachment is a tracked WebSocket.
    pub fn output_progress(&self) -> Option<OutputProgress> {
        self.progress.clone()
    }

    /// Recover this incarnation's raw output after `seq`, even after its registry
    /// entry has gone. A live alternate screen keeps its raw delta here; callers
    /// append it without the fresh-attach reset and transfer focus ownership.
    pub fn replay_from(&self, seq: u64) -> Self {
        let attached = self.session.clone().attach_resuming_with_progress(
            Resume::Live(seq),
            self.progress.as_ref().map(OutputProgress::flow),
        );
        attached.focus_epoch.store(
            self.focus_epoch.swap(0, Ordering::Relaxed),
            Ordering::Relaxed,
        );
        attached
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn broadcast_for_test(&self, event: SessionEvent) {
        self.session.broadcast(event);
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn drain_queue_for_test(&self, now_ms: i64) {
        self.session.try_drain_batch(now_ms);
    }

    /// Answer the session's open tmux question. Any attached client may; the
    /// first answer wins.
    pub fn answer_tmux(&self, answer: TmuxAnswer) {
        self.session.answer_tmux(answer);
    }

    /// A request of the session's live tmux connection, from a status view:
    /// open a window past the cap, detach, or end the server. One with no
    /// connection changes nothing.
    pub fn tmux_request(&self, request: TmuxRequest) {
        self.session.tmux_request(request);
    }

    /// The tmux pane this session shows, when it is a pane session. A
    /// request of the connection from such a session goes to the control
    /// session that holds it ([`Registry::tmux_request_for`]).
    pub fn tmux_pane(&self) -> Option<TmuxPaneRef> {
        self.session.tmux_pane
    }

    /// The session's current grid: a PTY's size, or the size tmux's layout
    /// gave a pane session.
    pub fn size(&self) -> PtySize {
        *self
            .session
            .winsize
            .lock()
            .expect("terminal winsize poisoned")
    }

    /// The command stored for this PTY incarnation. A restart handle reads
    /// from the replacement session, so callers never retain stale launch
    /// identity after command overrides.
    pub fn spawn_command(&self) -> Option<&str> {
        self.session.spawn_opts.command.as_deref()
    }

    /// One value from the environment stored for this PTY incarnation.
    /// This intentionally exposes only lookup, not the full map: callers that
    /// derive terminal identity need `CHAN_AGENT`, while spawn configuration
    /// remains registry-owned.
    pub fn spawn_env(&self, key: &str) -> Option<&str> {
        self.session.spawn_opts.env.get(key).map(String::as_str)
    }

    /// Current server-authoritative live name/group pair.
    pub fn live_metadata(&self) -> LiveTerminalMetadata {
        self.session.live_metadata()
    }

    /// Immutable name injected into this PTY incarnation, or unknown after a
    /// legacy fd-store import.
    pub fn spawn_name(&self) -> Option<&str> {
        self.session.spawn_name.as_deref()
    }

    /// Immutable group injected into this PTY incarnation, or unknown after a
    /// legacy fd-store import.
    pub fn spawn_group(&self) -> Option<&str> {
        self.session.spawn_group.as_deref()
    }

    /// Write client input to the PTY through the controller thread.
    pub fn send_input(&self, data: &[u8]) {
        self.session.send_input(data);
    }

    /// Wait until this PTY enables bracketed-paste mode, the readiness signal
    /// that an interactive agent's TUI owns the terminal input. Returns false
    /// when the PTY ends or is replaced before reaching that state. The caller
    /// owns any deadline appropriate to its operation.
    pub async fn wait_for_bracketed_paste(&mut self) -> bool {
        loop {
            if self.session.closed.load(Ordering::Relaxed)
                || self
                    .session
                    .exit
                    .lock()
                    .expect("session exit poisoned")
                    .is_some()
            {
                return false;
            }
            if self
                .session
                .private_modes
                .lock()
                .expect("terminal private modes poisoned")
                .contains(&BRACKETED_PASTE_MODE)
            {
                return true;
            }
            match self.rx.recv().await {
                Ok(SessionEvent::Exit(_) | SessionEvent::Closed(_) | SessionEvent::Restarted) => {
                    return false
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return false,
            }
        }
    }

    /// Enqueue a Rich Prompt message onto this session's `cs terminal write`
    /// FIFO instead of writing it straight to the PTY, so bubble prompts and
    /// CLI pokes share ONE queue + one drain. The logical text and resolved
    /// submit spec stay intact until delivery. The whole message is
    /// all-or-nothing at the cap. Returns the message depth
    /// after the push (the message's 1-based position), or `None` when the
    /// message does not fit.
    pub fn enqueue_prompt(
        &self,
        data: String,
        submit: Option<ResolvedSubmit>,
        prompt_id: Option<String>,
    ) -> Option<usize> {
        self.session.enqueue_prompt(data, submit, prompt_id)
    }

    /// Subscribe to the retained current status, even after output events lag.
    /// The receiver's initial value is the authoritative snapshot at subscription.
    pub fn program_status(&self) -> watch::Receiver<Arc<ProgramStatusSnapshot>> {
        self.session
            .output
            .lock()
            .expect("terminal output poisoned")
            .status
            .published
            .subscribe()
    }

    /// Current MESSAGE depth of this session's write queue, for the `session` frame's depth re-sync
    /// on every (re)attach.
    pub fn queue_depth(&self) -> usize {
        self.session.queue_depth()
    }

    /// Recall a still-queued Rich Prompt message by its `prompt_id`, removing
    /// every queued write that shares it. Returns `true` if it was still
    /// queued (and removed), `false` if it had already drained to the PTY.
    /// Backs the `cancel-prompt` WS frame; the depth re-sync rides the normal
    /// `QueueDepth` broadcast on a successful removal.
    pub fn cancel_prompt(&self, prompt_id: &str) -> bool {
        self.session.cancel_prompt(prompt_id)
    }

    /// The `prompt_id`s of the Rich Prompt messages still queued, in FIFO
    /// order, for the `session` frame so a reattaching SPA can re-prove a
    /// restored pending message is still queued (vs the anonymous depth).
    pub fn queued_prompt_ids(&self) -> Vec<String> {
        self.session.queued_prompt_ids()
    }

    /// Bounded previews of logical queued messages, oldest first, for an open Details panel.
    pub fn queued_message_previews(&self) -> Vec<QueuedMessagePreview> {
        self.session.queued_message_previews()
    }

    /// Resize the PTY through the controller thread.
    pub fn resize(&self, size: PtySize) {
        self.session.resize(size);
    }

    /// Resize the PTY to `size` unless the size last asked of it has the
    /// same cells, and say whether a resize was queued. The comparison is
    /// with the last request, not the size the controller has applied, and
    /// the check and the queueing hold one lock, so when two callers fit the
    /// PTY the later caller's size is the size it ends at.
    pub fn fit(&self, size: PtySize) -> bool {
        self.session.fit(size, false)
    }

    /// Apply a hidden client's measured size only before any client has
    /// sized this PTY. A matching size still claims that first request;
    /// restored PTYs are already sized. Returns whether a resize was queued.
    pub fn fit_if_unsized(&self, size: PtySize) -> bool {
        self.session.fit(size, true)
    }

    /// Record whether a client has this session focused. Focusing resets the
    /// unseen-output counter and broadcasts the reset, and returns the epoch
    /// of this word of focus, for [`Self::withdraw_focus`].
    pub fn set_focused(&self, focused: bool) -> Option<u64> {
        let epoch = self.session.set_focused(focused);
        self.focus_epoch
            .store(epoch.unwrap_or(0), Ordering::Relaxed);
        epoch
    }

    /// Unfocus the session if `epoch` is still the word that focused it, for
    /// a client that goes away without saying unfocused. A client that spoke
    /// of the session's focus since has the later word, and it stands.
    /// Returns whether `epoch` was still that word.
    pub fn withdraw_focus(&self, epoch: u64) -> bool {
        self.session.withdraw_focus(epoch)
    }

    /// Sync this session's broadcast toggle from the SPA. The caller
    /// (`terminal_ws`) follows up with `Registry::notify_roster_change`
    /// so the new state reaches other windows' rosters.
    pub fn set_broadcast(&self, on: bool) {
        self.session.set_broadcast(on);
    }

    /// Output bytes since the session was last focused.
    pub fn bytes_since_focus(&self) -> u64 {
        self.session.bytes_since_focus()
    }

    /// Make the program repaint by wobbling the PTY size.
    pub fn request_redraw(&self) {
        self.session.request_redraw();
    }

    /// The child's current directory, `None` when it cannot be read or lies
    /// outside both the registry root and the directory the session was
    /// spawned in.
    pub fn cwd(&self) -> Option<PathBuf> {
        self.session.cwd()
    }

    /// Return an owned PTY cwd probe for composition with other blocking
    /// filesystem work in one blocking-pool operation.
    pub fn blocking_cwd_probe(&self) -> impl FnOnce() -> Option<PathBuf> + Send + 'static {
        let session = Arc::clone(&self.session);
        move || session.cwd()
    }
}

impl Drop for AttachHandle {
    fn drop(&mut self) {
        let epoch = self.focus_epoch.load(Ordering::Relaxed);
        if epoch != 0 {
            self.session.withdraw_focus(epoch);
        }
        // On the last client detaching (count 1 -> 0), stamp the detach time so
        // the orphan-grace pruner can age the session from when it went idle,
        // not from its last output byte.
        if self.session.attach_count.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.session
                .detached_at
                .store(now_unix_secs() as i64, Ordering::Relaxed);
        }
    }
}

/// A name held while one PTY incarnation is being spawned. Dropping an
/// uncommitted reservation releases it, including every early spawn error.
struct MetadataReservation<'a> {
    reservations: &'a Mutex<HashSet<String>>,
    metadata: LiveTerminalMetadata,
    name: String,
    active: bool,
}

impl MetadataReservation<'_> {
    fn release_locked(&mut self, reservations: &mut HashSet<String>) {
        if self.active {
            let removed = reservations.remove(&self.name);
            debug_assert!(removed, "active terminal name reservation disappeared");
            self.active = false;
        }
    }
}

impl Drop for MetadataReservation<'_> {
    fn drop(&mut self) {
        if self.active {
            self.reservations
                .lock()
                .expect("terminal name reservations poisoned")
                .remove(&self.name);
        }
    }
}

impl Registry {
    /// An empty registry over `config`, with no hooks installed.
    pub fn new(config: RegistryConfig) -> Self {
        let program_status = config.terminal.program_status;
        let tmux = config.terminal.tmux.clone();
        let terminal_profiles = TerminalProfilePrefs {
            profiles: config.terminal.profiles.clone(),
            default_profile: config.terminal.default_profile.clone(),
        };
        Self {
            config,
            library_id: OnceLock::new(),
            program_status: AtomicBool::new(program_status),
            tmux: Mutex::new(tmux),
            tmux_windows: Mutex::new(None),
            tmux_controls: Mutex::new(HashMap::new()),
            tmux_pending_releases: Mutex::new(HashMap::new()),
            terminal_profiles: Mutex::new(terminal_profiles),
            terminal_profiles_resolver: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            ended_ids: Mutex::new(VecDeque::new()),
            name_reservations: Mutex::new(HashSet::new()),
            last_exit: Arc::new(Mutex::new(None)),
            roster_notify: Arc::new(Notify::new()),
            program_refresh: Arc::new(Notify::new()),
            window_presence: OnceLock::new(),
            default_program: Mutex::new(None),
            persisted_windows: Mutex::new(HashSet::new()),
            moved_out: Mutex::new(HashMap::new()),
            window_reaper: Mutex::new(None),
            window_lifecycle: Mutex::new(()),
            native_closed_windows: Mutex::new(HashSet::new()),
            blob_reaper: Mutex::new(None),
            #[cfg(target_os = "linux")]
            fd_parker: Mutex::new(None),
            reader_wake: Arc::new(ReaderWake::new()),
            generation_counter: AtomicU64::new(0),
            #[cfg(test)]
            spawn_barrier: Mutex::new(None),
        }
    }

    /// Set the devserver library identity inherited by newly spawned PTYs.
    pub fn install_library_id(&self, library_id: String) {
        let _ = self.library_id.set(library_id);
    }

    /// Read each roster entry's `window_live` from the tenant's window
    /// presence, and push the roster again whenever a window that holds a
    /// live session gains its first socket or loses its last one, since that
    /// changes the session's `window_live` with no session changing. A window
    /// with no session changes no entry, so it pushes nothing. Set-once: the
    /// serving layer installs the presence it builds beside the registry, and
    /// a second install is ignored.
    pub fn install_window_presence(self: &Arc<Self>, presence: Arc<WindowPresence>) {
        if self.window_presence.set(Arc::clone(&presence)).is_err() {
            return;
        }
        // Weak: the registry holds the presence, so a strong handle here
        // would keep both alive in a cycle.
        let registry = Arc::downgrade(self);
        presence.install_window_hook(WindowHook::new(move |window_id| {
            if let Some(registry) = registry.upgrade() {
                if registry.has_live_session_in(window_id) {
                    registry.notify_roster_change();
                }
            }
        }));
    }

    /// Whether a live session belongs to `window_id`.
    fn has_live_session_in(&self, window_id: &str) -> bool {
        self.sessions
            .lock()
            .expect("terminal registry poisoned")
            .values()
            .any(|session| {
                !session.closed.load(Ordering::Relaxed)
                    && session.window_id().as_deref() == Some(window_id)
            })
    }

    /// Turn OSC 7501 program status off or on for this registry: every live
    /// session in this call, and every session made after it. Off drops the
    /// records each session holds in one publication; on takes reports from
    /// then on and replays nothing.
    pub fn set_program_status(&self, enabled: bool) {
        self.program_status.store(enabled, Ordering::Relaxed);
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        for session in sessions.values() {
            self.apply_program_status(session);
        }
    }

    /// Whether this registry takes part in OSC 7501 program status.
    pub fn program_status_enabled(&self) -> bool {
        self.program_status.load(Ordering::Relaxed)
    }

    /// Set the tmux control-mode policy for this registry: sessions made
    /// after this call, and new markers in the live ones. A connection
    /// already in control mode runs on until it ends.
    pub fn set_tmux(&self, config: &TerminalTmuxConfig) {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        *self.tmux.lock().expect("terminal registry poisoned") = config.clone();
        for session in sessions.values() {
            session.apply_tmux_policy(config);
        }
    }

    /// Install how chan windows are minted and dropped for a tmux
    /// connection's windows, and where its records go. A later install
    /// replaces the prior hook.
    pub fn install_tmux_windows(&self, hook: Arc<dyn TmuxWindowHook>) {
        *self
            .tmux_windows
            .lock()
            .expect("terminal registry poisoned") = Some(hook);
    }

    /// Perform the work a session's tmux connection queued: pane sessions,
    /// their ends and renames, chan windows, the gateway thread. Runs on the
    /// drainer with no registry lock held, since each item takes its own.
    fn perform_tmux_work(&self, session: &Arc<Session>) {
        let work = session.take_tmux_work();
        if !work.is_empty() {
            tracing::debug!(session = %session.id, count = work.len(), "performing tmux work");
        }
        for work in work {
            match work {
                tmux_connection::TmuxWork::AddPane { spec, sink } => {
                    let pane = spec.pane.pane;
                    let done = match self.add_tmux_pane(spec, sink) {
                        Ok(added) => tmux_connection::WorkDone::PaneAdded {
                            pane,
                            session: added,
                        },
                        Err(error) => {
                            tracing::warn!(pane = %pane, ?error, "no session for a tmux pane");
                            tmux_connection::WorkDone::PaneRefused { pane }
                        }
                    };
                    session.tmux_work_done(done);
                }
                tmux_connection::TmuxWork::EndPane { id, exit } => {
                    let target = self
                        .sessions
                        .lock()
                        .expect("terminal registry poisoned")
                        .get(&id)
                        .cloned();
                    if let Some(target) = target.filter(|target| target.is_tmux_pane()) {
                        target.record_tmux_pane_exit(exit);
                        self.close(&id, CloseReason::Explicit);
                    }
                }
                tmux_connection::TmuxWork::RenamePane { id, name } => {
                    let target = self
                        .sessions
                        .lock()
                        .expect("terminal registry poisoned")
                        .get(&id)
                        .cloned();
                    if let Some(target) = target.filter(|target| target.is_tmux_pane()) {
                        // The pane's name is kept as tmux gave it, for a
                        // page to show; the tab name is that name settled
                        // against the live ones, and the broadcast group
                        // stays the one the session has.
                        let group = target.live_metadata().group;
                        target.set_tmux_name(Some(name.clone()));
                        self.update_live_metadata(&id, name, Some(group));
                    }
                }
                tmux_connection::TmuxWork::LabelWindow { window_id, label } => {
                    if let Some(hook) = self.tmux_window_hook() {
                        hook.label(&window_id, &label);
                    }
                }
                tmux_connection::TmuxWork::MintWindow { key, title } => {
                    let hook = self.tmux_window_hook();
                    let window_id = hook
                        .as_ref()
                        .and_then(|hook| hook.mint(&session.id, &title));
                    if let (Some(hook), Some(_)) = (hook.as_ref(), window_id.as_ref()) {
                        // The connection has a window of its own now: the
                        // window the control tab came from may let it go.
                        self.flush_tmux_release(session, hook.as_ref());
                    }
                    session
                        .tmux_work_done(tmux_connection::WorkDone::WindowMinted { key, window_id });
                }
                tmux_connection::TmuxWork::RemoveWindow { window_id } => {
                    let hook = self.tmux_window_hook();
                    tracing::debug!(window_id, hooked = hook.is_some(), "removing a tmux window");
                    if let Some(hook) = hook {
                        hook.remove(&window_id);
                    }
                }
                tmux_connection::TmuxWork::Status { status } => {
                    // The connection is the control session's; its record
                    // names the control window minted for it, which the
                    // work ahead of this item minted, or the window the
                    // session sits in where no hook minted one.
                    if let Some(hook) = self.tmux_window_hook() {
                        let control_window = session
                            .tmux_control_window()
                            .or_else(|| session.window_id())
                            .unwrap_or_default();
                        hook.status(
                            &session.id,
                            &control_window,
                            status,
                            TmuxControl(Arc::downgrade(session)),
                        );
                    }
                }
                tmux_connection::TmuxWork::Ended => {
                    if let Some(hook) = self.tmux_window_hook() {
                        // A connection that minted no window still moved the
                        // tab: the source lets go now, and the released control
                        // window shows the session.
                        self.flush_tmux_release(session, hook.as_ref());
                        hook.ended(&session.id, session.tmux_control_window().as_deref());
                    }
                }
                tmux_connection::TmuxWork::StartGateway { connection, rx } => {
                    {
                        let mut controls = self
                            .tmux_controls
                            .lock()
                            .expect("terminal registry poisoned");
                        controls.retain(|_, control| control.strong_count() > 0);
                        controls.insert(connection, Arc::downgrade(session));
                    }
                    spawn_tmux_gateway(Arc::downgrade(session), rx);
                }
                tmux_connection::TmuxWork::AttachTab {
                    window_id,
                    session_id,
                } => {
                    if let Some(hook) = self.tmux_window_hook() {
                        hook.attach(&window_id, &session_id);
                    }
                }
                tmux_connection::TmuxWork::Layout { window_id, layout } => {
                    if let Some(hook) = self.tmux_window_hook() {
                        hook.layout(&window_id, &layout);
                    }
                }
                tmux_connection::TmuxWork::ControlWindow { title } => {
                    self.open_tmux_control_window(session, &title);
                }
            }
        }
    }

    /// The installed tmux window hook, cloned out from under its lock.
    fn tmux_window_hook(&self) -> Option<Arc<dyn TmuxWindowHook>> {
        self.tmux_windows
            .lock()
            .expect("terminal registry poisoned")
            .clone()
    }

    /// Give the control session `session` a window of its own for the
    /// connection it just made: a hidden control row minted through the
    /// hook, the session rebound to it, a tab for the session parked for the
    /// window's first socket, and the window it came from told to drop its
    /// tab once the connection's first tmux window is minted, or when the
    /// connection ends, so a desktop whose only window ran `tmux -CC` keeps
    /// a window on screen. A session that still sits in the control window an earlier
    /// connection minted and released keeps it: the hook marks that row as
    /// the control window again, so a second `tmux -CC` in that terminal
    /// opens no second window. Nothing happens on a registry with no hook.
    fn open_tmux_control_window(&self, session: &Arc<Session>, title: &str) {
        let Some(hook) = self.tmux_window_hook() else {
            return;
        };
        let from = session.window_id();
        let minted = session.tmux_control_window();
        let existing = minted.filter(|minted| Some(minted) == from.as_ref());
        let Some(window_id) = hook.control(&session.id, title, existing.as_deref()) else {
            return;
        };
        if existing.as_deref() == Some(window_id.as_str()) {
            // Marked in place: the session already sits in it. A window the
            // hook could not mark again (its row is gone) is minted afresh
            // and the session moves there as on a first connection.
            return;
        }
        session.set_tmux_control_window(Some(window_id.clone()));
        self.rebind_session_window(&session.id, Some(window_id.clone()));
        hook.attach(&window_id, &session.id);
        if let Some(from) = from.filter(|from| *from != window_id) {
            self.tmux_pending_releases
                .lock()
                .expect("terminal registry poisoned")
                .insert(session.id.clone(), (from, window_id));
        }
    }

    /// Tell the window a control session's tab came from to drop it, if that
    /// is still owed: once per connection, after its first tmux window is
    /// minted or at its end.
    fn flush_tmux_release(&self, session: &Arc<Session>, hook: &dyn TmuxWindowHook) {
        let pending = self
            .tmux_pending_releases
            .lock()
            .expect("terminal registry poisoned")
            .remove(&session.id);
        if let Some((from, to)) = pending {
            hook.release(&from, &session.id, &to);
        }
    }

    /// A client's request of the tmux connection session `id` belongs to: a
    /// pane session's goes to the control session that holds its connection,
    /// a control session's to its own gate. `false` when `id` names no
    /// session, or a pane whose connection is gone, and nothing was asked.
    pub fn tmux_request(&self, id: &str, request: TmuxRequest) -> bool {
        let session = self
            .sessions
            .lock()
            .expect("terminal registry poisoned")
            .get(id)
            .cloned();
        let Some(session) = session else {
            tracing::debug!(id, ?request, "tmux request for an unknown session");
            return false;
        };
        tracing::debug!(id, ?request, pane = ?session.tmux_pane, "tmux request");
        match session.tmux_pane {
            Some(pane) => self.tmux_request_for(&pane, request),
            None => {
                session.tmux_request(request);
                true
            }
        }
    }

    /// Hand a pane session's request of its tmux connection to the control
    /// session that holds the connection. `false` when the connection is
    /// gone, and nothing was asked.
    pub fn tmux_request_for(&self, pane: &TmuxPaneRef, request: TmuxRequest) -> bool {
        let control = self
            .tmux_controls
            .lock()
            .expect("terminal registry poisoned")
            .get(&pane.connection)
            .and_then(Weak::upgrade);
        match control {
            Some(control) => {
                control.tmux_request(request);
                true
            }
            None => false,
        }
    }

    /// The tmux control-mode policy in force.
    pub fn tmux_config(&self) -> TerminalTmuxConfig {
        self.tmux
            .lock()
            .expect("terminal registry poisoned")
            .clone()
    }

    /// Gives a session the registry's current word. Called with the
    /// `sessions` lock held, as `set_program_status` holds it, so a session
    /// inserted while the word changes ends with the newer one.
    /// Also binds the foreground sampler's wakeup once at registration.
    fn apply_program_status(&self, session: &Session) {
        if session
            .program_refresh
            .set(self.program_refresh.clone())
            .is_ok()
        {
            session.request_program_refresh();
        }
        session
            .output
            .lock()
            .expect("terminal output poisoned")
            .status
            .set_enabled(self.program_status_enabled());
    }

    /// Refresh the declared profiles sampled by subsequent PTY spawns, from a
    /// workspace server's config-change path.
    pub fn set_terminal_profiles(&self, prefs: TerminalProfilePrefs) {
        *self
            .terminal_profiles
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = prefs;
    }

    /// Install the profile pull used by a long-lived terminal-only tenant. A
    /// later install replaces the prior resolver.
    pub fn install_terminal_profiles_resolver(&self, resolver: TerminalProfilesResolver) {
        // A poisoned cell still holds a callable resolver, so recovering keeps
        // spawns working instead of turning one panic into a process abort.
        *self
            .terminal_profiles_resolver
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(resolver);
    }

    /// The registry config with the live-sampled program status, tmux policy
    /// and shell profiles, taken once per PTY spawn so a create and a restart
    /// see the same settings.
    fn spawn_config(&self) -> SessionSpawnConfig {
        let mut config = self.config.clone();
        config.terminal.program_status = self.program_status_enabled();
        config.terminal.tmux = self.tmux_config();
        let profiles = self.resolve_terminal_profiles();
        config.terminal.profiles = profiles.profiles;
        config.terminal.default_profile = profiles.default_profile;
        SessionSpawnConfig {
            config,
            library_id: self.library_id.get().cloned(),
        }
    }

    /// Sample the declared profiles for one PTY spawn. A successful pull
    /// refreshes the live cell. `None` means the backing store is malformed
    /// or unreadable: terminal creation stays fail-open and keeps the LAST
    /// good value rather than dropping the user's profiles back to the
    /// boot-time snapshot, which may remain stale until a later spawn can
    /// read the store.
    fn resolve_terminal_profiles(&self) -> TerminalProfilePrefs {
        let resolver = self
            .terminal_profiles_resolver
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(prefs) = resolver.and_then(|resolver| resolver.resolve()) {
            self.set_terminal_profiles(prefs.clone());
            return prefs;
        }
        self.terminal_profiles
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Install the systemd fd-store parking hook. Installed by the devserver
    /// (via the host, at tenant mount) only when it runs under systemd
    /// notify; every other serving path leaves it unset and no session is
    /// ever parked. A later install replaces the prior hook.
    #[cfg(target_os = "linux")]
    pub fn install_fd_parker(&self, parker: FdStoreParker) {
        *self.fd_parker.lock().expect("terminal registry poisoned") = Some(parker);
    }

    #[cfg(target_os = "linux")]
    fn fd_parker(&self) -> Option<FdStoreParker> {
        self.fd_parker
            .lock()
            .expect("terminal registry poisoned")
            .clone()
    }

    /// Park every live windowed session that is not parked yet, and give a
    /// parked one without a ring file its ring file: the activation reconcile
    /// for sessions that spawned while parking was still disabled (boot,
    /// before the inherited-fd restore applied) and for sessions restored
    /// without a ring file (a manifest from before ring files, a partial
    /// store, a ring file that could not be made), which would otherwise
    /// restore from the manifest's tail for as long as they live. Each park
    /// stores its fds and leaves the manifest commit to the caller, which
    /// rewrites the manifest once after the reconcile.
    #[cfg(target_os = "linux")]
    pub fn park_unparked_windowed_sessions(&self) {
        let Some(parker) = self.fd_parker() else {
            return;
        };
        let candidates: Vec<Arc<Session>> = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            sessions
                .values()
                .filter(|session| !session.closed.load(Ordering::Relaxed))
                .filter(|session| session.window_id().is_some())
                .filter(|session| !session.is_fdstore_parked() || !session.has_ring_file())
                .cloned()
                .collect()
        };
        for session in candidates {
            if session.is_fdstore_parked() {
                session.park_ring_fdstore(&parker);
            } else {
                session.park_fdstore(&parker, ManifestCommit::Deferred);
            }
        }
    }

    /// Park `session` if parking is enabled and it belongs to a window.
    /// Windowless sessions are not restorable (boot restore requires a
    /// persisted window row), so they are never parked. Must be called with
    /// no registry lock held: the park commit snapshots every registry.
    #[cfg(target_os = "linux")]
    fn park_if_windowed(&self, session: &Arc<Session>) {
        let Some(parker) = self.fd_parker() else {
            return;
        };
        if session.window_id().is_none() {
            return;
        }
        session.park_fdstore(&parker, ManifestCommit::Now);
    }

    /// Install the hook that reaps a standalone terminal's WINDOW row when its
    /// session is reaped by [`reap_exited`](Self::reap_exited) (PTY exited and
    /// no client attached). The host wires this on the SHARED terminal tenant
    /// only, so a workspace tenant's pane death never closes its workspace
    /// window. A later install replaces the prior hook.
    pub fn install_window_reaper(&self, reaper: WindowReaper) {
        *self
            .window_reaper
            .lock()
            .expect("terminal registry poisoned") = Some(reaper);
    }

    fn window_became_active(&self, _lifecycle: &MutexGuard<'_, ()>, session: &Session) {
        let Some(window_id) = session.window_id() else {
            return;
        };
        let reaper = self
            .window_reaper
            .lock()
            .expect("terminal registry poisoned")
            .clone();
        if let Some(reaper) = reaper {
            (reaper.active)(
                &window_id,
                Some(crate::windows::NativeTerminalExit {
                    session: session.id.clone(),
                    generation: session.generation,
                }),
            );
        }
    }

    /// A first native claim may adopt a shell started by an older surface.
    /// Seed its identity under the same admission lock as publication/exit;
    /// an existing pending or kept claim must survive a repeat state query.
    pub(crate) fn claim_native_terminal(
        &self,
        windows: &crate::windows::WindowRegistry,
        window_id: &str,
        native_window: &str,
    ) -> Result<crate::windows::NativeTerminalClaim, String> {
        let _lifecycle = self
            .window_lifecycle
            .lock()
            .expect("terminal window lifecycle poisoned");
        let ended = self.exited_window_sessions(window_id);
        let adopted = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            sessions
                .values()
                .filter(|session| {
                    session.window_id().as_deref() == Some(window_id)
                        && !ended.iter().any(|old| Arc::ptr_eq(old, session))
                })
                .max_by_key(|session| session.generation)
                .map(|session| crate::windows::NativeTerminalExit {
                    session: session.id.clone(),
                    generation: session.generation,
                })
        };
        let mut claim = windows.claim_native_terminal(window_id, native_window)?;
        if claim.active.is_none() && claim.pending.is_none() {
            if let Some(active) = adopted {
                claim.active = Some(active);
                windows.set_native_terminal_session(window_id, claim.active.clone());
            }
        }
        Ok(claim)
    }

    fn window_session_exited(&self, session: &Session, source: WindowExit) {
        let Some(window_id) = session.window_id() else {
            return;
        };
        // Serialize publication/rebinding and row hooks with `window_lifecycle`,
        // releasing `sessions` before invoking the blocking reaper callback so
        // shutdown (`close_all`) never stalls behind a slow window-registry save.
        let _lifecycle = self
            .window_lifecycle
            .lock()
            .expect("terminal window lifecycle poisoned");
        let ended = self.exited_window_sessions(&window_id);
        let action = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            if session.window_id().as_deref() != Some(&window_id)
                || self
                    .moved_out
                    .lock()
                    .expect("terminal registry poisoned")
                    .contains_key(&session.id)
            {
                return;
            }
            let reaper = self
                .window_reaper
                .lock()
                .expect("terminal registry poisoned")
                .clone();
            let Some(reaper) = reaper else {
                return;
            };
            let active = sessions
                .values()
                .find(|current| {
                    current.window_id().as_deref() == Some(&window_id)
                        && !ended.iter().any(|old| Arc::ptr_eq(old, current))
                })
                .map(|current| crate::windows::NativeTerminalExit {
                    session: current.id.clone(),
                    generation: current.generation,
                });
            (reaper, active)
        };
        let (reaper, active) = action;
        if let Some(active) = active {
            // If the most recently published shell exited first, keep the
            // surviving incarnation as the one whose eventual exit can defer.
            (reaper.active)(&window_id, Some(active));
            return;
        }
        reaper.call(&window_id, &session.id, session.generation, source);
    }

    fn exited_window_sessions(&self, window_id: &str) -> Vec<Arc<Session>> {
        self.exited_sessions_matching(|session| session.window_id().as_deref() == Some(window_id))
    }

    fn exited_sessions(&self) -> Vec<Arc<Session>> {
        self.exited_sessions_matching(|_| true)
    }

    fn exited_sessions_matching(&self, matches: impl Fn(&Session) -> bool) -> Vec<Arc<Session>> {
        let sessions: Vec<_> = self
            .sessions
            .lock()
            .expect("terminal registry poisoned")
            .values()
            .filter(|session| matches(session))
            .cloned()
            .collect();
        sessions
            .into_iter()
            .filter(|session| {
                session.closed.load(Ordering::Relaxed) || session.recorded_exit().is_some()
            })
            .collect()
    }

    /// Hold `window_lifecycle` while its native row is checked so no concurrent
    /// publish/rebind can race the answer, while leaving `sessions` unlocked
    /// for shutdown. A newly published/rebound incarnation is not in the exited
    /// snapshot and refuses the answer.
    pub(crate) fn native_window_idle(&self, window_id: &str) -> Option<NativeWindowIdle<'_>> {
        let lifecycle = self
            .window_lifecycle
            .lock()
            .expect("terminal window lifecycle poisoned");
        let ended = self.exited_window_sessions(window_id);
        {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            if sessions.values().any(|current| {
                current.window_id().as_deref() == Some(window_id)
                    && !ended.iter().any(|old| Arc::ptr_eq(old, current))
            }) {
                return None;
            }
        }
        Some(NativeWindowIdle {
            _lifecycle: lifecycle,
            closed: self
                .native_closed_windows
                .lock()
                .expect("terminal registry poisoned"),
            window: window_id.to_owned(),
        })
    }

    // Call only while holding `window_lifecycle` and `sessions`, beside publish/rebind.
    fn native_window_closed(
        &self,
        _lifecycle: &MutexGuard<'_, ()>,
        window_id: Option<&str>,
    ) -> bool {
        window_id.is_some_and(|window| {
            self.native_closed_windows
                .lock()
                .expect("terminal registry poisoned")
                .contains(window)
        })
    }

    /// Install the hook that deletes a discarded window's durable terminal layout
    /// blob ([`reap_window_layout`](Self::reap_window_layout)). The host wires
    /// this on the persisted terminal tenant only (the one whose `DELETE
    /// /api/session` routes to `terminal_blob`); ephemeral/control tenants leave
    /// it unset. A later install replaces the prior hook.
    pub fn install_blob_reaper(&self, reaper: BlobReaper) {
        *self.blob_reaper.lock().expect("terminal registry poisoned") = Some(reaper);
    }

    /// Reap the durable terminal layout blob for an EXPLICITLY discarded
    /// `window_id` via the installed [`BlobReaper`]. A no-op when no hook is
    /// installed (workspace / ephemeral / control tenants). The hook is cloned
    /// out under the lock and the (blocking, file-I/O) delete runs after release,
    /// matching the lock discipline of [`session_summaries`](Self::session_summaries).
    pub fn reap_window_layout(&self, window_id: &str) {
        let reaper = self
            .blob_reaper
            .lock()
            .expect("terminal registry poisoned")
            .clone();
        if let Some(reaper) = reaper {
            reaper.call(window_id);
        }
    }

    /// Settle one complete live metadata value against the sessions and
    /// in-flight spawn reservations already locked by the caller. The caller
    /// decides whether to reserve the result for a spawn or commit it directly
    /// to an existing session.
    fn settle_metadata_locked(
        sessions: &HashMap<String, Arc<Session>>,
        reservations: &HashSet<String>,
        proposed_name: Option<String>,
        proposed_group: Option<String>,
        exclude_id: Option<&str>,
    ) -> LiveTerminalMetadata {
        let name_taken = |candidate: &str| {
            reservations.contains(candidate)
                || sessions.iter().any(|(id, session)| {
                    exclude_id != Some(id.as_str())
                        && !session.closed.load(Ordering::Relaxed)
                        && session.live_metadata().name.as_deref() == Some(candidate)
                })
        };

        let proposed_name = proposed_name.filter(|name| !name.is_empty());
        let name = match proposed_name {
            Some(base) if !name_taken(&base) => base,
            Some(base) => (2u64..)
                .map(|suffix| format!("{base}-{suffix}"))
                .find(|candidate| !name_taken(candidate))
                .expect("the naturals always contain a free terminal suffix"),
            None => (1u64..)
                .map(|suffix| format!("Terminal-{suffix}"))
                .find(|candidate| !name_taken(candidate))
                .expect("the naturals always contain a free terminal name"),
        };
        LiveTerminalMetadata {
            name: Some(name),
            group: proposed_group
                .filter(|group| !group.is_empty())
                .unwrap_or_else(|| DEFAULT_TERMINAL_GROUP.to_string()),
        }
    }

    /// Settle and reserve metadata for a PTY spawn without retaining the
    /// registry lock across PTY creation. The returned guard releases the
    /// reservation on every error path unless insertion consumes it.
    fn reserve_metadata(
        &self,
        proposed_name: Option<String>,
        proposed_group: Option<String>,
        exclude_id: Option<&str>,
    ) -> MetadataReservation<'_> {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        let mut reservations = self
            .name_reservations
            .lock()
            .expect("terminal name reservations poisoned");
        let metadata = Self::settle_metadata_locked(
            &sessions,
            &reservations,
            proposed_name,
            proposed_group,
            exclude_id,
        );
        let name = metadata
            .name
            .clone()
            .expect("settled spawn metadata always has a name");
        let inserted = reservations.insert(name.clone());
        debug_assert!(inserted, "settlement returned a reserved terminal name");
        MetadataReservation {
            reservations: &self.name_reservations,
            metadata,
            name,
            active: true,
        }
    }

    #[cfg(test)]
    fn wait_at_spawn_barrier(&self) {
        let barrier = self
            .spawn_barrier
            .lock()
            .expect("terminal spawn barrier poisoned")
            .clone();
        if let Some(barrier) = barrier {
            barrier.wait();
        }
    }

    /// Hand out the next per-tenant default terminal name: the LOWEST-FREE
    /// `Terminal-N` (`N >= 1`) not currently in use by a live session, so a
    /// number freed by a closed terminal is reused (open Terminal-1 +
    /// Terminal-2, close Terminal-2, the next open is Terminal-2 again).
    /// Backs `GET /api/terminal/next-name`. Per-tenant because it scans only
    /// THIS registry's sessions: standalone terminal windows share one
    /// registry; each workspace has its own.
    ///
    /// This only SUGGESTS a name (the session isn't registered until the WS
    /// spawn), so two near-simultaneous calls can receive the same suggestion.
    /// Creation settles and reserves the final unique name server-side.
    pub fn next_terminal_name(&self) -> String {
        let taken: HashSet<u64> = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            let reservations = self
                .name_reservations
                .lock()
                .expect("terminal name reservations poisoned");
            sessions
                .values()
                .filter(|s| !s.closed.load(Ordering::Relaxed))
                .filter_map(|s| {
                    s.live_metadata()
                        .name
                        .as_deref()
                        .and_then(parse_terminal_ordinal)
                })
                .chain(
                    reservations
                        .iter()
                        .filter_map(|name| parse_terminal_ordinal(name)),
                )
                .collect()
        };
        let n = (1u64..)
            .find(|n| !taken.contains(n))
            .expect("the naturals always contain a free slot");
        format!("Terminal-{n}")
    }

    /// A handle to the roster-change signal for the broadcaster task to
    /// await. Cloning the `Arc` is cheap; both the registry and the task
    /// reference the same `Notify`.
    pub fn roster_notify(&self) -> Arc<Notify> {
        self.roster_notify.clone()
    }

    /// Wake the roster broadcaster so it republishes a fresh snapshot.
    /// Called internally on every map mutation (create / close / restart)
    /// and by the terminal WS handler after a `set-broadcast` toggle (a
    /// session-field change the map does not see).
    pub fn notify_roster_change(&self) {
        self.roster_notify.notify_one();
    }

    /// Atomically settle and commit a complete live name/group proposal. The
    /// current session is excluded from its own collision check, so submitting
    /// an unchanged name is stable. Returns `None` only when the session is no
    /// longer live.
    pub fn update_live_metadata(
        &self,
        id: &str,
        proposed_name: String,
        proposed_group: Option<String>,
    ) -> Option<LiveTerminalMetadata> {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        let reservations = self
            .name_reservations
            .lock()
            .expect("terminal name reservations poisoned");
        let session = sessions.get(id)?.clone();
        if session.closed.load(Ordering::Relaxed) {
            return None;
        }
        let settled = Self::settle_metadata_locked(
            &sessions,
            &reservations,
            Some(proposed_name),
            proposed_group,
            Some(id),
        );
        *session
            .live_metadata
            .lock()
            .expect("terminal live metadata poisoned") = settled.clone();
        // `reservations` is intentionally held through the metadata write:
        // settlement and publication are one uniqueness critical section.
        drop(reservations);
        drop(sessions);
        #[cfg(target_os = "linux")]
        session.parked_changed();
        self.notify_roster_change();
        Some(settled)
    }

    /// Apply one unframed report to a live session's current incarnation.
    /// This shares PTY validation and status ordering without touching replay,
    /// query handling, partial PTY sequences or activity counters. Refusals
    /// contain only fixed diagnostics, never the supplied report text.
    pub fn submit_program_status(&self, id: &str, body: &[u8]) -> Result<(), &'static str> {
        if body.iter().any(|b| matches!(b, 0x1b | 0x07 | 0x18 | 0x1a)) {
            return Err("program status needs one unframed report without control bytes");
        }
        let report = program_status::parse_report(body).map_err(|error| match error {
            program_status::ReportError::TooLong => {
                "program status exceeds a protocol length limit"
            }
            program_status::ReportError::InvalidId => {
                "program status id does not match the id grammar"
            }
            program_status::ReportError::InvalidText => {
                "program status text must be base64 UTF-8 without control characters"
            }
            program_status::ReportError::InvalidState => {
                "program status needs a valid report state; queries are not accepted"
            }
        })?;
        // Keep the selected incarnation in the map until its mutation settles.
        // Restart takes this same guard to replace it.
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        let session = sessions
            .get(id)
            .ok_or("no live terminal session for program status")?;
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(id, AttachSeam::StatusBeforeOutputLock);
        let mut output = session.output.lock().expect("terminal output poisoned");
        if session.closed.load(Ordering::Relaxed) {
            return Err("no live terminal session for program status");
        }
        output.status.apply_control(
            report,
            session.focus_epoch.load(Ordering::Relaxed) != 0,
            || session.foreground_program_group(),
        )
    }

    /// The window that owns a live session, for routing a cross-window
    /// broadcast-toggle command back to the right SPA window. Outer `None`
    /// = no such live session; inner `None` = the session has no owning
    /// window (created outside a browser window, so not remote-controllable).
    pub fn session_window_id(&self, id: &str) -> Option<Option<String>> {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        let session = sessions.get(id)?;
        if session.closed.load(Ordering::Relaxed) {
            return None;
        }
        Some(session.window_id())
    }

    /// Snapshot of every live session for the cross-window roster. Mirrors
    /// [`Registry::session_summaries`] but carries `window_id`, whether a page
    /// holds that window, and the `broadcast` toggle, and skips the
    /// per-session cwd probe (the roster is pushed on every change, so it
    /// must stay cheap).
    pub fn roster(&self) -> Vec<RosterEntry> {
        // Presence is read before the session map so the two locks never
        // nest. A window that connects between the reads fires the roster
        // signal, so the next push carries it.
        let live: HashSet<String> = self
            .window_presence
            .get()
            .map(|presence| presence.connected_ids().into_iter().collect())
            .unwrap_or_default();
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        sessions
            .values()
            .filter(|session| !session.closed.load(Ordering::Relaxed))
            .map(|session| {
                let metadata = session.live_metadata();
                let window_id = session.window_id();
                RosterEntry {
                    id: session.id.clone(),
                    tab_name: metadata.name,
                    tmux_name: session.tmux_name(),
                    tab_group: metadata.group,
                    window_live: window_id.as_ref().is_some_and(|id| live.contains(id)),
                    window_id,
                    broadcast: session.broadcast.load(Ordering::Relaxed),
                }
            })
            .collect()
    }

    /// The exit state of any PTY in this registry that has exited, or `None`
    /// while they all run. For the desktop's control-terminal connect flow:
    /// the control tenant runs exactly one PTY (the connect script), so
    /// `Some(exit)` means that script exited -- the token will never come, so
    /// the desktop can stop the scrape early (instead of the full timeout) and
    /// survey on a failing connect instead of stranding an empty window.
    /// The registry-level copy is sticky after a session has been removed by
    /// the websocket path.
    pub fn last_exit(&self) -> Option<TerminalExit> {
        if let Some(exit) = self
            .last_exit
            .lock()
            .expect("terminal registry poisoned")
            .clone()
        {
            return Some(exit);
        }
        // Read with the registry's lock released: an exit owner holds its
        // session's exit for the whole reader drain, and a wait for it here
        // must not make every other registry call wait as well.
        let sessions: Vec<Arc<Session>> = self
            .sessions
            .lock()
            .expect("terminal registry poisoned")
            .values()
            .cloned()
            .collect();
        sessions.iter().find_map(|session| session.recorded_exit())
    }

    /// Set what this tenant's terminals run when an open request carries no
    /// command of its own. `None` restores the default shell. A
    /// single-purpose terminal tenant sets this once at creation so its
    /// window's PTY runs a given program instead of an interactive shell.
    pub fn set_default_program(&self, program: Option<TenantProgram>) {
        *self
            .default_program
            .lock()
            .expect("terminal registry poisoned") = program;
    }

    /// [`set_default_program`](Self::set_default_program) for a shell command
    /// line (an interactive connect script through the login shell).
    pub fn set_default_command(&self, command: Option<String>) {
        self.set_default_program(command.map(TenantProgram::Shell));
    }

    /// Spawn a new session and attach to it. Reaps exited sessions first,
    /// refuses under fd pressure or at the session cap, and settles the tab
    /// name against the live ones.
    pub fn create(&self, opts: CreateOptions) -> Result<AttachHandle, CreateError> {
        self.create_with_flow(opts, None)
    }

    fn create_with_flow(
        &self,
        mut opts: CreateOptions,
        flow: Option<OutputFlow>,
    ) -> Result<AttachHandle, CreateError> {
        // Clear dead-process ghosts before minting: a killed session lingers in
        // the map (its controller thread records `exit` on exit but never
        // reaps the entry), so it would hold its tab name + occupy a
        // `session_cap` slot against a re-spawn under the same name. See
        // [`reap_exited`].
        self.reap_exited();
        // Global pre-spawn gate (fd pressure -- an fd_snapshot read_dir): does
        // not need the sessions lock, so run it before taking it, keeping that
        // blocking I/O off the registry lock.
        reject_terminal_spawn_if_fd_pressure()?;
        // Validate the cap + mint the id under the lock, but SPAWN (openpty +
        // fork/exec) OUTSIDE it so a create's PTY launch doesn't stall every
        // other terminal op on the registry mutex.
        let (id, program) = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            if sessions.len() >= self.config.terminal.session_cap {
                return Err(CreateError::Capped);
            }
            // A tenant opened to run a specific program applies it to any
            // session that brings no command of its own, so the window's
            // terminal runs the program; an explicit per-session command wins.
            //
            // Only a session that inherits a TENANT default shell command
            // (a single-purpose / devserver CONTROL tenant) echoes the bare
            // `{command}\r\n` banner. A per-session command (a team agent
            // terminal spawned via `POST /api/terminals`, or a restart override)
            // is NOT a single-purpose tenant and gets no banner, and an exec
            // program has no command line to echo.
            let program = if opts.command.is_none() {
                let default = self
                    .default_program
                    .lock()
                    .expect("terminal registry poisoned")
                    .clone();
                match default {
                    Some(TenantProgram::Shell(command)) => {
                        opts.command = Some(command);
                        SpawnProgram::Shell { announce: true }
                    }
                    Some(TenantProgram::Exec(argv)) => SpawnProgram::Exec(argv),
                    None => SpawnProgram::Shell { announce: false },
                }
            } else {
                SpawnProgram::Shell { announce: false }
            };
            (self.unused_id(&sessions), program)
        };
        let mut reservation =
            self.reserve_metadata(opts.tab_name.take(), opts.tab_group.take(), None);
        opts.tab_name = reservation.metadata.name.clone();
        opts.tab_group = Some(reservation.metadata.group.clone());
        #[cfg(test)]
        self.wait_at_spawn_barrier();
        let config = self.spawn_config();
        let session = Session::spawn(
            id.clone(),
            config,
            opts,
            program,
            self.generation_counter.fetch_add(1, Ordering::Relaxed),
            self.last_exit.clone(),
            self.reader_wake.clone(),
        )
        .map_err(CreateError::Spawn)?;
        let lifecycle = self
            .window_lifecycle
            .lock()
            .expect("terminal window lifecycle poisoned");
        let mut sessions = self.sessions.lock().expect("terminal registry poisoned");
        let mut reservations = self
            .name_reservations
            .lock()
            .expect("terminal name reservations poisoned");
        // Re-check under the re-acquired lock: a concurrent create may have
        // filled the cap (or -- astronomically -- taken the random id) while we
        // spawned. If so, reap the orphan PTY before dropping it (no Drop).
        let native_closed = self.native_window_closed(&lifecycle, session.window_id().as_deref());
        if native_closed
            || sessions.len() >= self.config.terminal.session_cap
            || sessions.contains_key(&id)
        {
            reservation.release_locked(&mut reservations);
            drop(reservations);
            drop(sessions);
            drop(lifecycle);
            session.close(CloseReason::Shutdown);
            return Err(if native_closed {
                CreateError::Closed
            } else {
                CreateError::Capped
            });
        }
        sessions.insert(id.clone(), session.clone());
        self.apply_program_status(&session);
        // Convert reservation -> live session while both uniqueness stores
        // are locked, so another settlement never sees an unowned gap.
        reservation.release_locked(&mut reservations);
        drop(reservations);
        drop(sessions);
        self.window_became_active(&lifecycle, &session);
        drop(lifecycle);
        // Park after the insert so the park commit's host snapshot sees the
        // session; a windowed create only reports success once its fd name
        // is durably in the restart manifest.
        #[cfg(target_os = "linux")]
        self.park_if_windowed(&session);
        self.notify_roster_change();
        Ok(session.attach_resuming_with_progress(Resume::Since(Some(0)), flow))
    }

    /// Add a session for one pane of a tmux connection, under the pane cap
    /// rather than `terminal.session_cap`, with its tab name settled against
    /// the live ones. The connection's channel receives its commands.
    fn add_tmux_pane(
        &self,
        spec: TmuxPaneSpec,
        sink: std::sync::mpsc::Sender<PaneCommand>,
    ) -> Result<Arc<Session>, CreateError> {
        let id = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            let panes = sessions
                .values()
                .filter(|session| session.is_tmux_pane())
                .count();
            if panes >= TMUX_PANE_SESSION_CAP {
                return Err(CreateError::Capped);
            }
            self.unused_id(&sessions)
        };
        let mut spec = spec;
        let tmux_name = spec.name.take();
        let mut reservation =
            self.reserve_metadata(tmux_name.clone(), Some(spec.group.clone()), None);
        spec.name = reservation.metadata.name.clone();
        spec.group = reservation.metadata.group.clone();
        let session = Session::for_tmux_pane(
            id.clone(),
            &self.config,
            spec,
            sink,
            self.generation_counter.fetch_add(1, Ordering::Relaxed),
        );
        session.set_tmux_name(tmux_name);
        {
            let mut sessions = self.sessions.lock().expect("terminal registry poisoned");
            let mut reservations = self
                .name_reservations
                .lock()
                .expect("terminal name reservations poisoned");
            if sessions.contains_key(&id) {
                reservation.release_locked(&mut reservations);
                return Err(CreateError::Capped);
            }
            sessions.insert(id, session.clone());
            self.apply_program_status(&session);
            reservation.release_locked(&mut reservations);
        }
        self.notify_roster_change();
        Ok(session)
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn create_tmux_pane_for_test(
        &self,
        connection: u64,
        pane: u32,
        size: PtySize,
    ) -> Result<AttachHandle, CreateError> {
        let spec = TmuxPaneSpec {
            pane: TmuxPaneRef {
                connection: TmuxConnectionId(connection),
                pane: chan_tmux::PaneId(pane),
            },
            name: Some("stream pane".into()),
            group: "tmux".into(),
            window_id: Some("stream-window".into()),
            size,
        };
        let (sink, _commands) = std::sync::mpsc::channel();
        self.add_tmux_pane(spec, sink)
            .map(|session| session.attach(None))
    }

    /// Relaunch session `id` in place under the same id, applying `overrides`
    /// to its spawn options. `Ok(false)` when the id is unknown or closed, or
    /// when a concurrent operation replaced the session during the spawn;
    /// `Err` when the new PTY cannot be spawned.
    pub fn restart(&self, id: &str, overrides: RestartOverrides) -> Result<bool, CreateError> {
        let RestartOverrides {
            tab_name,
            tab_group,
            window_id,
            command,
            env,
            profile,
        } = overrides;
        let old = self
            .sessions
            .lock()
            .expect("terminal registry poisoned")
            .get(id)
            .cloned();
        let Some(old) = old else {
            return Ok(false);
        };
        if old.closed.load(Ordering::Relaxed) {
            return Ok(false);
        }
        if old.is_tmux_pane() {
            // There is no process to run again: the pane is tmux's.
            tracing::info!(session = %id, "a tmux pane session is not restarted");
            return Ok(false);
        }
        reject_terminal_spawn_if_fd_pressure()?;
        let mut opts = old.restart_options();
        if tab_name.is_some() {
            opts.tab_name = tab_name;
        }
        if let Some(group) = tab_group {
            opts.tab_group = group;
        }
        if window_id.is_some() {
            opts.window_id = window_id;
        }
        // Command/env override semantics: see [`RestartOverrides::command`].
        if let Some(cmd) = command {
            opts.command = Some(cmd);
        }
        if let Some(extra_env) = env {
            opts.env.extend(extra_env);
        }
        // Switching the tab's shell. Absent, the session restarts with the
        // profile it was spawned with, which `restart_options()` carried over --
        // restart means "same shell again".
        if profile.is_some() {
            opts.profile = profile;
        }
        let mut reservation =
            self.reserve_metadata(opts.tab_name.take(), opts.tab_group.take(), Some(id));
        opts.tab_name = reservation.metadata.name.clone();
        opts.tab_group = Some(reservation.metadata.group.clone());
        // A restart re-runs the command but does NOT re-echo the running banner:
        // the banner names a tenant's launch command (control connect), while a
        // restart override (e.g. the team-bootstrap flip from a host shell to
        // the lead's `claude`) is not a single-purpose-tenant launch. An exec
        // session re-execs its argv unless the override names a shell command,
        // which then owns the tab as it would on a shell session.
        let program = match old.exec_argv.clone() {
            Some(argv) if opts.command.is_none() => SpawnProgram::Exec(argv),
            _ => SpawnProgram::Shell { announce: false },
        };
        let config = self.spawn_config();
        let session = Session::spawn(
            id.to_string(),
            config,
            opts,
            program,
            self.generation_counter.fetch_add(1, Ordering::Relaxed),
            self.last_exit.clone(),
            self.reader_wake.clone(),
        )
        .map_err(CreateError::Spawn)?;
        let lifecycle = self
            .window_lifecycle
            .lock()
            .expect("terminal window lifecycle poisoned");
        let mut sessions = self.sessions.lock().expect("terminal registry poisoned");
        let mut reservations = self
            .name_reservations
            .lock()
            .expect("terminal name reservations poisoned");
        match sessions.get(id) {
            Some(current)
                if Arc::ptr_eq(current, &old)
                    && !self.native_window_closed(&lifecycle, session.window_id().as_deref()) =>
            {
                sessions.insert(id.to_string(), session.clone());
                self.apply_program_status(&session);
                reservation.release_locked(&mut reservations);
                drop(reservations);
                drop(sessions);
                self.window_became_active(&lifecycle, &session);
                drop(lifecycle);
                // Restart transaction order: park the NEW incarnation (store +
                // durable manifest commit) BEFORE the old entry is removed and
                // its child killed, so no crash instant leaves the terminal
                // absent from both the store and the manifest. The names never
                // collide (the child pid differs). `close_for_restart` unparks
                // the old incarnation on its way to the kill.
                #[cfg(target_os = "linux")]
                self.park_if_windowed(&session);
                // Signal an in-place restart (not a close) on the old channel so
                // an attached `/ws` reader re-attaches to the relaunched session
                // under the same id instead of dropping the tab.
                old.close_for_restart();
                self.notify_roster_change();
                Ok(true)
            }
            // A concurrent op replaced or removed the session while we spawned;
            // the freshly-spawned `session` was never inserted, so reap its PTY
            // before dropping it (Session has no Drop) -- else the orphan child +
            // fds leak.
            Some(_) | None => {
                reservation.release_locked(&mut reservations);
                drop(reservations);
                drop(sessions);
                drop(lifecycle);
                session.close(CloseReason::Shutdown);
                Ok(false)
            }
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn attach(&self, id: &str, since: Option<u64>) -> Option<AttachHandle> {
        self.attach_for_ws(id, since, None)
    }

    /// Feed `bytes` through a live session's output path as if its PTY had
    /// read them, so a test can place output at an exact point of an attach.
    /// Returns false when no live session has that id.
    #[cfg(any(test, feature = "test-util"))]
    pub fn inject_output(&self, id: &str, bytes: &[u8]) -> bool {
        let session = self
            .sessions
            .lock()
            .expect("terminal registry poisoned")
            .get(id)
            .cloned();
        match session {
            Some(session) if !session.closed.load(Ordering::Relaxed) => {
                session.record_output(bytes);
                true
            }
            _ => false,
        }
    }

    /// How many attach handles a session has out, so a test can wait for a
    /// socket's route to drop its own. `None` when no session has that id.
    #[cfg(any(test, feature = "test-util"))]
    pub fn attach_count(&self, id: &str) -> Option<usize> {
        self.sessions
            .lock()
            .expect("terminal registry poisoned")
            .get(id)
            .map(|session| session.attach_count.load(Ordering::Relaxed))
    }

    /// Attach to live session `id`, replaying output after the `since` cursor
    /// (`None` replays the whole ring). `None` when the id is unknown or
    /// closed. `flow` is how a WebSocket's output is paced; `None` is an
    /// attachment that takes no output lease.
    pub fn attach_for_ws(
        &self,
        id: &str,
        since: Option<u64>,
        flow: Option<OutputFlow>,
    ) -> Option<AttachHandle> {
        self.attach_resuming(id, |_| Resume::Since(since), flow)
    }

    /// Attach live session `id` from the resume `choose` picks for it. The
    /// choice reads the session the attach takes, so a client's cursor is
    /// never applied to a life it was not chosen against: a restart that
    /// replaces the session after the lookup reaches this handle as
    /// [`SessionLifecycle::Restarted`], as it reaches any attached view.
    fn attach_resuming(
        &self,
        id: &str,
        choose: impl FnOnce(&Session) -> Resume,
        flow: Option<OutputFlow>,
    ) -> Option<AttachHandle> {
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(id, AttachSeam::ResumeBeforeLookup);
        let session = self
            .sessions
            .lock()
            .expect("terminal registry poisoned")
            .get(id)
            .cloned()?;
        if session.closed.load(Ordering::Relaxed) {
            return None;
        }
        let resume = choose(&session);
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(id, AttachSeam::ResumeBeforeAttach);
        Some(session.attach_resuming_with_progress(resume, flow))
    }

    #[cfg(test)]
    pub fn get_or_create(
        &self,
        id: Option<&str>,
        since: Option<u64>,
        opts: CreateOptions,
    ) -> Result<AttachHandle, CreateError> {
        self.get_or_create_for_ws(id, since, opts, TerminalPlacement::default(), None, None)
    }

    /// Reattach to session `id` when it is live, re-homing it to the attaching
    /// window and placement, or else spawn a new one from `opts`. The `since`
    /// cursor is honoured when no `client_generation` is sent or when it
    /// matches the live session; a non-zero cursor of the live generation
    /// resumes as the live socket's recovery does, so the handle continues
    /// its view ([`AttachHandle::continues_view`]). Any other generation
    /// replays from the start: the generation of the process a lossy
    /// restore came from with a missed count when its cursor is past the
    /// restore. That predecessor with a cursor, and every other non-live
    /// generation, are marked [`AttachHandle::replaces_view`] to replace
    /// the kept view, except a lossy predecessor with no replay bytes:
    /// an empty ring or a skipped alternate-screen replay. A predecessor
    /// without a cursor is fresh.
    /// A cursor past the ring's end also replays from the start, with a
    /// missed count. The resume is chosen against the session the attach
    /// takes, so a restart after that choice reaches the handle as
    /// [`SessionLifecycle::Restarted`] and never as the next life resumed
    /// from this client's cursor.
    /// `Err(Closed)` when `id` names an explicitly closed session, and
    /// `Err(Exited)` with its exit when it names one removed after its exit.
    /// The one attach this makes carries the WebSocket's `flow`, so its lease,
    /// replay and subscription are captured together.
    pub fn get_or_create_for_ws(
        &self,
        id: Option<&str>,
        since: Option<u64>,
        opts: CreateOptions,
        placement: TerminalPlacement,
        client_generation: Option<u64>,
        flow: Option<OutputFlow>,
    ) -> Result<AttachHandle, CreateError> {
        let TerminalPlacement {
            pane_id,
            side,
            tab_id,
        } = placement;
        if let Some(id) = id {
            // Honor the client's `since` cursor for a resume only when the
            // generation it echoes still matches the live session: a restart
            // reuses the id but resets the ring/`seq` to 0, so a stale cursor
            // would otherwise replay an empty delta with missed=0 (silent
            // desync). A non-zero cursor the live generation proves names the
            // screen its client kept, on either screen, so the view resumes as
            // its live socket's recovery would: no mode the program changed
            // while the socket was down survives on it. A client that is not
            // resuming echoes NO generation -- its `since` (the SPA's
            // `Some(0)`) is honored as sent so a ring overflow still surfaces
            // via `missed_bytes`. The session frame does not say which arm
            // was taken: `web/packages/workspace-app/src/terminal/attachReplay.ts`
            // reads this rule again to know whether a session frame continues
            // its view (`continued`), so a change here changes that reading too.
            let resume = |session: &Session| match client_generation {
                Some(g) if session.generation() == g => match since {
                    Some(cursor) if cursor > 0 => Resume::Live(cursor),
                    _ => Resume::Since(since),
                },
                // Echoed a generation that no longer matches (e.g. a restart it
                // did not observe): its cursor is stale -> full replay.
                Some(g) => session.resume_other_generation(g, since),
                // Not a resume attempt: pass `since` through unchanged.
                None => Resume::Since(since),
            };
            if let Some(handle) = self.attach_resuming(id, resume, flow) {
                // Move invariant: re-home the session to the attaching window.
                // A cross-window terminal move re-binds it here, so a later
                // `close_for_window(source)` reaps only sessions still bound to
                // the source -- not the one that just moved away.
                if !self.rebind_session_window(id, opts.window_id.clone()) {
                    return Err(CreateError::Closed);
                }
                self.bind_session_layout(id, pane_id, side, tab_id);
                return Ok(handle);
            }
            match self.ended(id) {
                Some(SessionEnd::Closed) => return Err(CreateError::Closed),
                Some(SessionEnd::Exited(exit)) => return Err(CreateError::Exited(exit)),
                None => {}
            }
        }
        let handle = self.create_with_flow(opts, flow)?;
        self.bind_session_layout(handle.id(), pane_id, side, tab_id);
        Ok(handle)
    }

    /// Re-home a live session to `window_id` (the attaching window). No-op for a
    /// windowless (`None`) reattach or a vanished session. See
    /// [`Session::set_window_id`].
    fn rebind_session_window(&self, id: &str, window_id: Option<String>) -> bool {
        if window_id.is_none() {
            return true;
        }
        let lifecycle = self
            .window_lifecycle
            .lock()
            .expect("terminal window lifecycle poisoned");
        let ended = self.exited_sessions();
        let (session, previous, previous_update) = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            if self.native_window_closed(&lifecycle, window_id.as_deref()) {
                return false;
            }
            let Some(session) = sessions.get(id).cloned() else {
                return false;
            };
            // The window it moved to now holds it; the source's discard no longer
            // needs to spare it.
            self.moved_out
                .lock()
                .expect("terminal registry poisoned")
                .remove(id);
            let previous = session.window_id();
            session.set_window_id(window_id.clone());
            let previous_update = if previous != window_id {
                let reaper = self
                    .window_reaper
                    .lock()
                    .expect("terminal registry poisoned")
                    .clone();
                match (previous.as_deref(), reaper) {
                    (Some(previous), Some(reaper)) => {
                        let survivor = sessions
                            .values()
                            .find(|current| {
                                current.window_id().as_deref() == Some(previous)
                                    && !ended.iter().any(|old| Arc::ptr_eq(old, current))
                            })
                            .map(|current| crate::windows::NativeTerminalExit {
                                session: current.id.clone(),
                                generation: current.generation,
                            });
                        Some((reaper, survivor))
                    }
                    _ => None,
                }
            } else {
                None
            };
            (session, previous, previous_update)
        };
        if previous != window_id {
            if let (Some(previous), Some((reaper, survivor))) =
                (previous.as_deref(), previous_update)
            {
                (reaper.active)(previous, survivor);
            }
            self.window_became_active(&lifecycle, &session);
        }
        drop(lifecycle);
        #[cfg(target_os = "linux")]
        if session.is_fdstore_parked() {
            // A cross-window move must republish the manifest: restore skips
            // a session whose recorded window row no longer exists.
            if previous != window_id {
                session.parked_changed();
            }
        } else {
            // A windowless session gaining its first window becomes parkable.
            self.park_if_windowed(&session);
        }
        true
    }

    /// Record the browser-reported pane + tab placement on a live session, for
    /// `cs term list` window->pane->tab tracing. Sent on every (re)attach; a
    /// `None` on either axis leaves the prior value (a server-spawned session
    /// that never attached has neither). Best-effort -- the ids re-bind on
    /// split/move, so the list shows the last attach's coordinates.
    fn bind_session_layout(
        &self,
        id: &str,
        pane_id: Option<String>,
        side: Option<PaneSide>,
        tab_id: Option<String>,
    ) {
        if pane_id.is_none() && side.is_none() && tab_id.is_none() {
            return;
        }
        self.update_session_layout(id, pane_id, side, tab_id);
    }

    /// Refresh browser-reported layout coordinates without reconnecting the
    /// terminal WebSocket. Moving a tab between Hybrid sides keeps the mounted
    /// terminal alive, so its socket sends a placement frame instead.
    pub fn update_session_layout(
        &self,
        id: &str,
        pane_id: Option<String>,
        side: Option<PaneSide>,
        tab_id: Option<String>,
    ) -> bool {
        let session = self
            .sessions
            .lock()
            .expect("terminal registry poisoned")
            .get(id)
            .cloned();
        let Some(session) = session else {
            return false;
        };
        session.set_pane_id(pane_id);
        session.set_side(side);
        session.set_tab_id(tab_id);
        // Placement rides the restart manifest; republish so a crash restore
        // does not resurrect an arbitrarily old pane placement (a Hybrid-side
        // move without a reconnect changes it too).
        #[cfg(target_os = "linux")]
        session.parked_changed();
        true
    }

    /// Remove session `id` and kill its PTY, broadcasting `Closed(reason)`.
    /// An explicit close is remembered so a later reattach is refused. False
    /// when the id is unknown.
    pub fn close(&self, id: &str, reason: CloseReason) -> bool {
        self.close_if(id, reason, |_| true)
    }

    /// [`close`](Self::close) for a caller that chose the session before it
    /// took the registry's lock: `wanted` sees the session `id` names now,
    /// under that lock, and a refusal closes nothing.
    fn close_if(
        &self,
        id: &str,
        reason: CloseReason,
        wanted: impl FnOnce(&Arc<Session>) -> bool,
    ) -> bool {
        let session = {
            let lifecycle = self
                .window_lifecycle
                .lock()
                .expect("terminal window lifecycle poisoned");
            let ended = self.exited_sessions();
            let (session, survivor) = {
                let mut sessions = self.sessions.lock().expect("terminal registry poisoned");
                let session = if sessions.get(id).is_some_and(wanted) {
                    sessions.remove(id)
                } else {
                    None
                };
                let survivor = session
                    .as_ref()
                    .and_then(|session| session.window_id())
                    .and_then(|window_id| {
                        // Preserve an existing pending exit when no live work remains;
                        // detached reaping still needs the removed exact incarnation.
                        sessions
                            .values()
                            .filter(|current| {
                                current.window_id().as_deref() == Some(&window_id)
                                    && !ended.iter().any(|old| Arc::ptr_eq(old, current))
                            })
                            .max_by_key(|current| current.generation)
                            .cloned()
                    });
                if session.is_some() && reason == CloseReason::Explicit {
                    self.record_end(id, SessionEnd::Closed);
                }
                (session, survivor)
            };
            if let Some(survivor) = survivor {
                self.window_became_active(&lifecycle, &survivor);
            }
            session
        };
        if let Some(session) = session {
            session.close(reason);
            // A control session that ends with its tmux (the shell was the
            // client) queued the connection's last work, the pane ends and
            // the window removals, which the drainer would skip on a closed
            // session; perform it now, so no window outlives its connection.
            self.perform_tmux_work(&session);
            self.notify_roster_change();
            true
        } else {
            false
        }
    }

    /// Drop session `id` from the registry without closing its PTY, ending
    /// only its fd-store membership, and remember its recorded exit for a
    /// reattach that names the id. False when the id is unknown.
    pub fn remove(&self, id: &str) -> bool {
        let session = self
            .sessions
            .lock()
            .expect("terminal registry poisoned")
            .get(id)
            .cloned();
        session.is_some_and(|session| self.remove_session(id, &session, false))
    }

    /// Drop the session incarnation `handle` attached to, as
    /// [`remove`](Self::remove) does, only while the registry still holds that
    /// incarnation under its id. A restart in place puts a new incarnation
    /// under the same id, and an attachment to the old one that ends on the
    /// old exit leaves the new one registered. False when the id names
    /// another incarnation or none.
    pub fn remove_incarnation(&self, handle: &AttachHandle) -> bool {
        self.remove_session(handle.id(), &handle.session, true)
    }

    /// Remove `id`, or with `only_this` only while it still names `session`,
    /// recording `session`'s exit when the entry removed is `session`. The
    /// exit is read before the registry's lock is taken: its owner holds the
    /// exit lock through the reader drain, and a wait for it must not hold up
    /// every other registry call.
    fn remove_session(&self, id: &str, session: &Arc<Session>, only_this: bool) -> bool {
        let exit = session.recorded_exit();
        let removed = {
            let mut sessions = self.sessions.lock().expect("terminal registry poisoned");
            match sessions
                .get(id)
                .map(|current| Arc::ptr_eq(current, session))
            {
                Some(true) => {
                    let removed = sessions.remove(id);
                    if let Some(exit) = exit {
                        self.record_end(id, SessionEnd::Exited(exit));
                    }
                    removed
                }
                Some(false) if !only_this => sessions.remove(id),
                Some(false) | None => None,
            }
        };
        if let Some(session) = removed {
            // A removal without a close still ends the session's store
            // membership; unpark is take-once, so a prior exit/close already
            // having done it is fine.
            session.unpark_fdstore();
            // A control session whose process was the tmux client leaves with
            // its connection's last work queued (the pane ends, the window
            // removals); the drainer no longer sees it, so perform it here.
            self.perform_tmux_work(&session);
            if session.recorded_exit().is_some() {
                self.window_session_exited(&session, WindowExit::Attached);
            }
            self.notify_roster_change();
            true
        } else {
            false
        }
    }

    /// Record that window `window_id` has a durable saved layout blob, so its
    /// detached terminal sessions are kept alive (reattachable on reconnect)
    /// instead of orphan-reaped. Called on a `PUT /api/session?w=<window_id>`.
    /// Idempotent.
    pub fn mark_window_persisted(&self, window_id: &str) {
        self.persisted_windows
            .lock()
            .expect("terminal registry poisoned")
            .insert(window_id.to_string());
    }

    /// Whether `window_id` is marked persisted (its detached sessions are spared
    /// the orphan-grace reap). The read side of
    /// [`mark_window_persisted`](Self::mark_window_persisted).
    pub fn is_window_persisted(&self, window_id: &str) -> bool {
        self.persisted_windows
            .lock()
            .expect("terminal registry poisoned")
            .contains(window_id)
    }

    /// Close every live session owned by `window_id` (its PTYs are killed and
    /// fds released). Returns how many were closed. The window-scoped sibling
    /// of [`Registry::close`]; the discard primitive behind
    /// [`Registry::forget_window`].
    pub fn close_for_window(&self, window_id: &str, reason: CloseReason) -> usize {
        let selected: Vec<Arc<Session>> = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            sessions
                .iter()
                .filter(|(_, session)| session.window_id().as_deref() == Some(window_id))
                .map(|(_, session)| session.clone())
                .collect()
        };
        self.close_selected_window_sessions(window_id, selected, reason)
    }

    fn close_selected_window_sessions(
        &self,
        window_id: &str,
        selected: Vec<Arc<Session>>,
        reason: CloseReason,
    ) -> usize {
        selected
            .into_iter()
            .filter(|old| {
                self.close_if(&old.id, reason, |current| {
                    Arc::ptr_eq(current, old) && current.window_id().as_deref() == Some(window_id)
                })
            })
            .count()
    }

    /// Running processes, excluding retained exited-output sessions. Exit
    /// reads happen outside the registry lock, as they do for the reaper.
    pub fn live_count(&self) -> usize {
        self.count_live(None)
    }

    /// Running processes currently bound to this window.
    pub fn count_for_window(&self, window_id: &str) -> usize {
        self.count_live(Some(window_id))
    }

    fn count_live(&self, window_id: Option<&str>) -> usize {
        let sessions: Vec<_> = self
            .sessions
            .lock()
            .expect("terminal registry poisoned")
            .values()
            .filter(|session| {
                window_id.is_none_or(|window| session.window_id().as_deref() == Some(window))
            })
            .cloned()
            .collect();
        sessions
            .iter()
            .filter(|session| {
                !session.closed.load(Ordering::Relaxed) && session.recorded_exit().is_none()
            })
            .count()
    }

    /// A window was DISCARDED (its layout blob was DELETEd -- `^W` to empty,
    /// `^D`, `Ctrl+Shift+W` (off-mac tab close) / `Ctrl+Alt+W` (off-mac window
    /// close), or an empty window). Drop it from the persisted
    /// set and immediately reap its terminal sessions. This is what frees a
    /// busy detached session the idle pruner deliberately keeps alive, and so
    /// is the discard half of "discard ⇒ reap; persist ⇒ keep". Returns how
    /// many sessions were reaped. Called on a `DELETE /api/session?w=<window_id>`.
    ///
    /// A session the window moved out (see
    /// [`unpersist_window`](Self::unpersist_window)) is spared: it belongs to
    /// the window it was dropped on, whose attach may not have rebound it yet.
    pub fn forget_window(&self, window_id: &str) -> usize {
        self.persisted_windows
            .lock()
            .expect("terminal registry poisoned")
            .remove(window_id);
        let spared: HashSet<String> = {
            let mut moved_out = self.moved_out.lock().expect("terminal registry poisoned");
            let spared = moved_out
                .iter()
                .filter(|(_, from)| from.as_str() == window_id)
                .map(|(id, _)| id.clone())
                .collect::<HashSet<_>>();
            moved_out.retain(|_, from| from.as_str() != window_id);
            spared
        };
        let selected: Vec<Arc<Session>> = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            sessions
                .iter()
                .filter(|(id, session)| {
                    session.window_id().as_deref() == Some(window_id) && !spared.contains(*id)
                })
                .map(|(_, session)| session.clone())
                .collect()
        };
        self.close_selected_window_sessions(window_id, selected, CloseReason::Explicit)
    }

    /// Drop `window_id` from the persisted set WITHOUT reaping its sessions.
    /// The discard half of a cross-window move-out: the source
    /// window emptied because its tab moved away, so its layout blob is deleted
    /// (it leaves `cs window list`) but the moved PTY must survive; reattach
    /// rebinds it to the target. A move-out DELETE
    /// (`?w=W&moved=1&session=S`) routes here; a real discard (`?w=W`) routes
    /// through [`forget_window`](Self::forget_window) and reaps.
    ///
    /// `moved_session`, when it is still bound to the window, is recorded as
    /// moved out, so the window's later discard (the desktop host closing the
    /// emptied window) does not reap it before the target attaches. Any other
    /// session bound to the window has no tab showing it, since a window sends
    /// this only once it holds none, and that discard reaps it.
    ///
    /// `None` is a terminal that moved before its session frame gave the tab
    /// an id: one of the sessions bound here is the one the target is about
    /// to attach, and nothing says which, so every session still bound to the
    /// window is recorded as moved out. Reaping the wrong one would kill the
    /// shell the user just moved; the others are left to the orphan reap.
    pub fn unpersist_window(&self, window_id: &str, moved_session: Option<&str>) {
        self.persisted_windows
            .lock()
            .expect("terminal registry poisoned")
            .remove(window_id);
        let moved: Vec<String> = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            let bound = |session: &Arc<Session>| session.window_id().as_deref() == Some(window_id);
            match moved_session {
                Some(id) => sessions
                    .get(id)
                    .filter(|session| bound(session))
                    .map(|_| vec![id.to_string()])
                    .unwrap_or_default(),
                None => sessions
                    .iter()
                    .filter(|(_, session)| bound(session))
                    .map(|(id, _)| id.clone())
                    .collect(),
            }
        };
        let mut moved_out = self.moved_out.lock().expect("terminal registry poisoned");
        for id in moved {
            moved_out.insert(id, window_id.to_string());
        }
    }

    /// Snapshot of every live session, for `cs term list`. The control
    /// socket holds a read handle to the registry and groups these by
    /// `tab_group`. `cwd` is the session's current working directory when
    /// it can be read from the child process and lies under the registry
    /// root or the directory the session was spawned in.
    pub fn session_summaries(&self) -> Vec<TerminalSessionSummary> {
        // Snapshot the live sessions under the lock, then read each cwd AFTER
        // releasing it. `cwd()` shells `lsof` on macOS, so computing it under
        // the sessions mutex made a multi-session `cs term list` serialize N
        // lsof probes while holding the registry lock -- stalling every other
        // terminal op. The snapshot keeps the lock hold to a cheap Arc clone.
        let live: Vec<Arc<Session>> = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            sessions
                .values()
                .filter(|session| !session.closed.load(Ordering::Relaxed))
                .cloned()
                .collect()
        };
        live.into_iter()
            .map(|session| {
                let metadata = session.live_metadata();
                let program_status = session
                    .output
                    .lock()
                    .expect("terminal output poisoned")
                    .status
                    .published
                    .borrow()
                    .clone();
                TerminalSessionSummary {
                    session_id: session.id.clone(),
                    program_status,
                    tab_name: metadata.name,
                    spawn_name: session.spawn_name.clone(),
                    tab_group: metadata.group,
                    window_id: session.window_id(),
                    pane_id: session.pane_id(),
                    side: session.side(),
                    tab_id: session.tab_id(),
                    cwd: session.cwd(),
                    queue_depth: session.queue_depth(),
                    agent: session.derived_submit_agent(),
                }
            })
            .collect()
    }

    /// Write raw bytes to the PTY stdin of every live session matching the
    /// given tab name and/or group, bypassing the write queue. Returns how many
    /// sessions were written to. Tests only: `cs terminal write` goes through
    /// the queue (`enqueue_write_matching`).
    #[cfg(test)]
    pub fn write_input_matching(
        &self,
        tab_name: Option<&str>,
        tab_group: Option<&str>,
        data: &[u8],
    ) -> usize {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        let mut written = 0;
        for session in sessions.values() {
            if session.closed.load(Ordering::Relaxed) {
                continue;
            }
            let metadata = session.live_metadata();
            if !live_metadata_matches(&metadata, tab_name, tab_group) {
                continue;
            }
            session.send_input(data);
            written += 1;
        }
        written
    }

    /// Fan raw input from `source_id` to every OTHER live session in the same
    /// broadcast group whose window differs from the source's. The source PTY
    /// and the source window's broadcast members are handled by the SPA (the
    /// normal `input` frame + the client-side fan, which also respects the
    /// per-member selection); this covers only the cross-window members a
    /// single standalone terminal window's SPA cannot reach, since they live
    /// in this shared registry. Group resolves like `live_metadata_matches`
    /// (absent = `DEFAULT_TERMINAL_GROUP`).
    pub fn broadcast_input_cross_window(&self, source_id: &str, data: &[u8]) {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        let Some(source) = sessions.get(source_id) else {
            return;
        };
        let source_group = source.live_metadata().group;
        let source_window = source.window_id();
        for (id, session) in sessions.iter() {
            if id == source_id || session.closed.load(Ordering::Relaxed) {
                continue;
            }
            let group = session.live_metadata().group;
            // Same group, different window: same-window members are fanned
            // client-side, so skip them here to avoid double-delivery.
            if group != source_group || session.window_id() == source_window {
                continue;
            }
            // Respect the receiver's own broadcast toggle (synced via the
            // `set-broadcast` WS frame). Without this the cross-window fan
            // would reach group members with broadcast OFF, unlike the
            // same-window fan which honors the per-member selection. A
            // member that has not opted in does not receive.
            if !session.broadcast.load(Ordering::Relaxed) {
                continue;
            }
            session.send_input(data);
        }
    }

    /// Enqueue `data` onto the write FIFO of every live session matching the
    /// given tab name and/or group, for `cs terminal write`. Same selector
    /// semantics as `live_metadata_matches` (a `None` axis matches all; both
    /// narrow to the intersection), but the bytes are QUEUED, not written
    /// straight to the PTY: the drainer delivers logical messages when the
    /// agent is idle. See [`EnqueueOutcome`] for the return shape.
    ///
    /// The SENDER is authoritative over which chord applies. `submit` names
    /// the agent to encode for, and that agent's chord is what every matched
    /// session receives; its template still resolves in this process's
    /// environment (env `CHAN_SUBMIT_<AGENT>` > `submit.toml` > built-in).
    ///
    /// The per-session derivation from spawn command and `CHAN_AGENT` is
    /// still computed, but only to report disagreement, never to override the
    /// request. It cannot be authoritative: it is a sniff of the string a
    /// session was spawned with, so it is blind to an agent started by hand
    /// inside a shell session, and there is no way to correct it on a live
    /// session short of restarting it. A sender who names the wrong agent
    /// gets the wrong chord and an ack that says which session disagreed,
    /// which is a better failure than one nobody can override.
    ///
    /// A group write onto a mixed-agent team therefore delivers ONE chord to
    /// every member, so target a mixed group per-session rather than by
    /// group when the members run different agents.
    pub fn enqueue_write_matching(
        &self,
        tab_name: Option<&str>,
        tab_group: Option<&str>,
        data: &str,
        submit: Option<SubmitAgent>,
    ) -> EnqueueOutcome {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        let matched: Vec<(&Arc<Session>, LiveTerminalMetadata)> = sessions
            .values()
            .filter(|session| !session.closed.load(Ordering::Relaxed))
            .map(|session| (session, session.live_metadata()))
            .filter(|(_, metadata)| live_metadata_matches(metadata, tab_name, tab_group))
            .collect();
        let single = matched.len() == 1;
        let mut outcome = EnqueueOutcome::default();
        for (session, metadata) in matched {
            let derived = session.derived_submit_agent();
            let resolved = submit.map(ResolvedSubmit::resolve);
            match session.enqueue_cs_write(data.to_string(), resolved) {
                Some(position) => {
                    outcome.queued += 1;
                    if single {
                        outcome.position = Some(position);
                    }
                    if let Some(requested) = submit {
                        if derived != Some(requested) {
                            outcome.diverged.push(SubmitDivergence {
                                tab: metadata.name.unwrap_or_else(|| session.id.clone()),
                                derived,
                            });
                        }
                    }
                }
                None if data.len() > MAX_TERMINAL_WRITE_BYTES => outcome.oversized += 1,
                None => outcome.full += 1,
            }
        }
        outcome
    }

    /// Full replay-ring snapshots of every live session whose tab name is
    /// `tab_name`, as `(session_id, bytes)`, for `cs terminal scrollback`.
    /// The bytes are the raw PTY stream the WS attach replays (ANSI and
    /// all), so a reader sees exactly what is on screen. There is no group
    /// axis: scrollback targets one terminal, and the control socket
    /// enforces the single-match policy, so this stays a thin selector over
    /// `live_metadata_matches`.
    pub fn scrollback_matching(&self, tab_name: &str) -> Vec<(String, Vec<u8>)> {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        sessions
            .values()
            .filter(|session| !session.closed.load(Ordering::Relaxed))
            .filter(|session| session.live_metadata().name.as_deref() == Some(tab_name))
            .map(|session| (session.id.clone(), session.scrollback()))
            .collect()
    }

    /// Raw replay-ring bytes of every live session in this registry,
    /// concatenated. A standalone terminal tenant typically holds one
    /// session, so this is its full PTY output for a caller that scrapes
    /// it (e.g. reading a connect script's output to find a printed token).
    pub fn all_scrollback(&self) -> Vec<u8> {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        let mut out = Vec::new();
        for session in sessions.values() {
            if !session.closed.load(Ordering::Relaxed) {
                out.extend_from_slice(&session.scrollback());
            }
        }
        out
    }

    /// Restart every live session matching the given tab name and/or
    /// group, for `cs terminal restart`. Same selector semantics as
    /// `live_metadata_matches` (a `None` axis matches all; both narrow to
    /// the intersection). Returns how many sessions were restarted.
    ///
    /// Passing [`RestartOverrides::default`] preserves each session's spawn
    /// command + env, so a session launched with an agent startup command
    /// relaunches that agent. This is the out-of-band server path the Team
    /// Work self-restart needs: a shell cannot restart the very shell running
    /// its own bootstrap script, but the server can. Ids are collected under
    /// the lock and restarted after it is dropped, since `restart()` re-locks
    /// the registry internally.
    pub fn restart_matching(
        &self,
        tab_name: Option<&str>,
        tab_group: Option<&str>,
        overrides: RestartOverrides,
    ) -> Result<usize, CreateError> {
        let ids: Vec<String> = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            sessions
                .values()
                .filter(|session| !session.closed.load(Ordering::Relaxed))
                .filter(|session| {
                    live_metadata_matches(&session.live_metadata(), tab_name, tab_group)
                })
                .map(|session| session.id.clone())
                .collect()
        };
        let mut restarted = 0;
        for id in &ids {
            if self.restart(id, overrides.clone())? {
                restarted += 1;
            }
        }
        Ok(restarted)
    }

    /// Remember how session `id` ended, for a reattach that names it. Called
    /// with the `sessions` lock held, in the critical section that removes the
    /// session.
    fn record_end(&self, id: &str, end: SessionEnd) {
        let mut ended = self.ended_ids.lock().expect("terminal registry poisoned");
        if ended.len() >= ENDED_SESSION_IDS_CAP {
            ended.pop_front();
        }
        ended.push_back((id.to_string(), end));
    }

    /// How session `id` ended, when it was closed explicitly or removed after
    /// its exit (bounded memory; see `ended_ids`).
    fn ended(&self, id: &str) -> Option<SessionEnd> {
        self.ended_ids
            .lock()
            .expect("terminal registry poisoned")
            .iter()
            .rev()
            .find(|(ended, _)| ended == id)
            .map(|(_, end)| end.clone())
    }

    /// Close the matching sessions like [`close_matching`](Self::close_matching),
    /// then wait up to `bound` in total for each child's reap or, for a
    /// restored session, exit observed through its retained pidfd. The report
    /// says which children were observed to end; it does not cover descendants.
    pub fn close_matching_and_wait(
        &self,
        tab_name: Option<&str>,
        tab_group: Option<&str>,
        bound: Duration,
    ) -> Vec<ClosedSession> {
        let sessions: Vec<Arc<Session>> = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            sessions
                .values()
                .filter(|session| !session.closed.load(Ordering::Relaxed))
                .filter(|session| {
                    live_metadata_matches(&session.live_metadata(), tab_name, tab_group)
                })
                .cloned()
                .collect()
        };
        let closed: Vec<Arc<Session>> = sessions
            .into_iter()
            .filter(|session| self.close(&session.id, CloseReason::Explicit))
            .collect();
        let deadline = std::time::Instant::now() + bound;
        closed
            .iter()
            .map(|session| {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                ClosedSession {
                    name: session.live_metadata().name,
                    pid: session.child_pid,
                    ended: session.ended.wait(remaining) == Some(true),
                }
            })
            .collect()
    }

    /// Close every live session matching the given tab name and/or group, for
    /// `cs terminal close`. Same selector semantics as `restart_matching` (a
    /// `None` axis matches all; both narrow to the intersection). Closes the
    /// PTY and removes the registry entry, so the tab name is free at once
    /// rather than held by an entry whose pid was killed out-of-band. Returns
    /// how many sessions were closed.
    pub fn close_matching(&self, tab_name: Option<&str>, tab_group: Option<&str>) -> usize {
        let ids: Vec<String> = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            sessions
                .values()
                .filter(|session| !session.closed.load(Ordering::Relaxed))
                .filter(|session| {
                    live_metadata_matches(&session.live_metadata(), tab_name, tab_group)
                })
                .map(|session| session.id.clone())
                .collect()
        };
        let mut closed = 0;
        for id in &ids {
            if self.close(id, CloseReason::Explicit) {
                closed += 1;
            }
        }
        closed
    }

    /// The DISTINCT window ids that own a live session matching the given
    /// tab name and/or group, for `cs terminal survey`. Same selector
    /// semantics as `live_metadata_matches` (a `None` axis matches all; both
    /// narrow to the intersection). A survey overlay is an SPA-window
    /// affordance, not a PTY one, so the survey transport resolves the tab
    /// selector to the window(s) hosting those tabs and pushes the overlay
    /// there. Sessions with no `window_id` (rare: a session created outside
    /// a browser window) contribute nothing. Order is unspecified; callers
    /// fan the overlay out to each.
    pub fn window_ids_matching(
        &self,
        tab_name: Option<&str>,
        tab_group: Option<&str>,
    ) -> Vec<String> {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for session in sessions.values() {
            if session.closed.load(Ordering::Relaxed) {
                continue;
            }
            let metadata = session.live_metadata();
            if !live_metadata_matches(&metadata, tab_name, tab_group) {
                continue;
            }
            if let Some(window_id) = session.window_id() {
                if seen.insert(window_id.clone()) {
                    out.push(window_id);
                }
            }
        }
        out
    }

    /// Close every session (kill + unpark), returning how many were drained.
    /// Tenant teardown and process shutdown both land here; parked sessions
    /// that must SURVIVE a shutdown are removed beforehand by
    /// `detach_parked_sessions` (Linux only, so not linked here), which only
    /// the devserver's pre-shutdown sweep calls.
    pub fn close_all(&self, reason: CloseReason) -> usize {
        let sessions: Vec<Arc<Session>> = self
            .sessions
            .lock()
            .expect("terminal registry poisoned")
            .drain()
            .map(|(_, session)| session)
            .collect();
        let drained = sessions.len();
        for session in sessions {
            session.close(reason);
        }
        self.notify_roster_change();
        drained
    }

    /// Remove and DETACH every parked session: no kill, no unpark, so the
    /// children keep running against masters the systemd fd store retains.
    /// Only the devserver's graceful-shutdown sweep calls this, after the
    /// final manifest write and before tenant teardown. Unparked sessions
    /// are untouched and die normally in the following `close_all`.
    #[cfg(target_os = "linux")]
    pub fn detach_parked_sessions(&self) -> usize {
        let parked: Vec<Arc<Session>> = {
            let mut sessions = self.sessions.lock().expect("terminal registry poisoned");
            let ids: Vec<String> = sessions
                .iter()
                .filter(|(_, session)| session.is_fdstore_parked())
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter().filter_map(|id| sessions.remove(id)).collect()
        };
        for session in &parked {
            session.detach_for_fdstore_restart();
        }
        if !parked.is_empty() {
            self.notify_roster_change();
        }
        parked.len()
    }

    /// Ask the PTY reader of every parked session to stop once it has read
    /// what the PTY already holds, then wake every reader this registry
    /// started through its one stop descriptor, so an idle reader sees the
    /// request at once. [`wait_parked_readers`](Self::wait_parked_readers)
    /// waits for them; the two are split so a host stops every tenant's
    /// readers at once and waits once.
    #[cfg(target_os = "linux")]
    pub fn request_parked_reader_stop(&self) {
        {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            for session in sessions.values().filter(|s| s.is_fdstore_parked()) {
                session.request_reader_stop();
            }
        }
        self.reader_wake.wake();
    }

    /// Wait until `deadline` for every parked session whose reader was asked
    /// to stop, returning how many readers were still running at the deadline.
    #[cfg(target_os = "linux")]
    pub fn wait_parked_readers(&self, deadline: std::time::Instant) -> usize {
        let stopping: Vec<Arc<Session>> = self
            .sessions
            .lock()
            .expect("terminal registry poisoned")
            .values()
            .filter(|s| s.reader_stop.requested())
            .cloned()
            .collect();
        stopping
            .iter()
            .filter(|session| !session.reader_stop.wait(deadline))
            .count()
    }

    /// Child pids of every not-yet-closed session, for the drain endpoint's
    /// bounded child-death wait.
    pub fn live_child_pids(&self) -> Vec<u32> {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        sessions
            .values()
            .filter(|session| !session.closed.load(Ordering::Relaxed))
            .filter_map(|session| session.child_pid)
            .collect()
    }

    /// Reap sessions whose child PROCESS has exited and that have no client
    /// attached. A dead, unviewed session is a pure ghost -- no process, no
    /// viewer -- so keeping it only leaks the slot and HOLDS its tab name,
    /// making a re-spawn under the same name collide and come up renamed because
    /// the controller thread records `exit` on exit but does not remove the
    /// entry. Distinct axis from `prune_idle_at`, which times out *live*
    /// detached sessions and deliberately keeps persisted windows:
    /// a dead process can't be reattached, only re-spawned, so a persisted
    /// window comes back fresh on reconnect rather than stranding the ghost.
    /// An attached dead session is kept so its client can continue viewing the
    /// final output. Returns how many were reaped. Run before every
    /// [`create`](Self::create) and on the pruner tick.
    pub fn reap_exited(&self) -> usize {
        // The exits are read with the registry's lock released: an exit owner
        // holds its session's exit for the whole reader drain, and a wait for
        // it here must not make every other registry call wait as well.
        let detached: Vec<(String, Arc<Session>)> = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            sessions
                .iter()
                .filter(|(_, session)| session.attach_count.load(Ordering::Relaxed) == 0)
                .map(|(id, session)| (id.clone(), session.clone()))
                .collect()
        };
        let mut reaped = 0;
        for (id, session) in &detached {
            if session.recorded_exit().is_none() {
                continue;
            }
            // The registry was unlocked since this session was chosen: a
            // client may have attached, or a restart may have put a live
            // session under the same id.
            let still_a_ghost = |current: &Arc<Session>| {
                Arc::ptr_eq(current, session) && session.attach_count.load(Ordering::Relaxed) == 0
            };
            if self.close_if(id, CloseReason::Explicit, still_a_ghost) {
                reaped += 1;
                // The shared terminal tenant's hook drops the window-feed row +
                // refreshes the feed. No-op on a workspace / control window
                // (the host scopes it; the row guard double-checks the kind).
                self.window_session_exited(session, WindowExit::Detached);
            }
        }
        reaped
    }

    fn prune_idle(&self) -> usize {
        self.prune_idle_at(now_unix_secs() as i64)
    }

    /// Reap sessions whose window can never come back. Persistence-driven, NOT
    /// activity-driven: a busy detached session refreshes `last_activity` on
    /// every output byte, so an activity rule would never reap htop or a `for`
    /// loop. The rule:
    ///
    /// - **attached** (`attach_count > 0`) -- keep; a client is live on it.
    /// - **detached, window persisted** (a durable layout blob exists, tracked
    ///   in `persisted_windows`) -- keep indefinitely; the window survives a
    ///   client disconnect and reattaches on reconnect (browser-tab / devserver
    ///   semantics). Discard reaps it explicitly via [`Registry::forget_window`].
    /// - **detached, window NOT persisted** (browser window that never saved a
    ///   blob -- a hard client crash before any save) -- orphan; reap once it has
    ///   been detached longer than the grace.
    /// - **detached, no `window_id`** (a headless `cs terminal new` from a
    ///   native terminal) -- activity-idle cleanup, timed off
    ///   `last_activity`; these are intentional, not browser-window orphans.
    ///
    /// The detach/idle grace reuses `terminal.idle_timeout_secs`.
    pub fn prune_idle_at(&self, now: i64) -> usize {
        let idle_timeout = self.config.terminal.idle_timeout_secs as i64;
        let persisted = self
            .persisted_windows
            .lock()
            .expect("terminal registry poisoned")
            .clone();
        let to_close: Vec<String> = {
            let sessions = self.sessions.lock().expect("terminal registry poisoned");
            sessions
                .iter()
                .filter_map(|(id, session)| {
                    if session.attach_count.load(Ordering::Relaxed) != 0 {
                        return None; // a client is attached
                    }
                    if session.is_tmux_pane() {
                        // A pane nobody has opened is still tmux's; its
                        // connection ends it, never the clock.
                        return None;
                    }
                    match session.window_id() {
                        // Persisted window: kept until an explicit discard.
                        Some(window_id) if persisted.contains(&window_id) => None,
                        // Browser window with no durable blob: orphan-grace from
                        // when it last went detached.
                        Some(_) => {
                            let detached = session.detached_at.load(Ordering::Relaxed);
                            (now.saturating_sub(detached) > idle_timeout).then(|| id.clone())
                        }
                        // Headless / control terminal: activity-idle.
                        None => {
                            let last = session.last_activity.load(Ordering::Relaxed);
                            (now.saturating_sub(last) > idle_timeout).then(|| id.clone())
                        }
                    }
                })
                .collect()
        };
        let n = to_close.len();
        for id in to_close {
            self.close(&id, CloseReason::Idle);
        }
        n
    }

    /// Start the minute tick that reaps exited and orphaned sessions on the blocking pool. A stop closes the remaining sessions and ends the pruner task even while a tick is in flight. A cancelled tick join ends the pruner without closing sessions, while a tick panic is resumed through the pruner task. A tick held in a chan-home window save keeps its pool thread, this registry, and the window registry until the home answers; it then finishes that save, skips sessions the stop drained, and prunes the empty map. No second tick starts beside it.
    pub fn spawn_pruner(self: Arc<Self>, mut shutdown_rx: watch::Receiver<bool>) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        self.close_all(CloseReason::Shutdown);
                        break;
                    }
                    _ = tick.tick() => {
                        let registry = Arc::clone(&self);
                        let work = tokio::task::spawn_blocking(move || {
                            registry.reap_exited();
                            registry.prune_idle();
                        });
                        tokio::select! {
                            biased;
                            _ = shutdown_rx.changed() => {
                                self.close_all(CloseReason::Shutdown);
                                break;
                            }
                            result = work => {
                                match result {
                                    Ok(()) => {}
                                    Err(error) if error.is_panic() => {
                                        std::panic::resume_unwind(error.into_panic());
                                    }
                                    Err(_) => break,
                                }
                            }
                        }
                    }
                }
            }
        })
    }

    /// One pass over live sessions' program groups and `cs terminal write` queues.
    /// Snapshots the session Arcs under the lock, then drains each outside it
    /// (delivery touches the session's own queue + PTY, never the registry
    /// map). Group cleanup runs even for an empty queue or a busy agent.
    pub fn drain_writes(&self) {
        self.drain_writes_at(now_unix_millis());
    }

    fn drain_writes_at(&self, now: i64) {
        let sessions: Vec<Arc<Session>> = self
            .sessions
            .lock()
            .expect("terminal registry poisoned")
            .values()
            .filter(|session| !session.closed.load(Ordering::Relaxed))
            .cloned()
            .collect();
        for session in sessions {
            session.prune_program_groups();
            session.tick_tmux(std::time::Instant::now());
            self.perform_tmux_work(&session);
            session.try_drain_batch(now);
        }
    }

    /// The write-queue drainer: ticks every `WRITE_QUEUE_DRAIN_TICK` and
    /// delivers each session's next queued write once its agent is idle. A
    /// sibling of `spawn_pruner` (own task, shuts down on the same signal).
    pub fn spawn_drainer(
        self: Arc<Self>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(WRITE_QUEUE_DRAIN_TICK);
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tick.tick() => {
                        self.drain_writes();
                    }
                }
            }
            tracing::debug!("terminal write drainer stopped on the shutdown signal");
        })
    }

    #[cfg(target_os = "linux")]
    /// Manifest entries for every parked live session: fd name, restore metadata, and bounded replay tail. The kernel's cwd is compared with this registry's configured root as given, without resolving it; a root spelled through a symlink uses the spawn cwd. The snapshot holds the registry's session mutex through the comparison and takes each session's ring mutex to copy its replay tail before that comparison; it asks no root filesystem under those locks.
    pub fn fdstore_manifest_sessions(&self, tenant_prefix: &str) -> Vec<FdStoreManifestEntry> {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        sessions
            .values()
            .filter_map(|session| session.fdstore_manifest_entry(tenant_prefix))
            .collect()
    }

    /// Close parked sessions' status admission and snapshot each status with
    /// its byte position. Later output still follows the existing replay path.
    #[cfg(target_os = "linux")]
    pub fn seal_fdstore_manifest_sessions(&self, tenant_prefix: &str) -> Vec<FdStoreManifestEntry> {
        self.fdstore_manifest_sessions_in_root(tenant_prefix, &self.config.workspace_root, true)
    }

    #[cfg(target_os = "linux")]
    /// The host-wide snapshot's entries, compared with a runtime's stored canonical root. The host holds its routing-map read lock while this method holds the registry's session mutex and each entry takes its session's ring mutex; only procfs supplies the cwd, and neither path is resolved on its filesystem. A root relinked after mount keeps its original comparison until that tenant mounts again.
    pub(crate) fn fdstore_manifest_sessions_in_root(
        &self,
        tenant_prefix: &str,
        canonical_root: &std::path::Path,
        seal: bool,
    ) -> Vec<FdStoreManifestEntry> {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        sessions
            .values()
            .filter_map(|session| {
                session.fdstore_manifest_entry_in_root(tenant_prefix, canonical_root, seal)
            })
            .collect()
    }

    /// `entries`, a snapshot [`Self::fdstore_manifest_sessions`] took for
    /// any tenant, is the committed manifest: the sessions of `tenant_prefix`
    /// it names have their generation durable.
    #[cfg(target_os = "linux")]
    pub fn fdstore_manifest_committed(
        &self,
        tenant_prefix: &str,
        entries: &[FdStoreManifestEntry],
    ) {
        let sessions = self.sessions.lock().expect("terminal registry poisoned");
        for entry in entries
            .iter()
            .filter(|entry| entry.meta.tenant_prefix == tenant_prefix)
        {
            if let Some(session) = sessions.get(&entry.meta.session_id) {
                session.fdstore_manifest_committed(entry.meta.generation);
            }
        }
    }

    /// Adopt the sessions a previous process parked in the systemd fd store,
    /// reporting each one skipped and why.
    #[cfg(target_os = "linux")]
    pub fn restore_fdstore_sessions(
        &self,
        imports: Vec<FdStoreSessionImport>,
    ) -> FdStoreRestoreReport {
        let mut report = FdStoreRestoreReport::default();
        for import in imports {
            let meta = import.meta.clone();
            if meta.tenant_prefix.is_empty() || meta.session_id.is_empty() {
                report.skip_session(&meta, "missing tenant prefix or session id");
                continue;
            }
            let id = meta.session_id.clone();
            {
                let sessions = self.sessions.lock().expect("terminal registry poisoned");
                if sessions.contains_key(&id) {
                    report.skip_session(&meta, "already exists");
                    continue;
                }
                if sessions.len() >= self.config.terminal.session_cap {
                    report.skip_session(&meta, "session cap reached");
                    continue;
                }
            }
            // An imported manifest is provenance, not a proposal: preserve its
            // live name exactly. Reuse settlement only to reserve that exact
            // name; if settlement would suffix it, skip the conflicting import
            // instead of fabricating different restored metadata.
            let mut name_reservation = if meta.tab_name.is_some() {
                let reservation =
                    self.reserve_metadata(meta.tab_name.clone(), meta.tab_group.clone(), None);
                if reservation.metadata.name != meta.tab_name {
                    report.skip_session(&meta, "live terminal name already exists");
                    continue;
                }
                Some(reservation)
            } else {
                None
            };
            // Past the import's generation, and past one minted for it, so a
            // session this process spawns later never repeats either.
            self.generation_counter
                .fetch_max(meta.generation.saturating_add(1), Ordering::Relaxed);
            let had_ring_file = import.ring_fd.is_some();
            let mut config = self.config.clone();
            config.terminal.program_status = self.program_status_enabled();
            config.terminal.tmux = self.tmux_config();
            let session = match Session::from_imported(
                config,
                import,
                self.last_exit.clone(),
                self.reader_wake.clone(),
                || {
                    let minted = mint_lossy_generation(meta.generation);
                    self.generation_counter
                        .fetch_max(minted.saturating_add(1), Ordering::Relaxed);
                    minted
                },
            ) {
                Ok(session) => session,
                Err(e) => {
                    report.skip_session(&meta, e.to_string());
                    continue;
                }
            };
            // A restore mirrors into the ring file it was handed unless it
            // gave the file up, which the store still holds.
            if had_ring_file
                && !session
                    .output
                    .lock()
                    .expect("terminal ring poisoned")
                    .ring
                    .is_mirrored()
            {
                report
                    .abandoned_ring_fds
                    .push(fdstore_ring_fd_name(&id, meta.child_pid));
            }
            let window_id = session.window_id();
            let lifecycle = self
                .window_lifecycle
                .lock()
                .expect("terminal window lifecycle poisoned");
            let mut sessions = self.sessions.lock().expect("terminal registry poisoned");
            let mut reservations = self
                .name_reservations
                .lock()
                .expect("terminal name reservations poisoned");
            if self.native_window_closed(&lifecycle, session.window_id().as_deref())
                || sessions.len() >= self.config.terminal.session_cap
                || sessions.contains_key(&id)
            {
                report.skip_session(&meta, "raced with another restore");
                if let Some(reservation) = name_reservation.as_mut() {
                    reservation.release_locked(&mut reservations);
                }
                drop(reservations);
                drop(sessions);
                drop(lifecycle);
                session.close(CloseReason::Shutdown);
                continue;
            }
            sessions.insert(id, session.clone());
            self.apply_program_status(&session);
            if let Some(reservation) = name_reservation.as_mut() {
                reservation.release_locked(&mut reservations);
            }
            drop(reservations);
            drop(sessions);
            self.window_became_active(&lifecycle, &session);
            drop(lifecycle);
            // ADOPT, not park: the store retained this fd across the restart,
            // so a second FDSTORE would duplicate the entry. Adoption only
            // records the name for the later unpark and manifest membership.
            if let Some(parker) = self.fd_parker() {
                session.adopt_fdstore(&parker);
            }
            if let Some(window_id) = window_id {
                self.mark_window_persisted(&window_id);
            }
            report.restored += 1;
        }
        if report.restored > 0 {
            self.notify_roster_change();
        }
        report
    }

    fn unused_id(&self, sessions: &HashMap<String, Arc<Session>>) -> String {
        loop {
            let id = random_session_id();
            if !sessions.contains_key(&id) {
                return id;
            }
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn len(&self) -> usize {
        self.sessions
            .lock()
            .expect("terminal registry poisoned")
            .len()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        // An unexpected tenant drop is NOT a restart: kill and unpark
        // everything so no child leaks. The devserver's explicit detach
        // sweep is the only preservation path, and it empties the map
        // before any orderly drop gets here.
        if let Ok(mut sessions) = self.sessions.lock() {
            for (_, session) in sessions.drain() {
                session.close(CloseReason::Shutdown);
            }
        }
    }
}

mod queue_details;
pub use queue_details::QueuedMessagePreview;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueSource {
    CsWrite,
    RichPrompt,
}

impl QueueSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::CsWrite => "cs_write",
            Self::RichPrompt => "rich_prompt",
        }
    }
}

/// Which portion of a logical message a queue entry delivers. Gemini's submit
/// chord must arrive as its OWN keypress, and live probing found no fixed
/// sub-idle gap safe across the required input shapes. A Gemini message
/// therefore takes a `Body` entry and a `Chord` entry that the drainer
/// separates with a full idle gate. Everything else is one `Whole` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MessagePart {
    Whole,
    Body,
    Chord,
}

impl MessagePart {
    /// Whether this entry COMPLETES its logical message. Depth counts tails,
    /// and `PromptDelivered` fires on a tagged tail's drain, so a `Body` drain
    /// leaves its message pending.
    fn is_tail(self) -> bool {
        !matches!(self, Self::Body)
    }
}

/// One entry of the per-session FIFO. Submit bytes stay unresolved until
/// drain so consecutive compatible `cs terminal write` notifications can be
/// framed once without embedded submit chords.
#[derive(Debug)]
struct QueuedMessage {
    /// Logical message text. Empty on a `Chord` entry, which carries no text.
    data: String,
    submit: Option<ResolvedSubmit>,
    source: QueueSource,
    /// Rich Prompt message id, on EVERY entry of the message so recall is a
    /// pure retain-filter. `None` for `cs terminal write` pokes.
    prompt_id: Option<String>,
    part: MessagePart,
}

/// Message depth of a queue: the count of TAIL entries. A split Gemini message
/// contributes exactly one tail, so this counts messages, not entries.
fn msg_depth(queue: &VecDeque<QueuedMessage>) -> usize {
    queue
        .iter()
        .filter(|message| message.part.is_tail())
        .count()
}

/// The write-queue gate a session starts with: an empty FIFO, no recorded
/// delivery, and no pending generation-start wait. The fresh and
/// fdstore-restored constructors both take their fields from here, so a
/// restored session cannot come up mid-delivery and stall its own drainer.
fn fresh_queue_state() -> (Mutex<VecDeque<QueuedMessage>>, AtomicI64, AtomicBool) {
    (
        Mutex::new(VecDeque::new()),
        AtomicI64::new(0),
        AtomicBool::new(false),
    )
}

/// The entries one logical message occupies, in order. A Gemini body and its
/// bare CR are separate entries; everything else is one.
fn message_parts(data: &str, submit: Option<&ResolvedSubmit>) -> &'static [MessagePart] {
    match submit {
        Some(submit) if chan_shell::splits_submit_chord(data, submit) => {
            &[MessagePart::Body, MessagePart::Chord]
        }
        _ => &[MessagePart::Whole],
    }
}

/// Append one logical message as its ordered entries, all-or-nothing at the
/// byte and entry caps. A partial push could deliver a body whose submit chord
/// was silently dropped. `None` leaves the queue untouched.
fn push_message(
    queue: &mut VecDeque<QueuedMessage>,
    data: String,
    submit: Option<ResolvedSubmit>,
    source: QueueSource,
    prompt_id: Option<String>,
) -> Option<()> {
    if data.len() > MAX_TERMINAL_WRITE_BYTES {
        return None;
    }
    let parts = message_parts(&data, submit.as_ref());
    if queue.len() + parts.len() > WRITE_QUEUE_CAP {
        return None;
    }
    let mut text = Some(data);
    for part in parts {
        queue.push_back(QueuedMessage {
            // A chord entry carries no text; the body entry owns it.
            data: match part {
                MessagePart::Chord => String::new(),
                _ => text.take().unwrap_or_default(),
            },
            submit: submit.clone(),
            source,
            prompt_id: prompt_id.clone(),
            part: *part,
        });
    }
    Some(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchStopReason {
    End,
    RichPrompt,
    NoSubmit,
    SplitWrite,
    UnbatchableAgent,
    Override,
    DifferentSubmit,
    ByteCeiling,
}

impl BatchStopReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::End => "end",
            Self::RichPrompt => "rich_prompt",
            Self::NoSubmit => "no_submit",
            Self::SplitWrite => "split_write",
            Self::UnbatchableAgent => "unbatchable_agent",
            Self::Override => "override",
            Self::DifferentSubmit => "different_submit",
            Self::ByteCeiling => "byte_ceiling",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BatchSelection {
    count: usize,
    stop: BatchStopReason,
}

fn batch_boundary(message: &QueuedMessage) -> Option<BatchStopReason> {
    if message.source != QueueSource::CsWrite {
        return Some(BatchStopReason::RichPrompt);
    }
    if message.part != MessagePart::Whole {
        return Some(BatchStopReason::SplitWrite);
    }
    let Some(submit) = message.submit.as_ref() else {
        return Some(BatchStopReason::NoSubmit);
    };
    if submit.source == chan_shell::SubmitTemplateSource::Override {
        return Some(BatchStopReason::Override);
    }
    if !submit.is_batchable() {
        return Some(BatchStopReason::UnbatchableAgent);
    }
    None
}

/// Select the largest compatible prefix without scanning past a boundary.
/// The returned count is always at least one for a non-empty queue.
///
/// Runs under the queue mutex, so it measures a candidate batch from a running
/// content total plus [`batch_framing_overhead`] instead of re-framing the
/// payload on every step. The framing itself happens after the pop, outside
/// the lock.
fn select_batch_prefix(queue: &VecDeque<QueuedMessage>, max_bytes: usize) -> BatchSelection {
    let Some(head) = queue.front() else {
        return BatchSelection {
            count: 0,
            stop: BatchStopReason::End,
        };
    };
    if let Some(stop) = batch_boundary(head) {
        return BatchSelection { count: 1, stop };
    }

    let head_submit = head.submit.as_ref().expect("batchable head has submit");
    let mut content = framed_content_len(head);
    let mut count = 1;
    let mut stop = BatchStopReason::End;
    for message in queue.iter().skip(1) {
        if let Some(reason) = batch_boundary(message) {
            stop = reason;
            break;
        }
        if message.submit.as_ref() != Some(head_submit) {
            stop = BatchStopReason::DifferentSubmit;
            break;
        }
        let grown = content + framed_content_len(message);
        if batch_framing_overhead(count + 1) + grown > max_bytes {
            stop = BatchStopReason::ByteCeiling;
            break;
        }
        content = grown;
        count += 1;
    }

    BatchSelection { count, stop }
}

const BATCH_HEADING: &str = "# Queued terminal notifications\n\n";
const BATCH_PREAMBLE: &str = " messages, oldest first. Read the entire batch before acting. Later\nmessages may update or supersede earlier messages.\n\n";

/// Message bytes a framed batch carries before its one framing newline.
fn framed_content_len(message: &QueuedMessage) -> usize {
    message.data.trim_end_matches('\n').len()
}

/// Byte size of everything [`format_notification_batch`] adds around `count`
/// messages, so prefix selection can size a candidate without building it.
/// `batch_framing_overhead_matches_the_formatter` pins it against the formatter.
fn batch_framing_overhead(count: usize) -> usize {
    let total_digits = decimal_digits(count);
    let mut overhead = BATCH_HEADING.len() + total_digits + BATCH_PREAMBLE.len();
    for number in 1..=count {
        // "--- notification N/C ---\n", the message, "\n",
        // "--- end notification N/C ---\n", and a blank line between entries.
        overhead += 23 + decimal_digits(number) + total_digits;
        overhead += 1;
        overhead += 27 + decimal_digits(number) + total_digits;
        if number != count {
            overhead += 1;
        }
    }
    overhead
}

fn decimal_digits(n: usize) -> usize {
    let mut digits = 1;
    let mut rest = n / 10;
    while rest > 0 {
        digits += 1;
        rest /= 10;
    }
    digits
}

/// Frame logical notifications in chronological order. Each body is trimmed
/// and followed by exactly one framing newline, matching singleton submit-body
/// normalization.
fn format_notification_batch(messages: &[&QueuedMessage]) -> String {
    let count = messages.len();
    let mut out = String::with_capacity(
        batch_framing_overhead(count)
            + messages
                .iter()
                .copied()
                .map(framed_content_len)
                .sum::<usize>(),
    );
    out.push_str(BATCH_HEADING);
    out.push_str(&count.to_string());
    out.push_str(BATCH_PREAMBLE);
    for (index, message) in messages.iter().enumerate() {
        let number = index + 1;
        out.push_str(&format!("--- notification {number}/{count} ---\n"));
        out.push_str(message.data.trim_end_matches('\n'));
        out.push('\n');
        out.push_str(&format!("--- end notification {number}/{count} ---\n"));
        if number != count {
            out.push('\n');
        }
    }
    out
}

fn pop_batch(
    queue: &mut VecDeque<QueuedMessage>,
    max_bytes: usize,
) -> (Vec<QueuedMessage>, BatchStopReason) {
    let selection = select_batch_prefix(queue, max_bytes);
    let mut messages = Vec::with_capacity(selection.count);
    for _ in 0..selection.count {
        if let Some(message) = queue.pop_front() {
            messages.push(message);
        }
    }
    (messages, selection.stop)
}

/// Where focus epochs come from: each word that a session is focused takes
/// the next one. One counter for the process, so an epoch taken from a
/// session never matches on the session a restart put in its place.
static FOCUS_EPOCHS: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
struct SessionOutput {
    ring: RingBuffer,
    status: ProgramStatus,
    program: TerminalProgram,
    program_tx: watch::Sender<ProgramReading>,
    program_dirty: bool,
    program_ended: bool,
    replies: program_status_query::ReplySlots,
}

impl SessionOutput {
    fn new(ring: RingBuffer, program_status: bool) -> Self {
        let mut status = ProgramStatus::default();
        status.set_enabled(program_status);
        Self {
            ring,
            status,
            program: TerminalProgram::default(),
            program_tx: watch::channel(ProgramReading::default()).0,
            program_dirty: true,
            program_ended: false,
            replies: program_status_query::ReplySlots::default(),
        }
    }
}

#[derive(Debug)]
struct RequestedSize {
    size: PtySize,
    client_sized: bool,
}

#[derive(Debug)]
struct Session {
    id: String,
    live_metadata: Mutex<LiveTerminalMetadata>,
    /// Immutable values injected into this PTY incarnation. Live metadata
    /// edits never mutate these fields or the running shell environment.
    spawn_name: Option<String>,
    spawn_group: Option<String>,
    /// The window this session currently belongs to (the `?w=` label). Interior
    /// mutable because a reattach REBINDS it to the attaching window: a
    /// cross-window terminal move re-homes the session, so a later
    /// `close_for_window(source)` reaps only sessions STILL bound to the source
    /// Read via [`Session::window_id`].
    window_id: Mutex<Option<String>>,
    /// The SPA layout coordinates -- pane id + side + tab id -- this session was last
    /// attached under, reported by the browser on each (re)attach. Interior
    /// mutable and best-effort: they re-bind on split/move and stay `None` for
    /// a session that never attached from a browser (e.g. `cs terminal new`).
    /// Read via [`Session::pane_id`] / [`Session::side`] / [`Session::tab_id`]
    /// for `cs term list`.
    pane_id: Mutex<Option<String>>,
    side: Mutex<Option<PaneSide>>,
    tab_id: Mutex<Option<String>>,
    /// Per-PTY-life epoch stamped at spawn (see [`Registry::generation_counter`]).
    /// A restart mints a new session under the same id with this bumped and the
    /// ring/`seq` reset, so a client compares it before trusting a `since` cursor.
    /// A restore that may end behind the previous process bumps it too, and
    /// keeps the old one in [`Session::lossy_restore`].
    generation: u64,
    /// Set when this session was restored from a source that may end behind
    /// the process that parked it, so that process's client cursors past the
    /// restored `seq` name bytes this process never had.
    #[cfg(target_os = "linux")]
    lossy_restore: Option<LossyRestore>,
    workspace_root: PathBuf,
    spawn_opts: CreateOptions,
    /// The argv an exec session runs, kept beside `spawn_opts` (whose
    /// `command` is `None` for it) so a restart re-execs the same program.
    exec_argv: Option<Vec<OsString>>,
    /// Set on a tmux pane session, which has no PTY; see [`TmuxPaneRef`].
    tmux_pane: Option<TmuxPaneRef>,
    /// What tmux calls this session's pane, before the registry settled it
    /// into a unique tab name; `None` for a session that is no tmux pane.
    tmux_name: Mutex<Option<String>>,
    /// The control window minted for this session's tmux connection, while
    /// the session sits in it; see `Registry::open_tmux_control_window`.
    tmux_control_window: Mutex<Option<String>>,
    child_pid: Option<u32>,
    #[cfg(target_os = "linux")]
    child_start_time: Option<u64>,
    #[cfg(unix)]
    master_fd: Option<OwnedFd>,
    command_tx: CommandSink,
    output_tx: broadcast::Sender<SessionEvent>,
    lifecycle_tx: watch::Sender<Option<SessionLifecycle>>,
    pacing: Arc<Pacing>,
    output: Mutex<SessionOutput>,
    program_refresh: OnceLock<Arc<Notify>>,
    last_activity: AtomicI64,
    /// Wall-clock millis of the most recent VISIBLE output (the agent
    /// rendering / generating), distinct from `last_activity` (which bumps on
    /// input and on every output byte). The `cs terminal write` queue drains
    /// only when this has been quiet for `WRITE_QUEUE_QUIET_MS` (the agent is
    /// idle). Escape-only output does not move it; see [`VisibleScan`].
    last_output_at: AtomicI64,
    /// Escape-sequence position carried across PTY reads for the visible-byte
    /// count behind `last_output_at` and the tab activity dot.
    visible_scan: Mutex<VisibleScan>,
    /// The tmux control-mode gate: the marker policy, the consent question
    /// and the connection's framing, fed every PTY byte before the ring
    /// sees it. Taken alone or after the registry's sessions lock, never
    /// while the output lock is held.
    tmux: Mutex<tmux_gate::TmuxGate>,
    /// The foreground job that entered control mode can exit while its
    /// parent shell and PTY remain alive. Accessed under the tmux gate lock.
    #[cfg(unix)]
    tmux_foreground_group: std::sync::atomic::AtomicU32,
    /// Work the gate's connection asked the registry for, performed by the
    /// drainer off the gate lock.
    tmux_work: Mutex<VecDeque<tmux_connection::TmuxWork>>,
    /// The foreground a test declares in place of the PTY's.
    #[cfg(test)]
    tmux_foreground: Mutex<Option<tmux_gate::Foreground>>,
    /// FIFO of pending logical messages for this session -- `cs terminal
    /// write` pokes and Rich Prompt messages share it -- drained when the
    /// agent is idle. Bounded at `WRITE_QUEUE_CAP` entries; dropped on session
    /// recycle (the session, and this queue with it, is replaced on
    /// restart/close -- attached clients get Closed/Exit and re-sync their
    /// queue depth from the next attach's session frame).
    write_queue: Mutex<VecDeque<QueuedMessage>>,
    /// Millis of the drainer's last delivery (0 when nothing is pending), to
    /// time the await-generation-start window after a deliver.
    last_deliver_at: AtomicI64,
    /// True between a delivery and the agent's generation-START (or the cap),
    /// so the next queued message does not fire into the same compose.
    awaiting_gen: AtomicBool,
    attach_count: AtomicUsize,
    /// Unix seconds when `attach_count` last fell to 0 (every client detached).
    /// Seeded at spawn. The orphan-grace pruner times a detached session from
    /// THIS, not `last_activity` -- a busy detached session (htop, a `for` loop)
    /// keeps `last_activity` fresh forever, so a grace timed off output would
    /// never expire and the session would hold its PTY fds. Meaningless while
    /// `attach_count > 0`.
    detached_at: AtomicI64,
    winsize: Mutex<PtySize>,
    /// The size last asked of the PTY: its spawn or adoption size, then each
    /// resize as it is queued on the controller, which applies it later
    /// (`winsize`). A fit compares against this and queues under its lock,
    /// so of two fits the later one's size is the size the PTY ends at. The
    /// same lock prevents a hidden first-size request replacing a client size.
    requested_size: Mutex<RequestedSize>,
    /// The epoch of the client word this session is focused by, or 0 while
    /// no client holds it focused.
    focus_epoch: AtomicU64,
    bytes_since_focus: AtomicU64,
    in_alt_screen: AtomicBool,
    /// The screen switch, private-mode CSI or full reset the output so far
    /// left open, which the next read may finish. One parse state serves
    /// the screen tracker and the mode tracker, which read the same bytes.
    output_tail: Mutex<OpenSequence>,
    /// The [`TRACKED_PRIVATE_MODES`] the live program currently has ON, scanned
    /// from PTY output by [`Session::update_screen_and_modes`] and re-asserted
    /// on reattach (see [`Session::attach`]) so a fresh client whose terminal
    /// came up at defaults regains the program's key/mouse modes.
    private_modes: Mutex<BTreeSet<u16>>,
    /// Millis of the most recent unanswered [`DSR_CURSOR_QUERY`] seen in PTY
    /// output, or 0 when none is pending. Armed by
    /// [`Session::note_dsr_query`], consumed by
    /// [`Session::take_due_dsr_answer`] on a controller tick.
    dsr_query_at: AtomicI64,
    /// Millis of the last cursor-position report an attached client forwarded
    /// INTO the PTY. Compared against `dsr_query_at` so the library only
    /// answers a query nobody else did.
    reply_forwarded_at: AtomicI64,
    /// Carry for a [`DSR_CURSOR_QUERY`] split across PTY reads.
    dsr_tail: Mutex<Vec<u8>>,
    /// This session's broadcast toggle, synced from the SPA via the
    /// `set-broadcast` WS frame on toggle and on (re)connect. Gates the
    /// cross-window input fan (see `broadcast_input_cross_window`) and is
    /// surfaced in the roster so other windows can render the broadcast
    /// state of members they do not host.
    broadcast: AtomicBool,
    closed: AtomicBool,
    /// The systemd fd-store reservation this session's PTY master is parked
    /// under, when continuous parking is enabled. Taken exactly once by
    /// [`Session::unpark_fdstore`] on the first close/exit path to reach it,
    /// so store removal is idempotent across converging paths. Lock order: a
    /// registry sessions lock may be held while this is READ (manifest
    /// snapshot); never invoke the parker while holding this lock.
    #[cfg(target_os = "linux")]
    fdstore_parked: Mutex<Option<ParkedFd>>,
    /// Tracks reader completion for exit, and on Linux for a restart seal.
    reader_stop: ReaderStop,
    /// The registry's stop descriptor, which this session's reader polls.
    #[cfg(target_os = "linux")]
    reader_wake: Arc<ReaderWake>,
    /// The PTY's exit state, set once its child process exits (the same value
    /// broadcast as [`SessionEvent::Exit`]). `None` while the process runs.
    /// Stored -- not only broadcast -- so a poller (the desktop's control-script
    /// scrape) can see the script died without subscribing to the event
    /// stream. Retained on the still-mapped session after a natural exit.
    exit: Mutex<Option<TerminalExit>>,
    /// Whether the child process ended once the controller stopped; waited on
    /// by `cs terminal close` so its acknowledgement means the process is gone.
    ended: ChildEnded,
}

impl Session {
    fn live_metadata(&self) -> LiveTerminalMetadata {
        self.live_metadata
            .lock()
            .expect("terminal live metadata poisoned")
            .clone()
    }

    fn spawn(
        id: String,
        spawn_config: SessionSpawnConfig,
        opts: CreateOptions,
        program: SpawnProgram,
        generation: u64,
        registry_last_exit: Arc<Mutex<Option<TerminalExit>>>,
        // Only a Linux reader polls the registry's stop descriptor.
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] reader_wake: Arc<ReaderWake>,
    ) -> anyhow::Result<Arc<Self>> {
        let SessionSpawnConfig { config, library_id } = spawn_config;
        #[cfg(test)]
        if opts.env.contains_key("CHAN_TEST_FAIL_TERMINAL_SPAWN") {
            anyhow::bail!("injected terminal spawn failure");
        }
        let pty_system = native_pty_system();
        let pair = openpty_absorbing_transient_refusal(&*pty_system, opts.size)?;
        // Resolve the shell for this spawn: the profile the caller asked for,
        // else the configured default, else `None` -- which keeps the built-in
        // resolution, so a client that never names a profile gets the default
        // shell. An exec program runs no shell, but the Windows PATH layering
        // below still reads the profile's PATH needs, so it is resolved for
        // both arms.
        //
        // Both halves are already cached (discovery in a `OnceLock`, the user's
        // declarations in the loaded config), so this is a merge of two small
        // vectors on the spawn path, never I/O.
        let effective = shell_profiles::effective_profiles(
            shell_profiles::shell_profiles(),
            &config.terminal.profiles,
        );
        let requested = opts.profile.as_deref().and_then(|id| {
            let found = effective.iter().find(|profile| profile.id == id);
            if found.is_none() {
                // A profile can vanish between the picker listing it and the
                // spawn (config edited, shell uninstalled). Falling back beats
                // failing to open a terminal.
                tracing::warn!(
                    id,
                    "requested terminal profile not found; using the default shell"
                );
            }
            found
        });
        let profile = requested.or_else(|| {
            shell_profiles::resolve_default(&effective, config.terminal.default_profile.as_deref())
        });
        let (announce, exec_argv) = match program {
            SpawnProgram::Shell { announce } => (announce, None),
            SpawnProgram::Exec(argv) => (false, Some(argv)),
        };
        let mut cmd = match &exec_argv {
            // An exec program is the whole argv: no shell, so the profile only
            // informs the environment, never the command.
            Some(argv) => portable_pty::CommandBuilder::from_argv(argv.clone()),
            None => command_builder(profile, opts.command.as_deref()),
        };
        let cwd = opts.cwd.unwrap_or_else(|| config.workspace_root.clone());
        cmd.cwd(&cwd);
        // chan's fixed spawn environment comes first and the caller's entries
        // after it, so an explicit value wins over every default here. Three
        // steps run after the caller's entries: the Windows PATH layering,
        // which prepends to a caller's `PATH`; the locale default, which
        // replaces a locale naming no UTF-8 codeset, a caller's included,
        // with `C.UTF-8`; and the keys chan sets for itself (`CHAN` and the
        // `CHAN_*` below).
        clear_appimage_env(&mut cmd);
        if let Some(home) = terminal_home_dir() {
            cmd.env("HOME", &home);
            #[cfg(windows)]
            cmd.env("USERPROFILE", home);
        }
        // Spawn-time TERM comes from settings. The value lives in
        // `TerminalConfig::default_term`; the SPA can
        // override the default via the Settings panel, and the change
        // takes effect on newly-spawned terminals (existing PTYs keep
        // whatever TERM they were started with).
        cmd.env("TERM", config.terminal.default_term.as_str());
        // chan forces colour unless the caller declines it with a
        // `NO_COLOR` of any value or with `TERM=dumb`. Then chan sets none of
        // the four forcing keys and keeps `NO_COLOR`, and the forcing keys
        // the server inherited pass through as any inherited key does: a
        // caller who wants one gone sets it empty.
        let colour_declined = env_value(&opts.env, "NO_COLOR", ENV_KEYS_IGNORE_CASE).is_some()
            || env_value(&opts.env, "TERM", ENV_KEYS_IGNORE_CASE)
                .is_some_and(|term| term == "dumb");
        if !colour_declined {
            for (key, value) in [
                ("COLORTERM", "truecolor"),
                ("CLICOLOR", "1"),
                ("CLICOLOR_FORCE", "1"),
                ("FORCE_COLOR", "3"),
            ] {
                cmd.env(key, value);
            }
            cmd.env_remove("NO_COLOR");
        }
        // What the server process inherited decides neither CI detection nor
        // systemd supervision for the child.
        cmd.env_remove("CI");
        cmd.env_remove("CODEX_CI");
        chan_systemd::scrub_child_supervision_env(|key| cmd.env_remove(key));
        for (key, value) in &opts.env {
            cmd.env(key, value);
        }
        // Windows: prepend the chan bin dir (`%LOCALAPPDATA%\chan\bin`) so
        // the `chan` / `cs` shims resolve in whichever shell the resolver
        // picks (CHAN_SHELL, then pwsh, powershell, cmd; see platform.rs).
        // The shim dir is only ever added to the HKCU PATH
        // registry by `cs_install::ensure_on_user_path`, which never reaches
        // this already-running process's inherited env -- so prepend it here,
        // independent of registry propagation. Must match `cs_install`'s
        // `shim_bin_dir` (`dirs::data_local_dir().join("chan").join("bin")`).
        // Layered over any per-session PATH override, then the inherited PATH.
        #[cfg(windows)]
        {
            let mut prepend: Vec<PathBuf> = Vec::new();
            // The profile's own PATH needs, ahead of the chan bin dir. Git
            // BASH is why this exists: without `<root>\usr\bin` and
            // `<root>\mingw64\bin` the login shell has no coreutils, so even
            // the `cs` shim we add below would run in a shell with no `ls`.
            if let Some(profile) = profile {
                prepend.extend(profile.path_prepend.iter().cloned());
            }
            if let Some(local) = dirs::data_local_dir() {
                prepend.push(local.join("chan").join("bin"));
            }
            if !prepend.is_empty() {
                let inherited = env_value(&opts.env, "PATH", ENV_KEYS_IGNORE_CASE)
                    .cloned()
                    .or_else(|| std::env::var("PATH").ok())
                    .unwrap_or_default();
                prepend.extend(std::env::split_paths(&inherited));
                if let Ok(joined) = std::env::join_paths(prepend) {
                    cmd.env("PATH", joined);
                }
            }
        }
        // GUI-launched servers (notably chan-desktop on macOS) frequently
        // inherit an empty locale, so `less` and `vim` fall back to the
        // POSIX/C codeset and render multibyte UTF-8 (e.g. an em dash) as raw
        // bytes. Provide a language-neutral UTF-8 default when nothing already
        // selects one, and drop any non-UTF-8 LC_ALL/LC_CTYPE so the LANG
        // default actually controls the codeset (the user's shell profile can
        // still re-export LANG). C.UTF-8 is present on macOS, every musl Linux
        // build, and glibc >= 2.35 / Debian / Ubuntu / RHEL 8+.
        if !locale_selects_utf8(&opts.env) {
            cmd.env("LANG", "C.UTF-8");
            cmd.env_remove("LC_ALL");
            cmd.env_remove("LC_CTYPE");
        }
        let mut chan_env = ChanSpawnEnv::default();
        chan_env.set("CHAN", "1");
        chan_env.set("CHAN_SESSION_ID", &id);
        // Every chan terminal view is Ghostty, so the value is fixed; it stays
        // in the environment for programs and scripts that read it.
        chan_env.set("CHAN_TERMINAL", "ghostty");
        if opts.mcp_env {
            if let Some(socket_path) = config.mcp_socket_path.as_deref() {
                for (key, value) in mcp_env(socket_path).into_iter().flatten() {
                    chan_env.set(key, value);
                }
            }
        }
        let spawn_name = opts.tab_name.clone();
        if let Some(tab_name) = spawn_name.as_deref() {
            chan_env.set("CHAN_TAB_NAME", tab_name);
        }
        // Every terminal has a well-defined group, so $CHAN_TAB_GROUP is
        // always set (default when unset) -- an agent can read it
        // unconditionally to learn its broadcast group.
        let spawn_group = opts
            .tab_group
            .clone()
            .unwrap_or_else(|| DEFAULT_TERMINAL_GROUP.to_string());
        chan_env.set("CHAN_TAB_GROUP", spawn_group.as_str());
        let window_id = opts.window_id.clone();
        if let Some(window_id) = window_id.as_deref() {
            chan_env.set("CHAN_WINDOW_ID", window_id);
        }
        config.control_socket.add_to_spawn_env(&mut chan_env);
        if let Some(library_id) = library_id {
            chan_env.set("CHAN_LIBRARY_ID", library_id);
        }
        // Served-workspace identity for the terminal and any agents it spawns.
        // No user-managed workspace name exists; the label derives from the root
        // path basename, matching how the UI labels a workspace.
        let workspace_path = config.workspace_root.to_string_lossy();
        chan_env.set("CHAN_WORKSPACE_PATH", workspace_path.as_ref());
        let workspace_name = config
            .workspace_root
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| workspace_path.into_owned());
        chan_env.set("CHAN_WORKSPACE_NAME", workspace_name);
        chan_env.apply(&mut cmd);

        let mut child = pair.slave.spawn_command(cmd)?;
        let child_pid = child.process_id();
        // The owning child has not reached a controller that can reap it.
        #[cfg(target_os = "linux")]
        let child_start_time = capture_child_start_time(child.as_ref(), process_start_time);
        #[cfg(unix)]
        let master_fd = pair
            .master
            .as_raw_fd()
            .and_then(|fd| clone_master_fd(fd).ok());
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;
        let (command_tx, command_rx) = std::sync::mpsc::channel::<PtyCommand>();
        let (output_tx, _) = broadcast::channel::<SessionEvent>(BROADCAST_CAP);
        let (write_queue, last_deliver_at, awaiting_gen) = fresh_queue_state();
        let session = Arc::new(Self {
            id,
            live_metadata: Mutex::new(LiveTerminalMetadata {
                name: spawn_name.clone(),
                group: spawn_group.clone(),
            }),
            spawn_name,
            spawn_group: Some(spawn_group),
            window_id: Mutex::new(window_id),
            pane_id: Mutex::new(None),
            side: Mutex::new(None),
            tab_id: Mutex::new(None),
            generation,
            workspace_root: config.workspace_root.clone(),
            #[cfg(unix)]
            master_fd,
            spawn_opts: CreateOptions {
                size: opts.size,
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: opts.mcp_env,
                cwd: Some(cwd),
                command: opts.command,
                env: opts.env,
                // Retained so a restart reproduces the same shell rather than
                // silently reverting the tab to the default profile.
                profile: opts.profile,
            },
            exec_argv,
            tmux_pane: None,
            tmux_name: Mutex::new(None),
            tmux_control_window: Mutex::new(None),
            child_pid,
            #[cfg(target_os = "linux")]
            child_start_time,
            command_tx: CommandSink::Pty(command_tx),
            output_tx,
            lifecycle_tx: watch::channel(None).0,
            pacing: Pacing::new(config.terminal.ring_bytes, 0),
            output: Mutex::new(SessionOutput::new(
                RingBuffer::new(config.terminal.ring_bytes),
                config.terminal.program_status,
            )),
            program_refresh: OnceLock::new(),
            last_activity: AtomicI64::new(now_unix_secs() as i64),
            // Seed output-idle at spawn time so a brand-new session is not
            // treated as instantly idle before it has rendered anything.
            last_output_at: AtomicI64::new(now_unix_millis()),
            visible_scan: Mutex::new(VisibleScan::default()),
            tmux: Mutex::new(tmux_gate::TmuxGate::new(
                config.terminal.tmux.clone(),
                config.terminal.scrollback_mb,
            )),
            #[cfg(unix)]
            tmux_foreground_group: std::sync::atomic::AtomicU32::new(0),
            tmux_work: Mutex::new(VecDeque::new()),
            #[cfg(test)]
            tmux_foreground: Mutex::new(None),
            write_queue,
            last_deliver_at,
            awaiting_gen,
            attach_count: AtomicUsize::new(0),
            detached_at: AtomicI64::new(now_unix_secs() as i64),
            winsize: Mutex::new(opts.size),
            requested_size: Mutex::new(RequestedSize {
                size: opts.size,
                client_sized: false,
            }),
            focus_epoch: AtomicU64::new(0),
            bytes_since_focus: AtomicU64::new(0),
            in_alt_screen: AtomicBool::new(false),
            output_tail: Mutex::new(OpenSequence::None),
            private_modes: Mutex::new(BTreeSet::new()),
            dsr_query_at: AtomicI64::new(0),
            reply_forwarded_at: AtomicI64::new(0),
            dsr_tail: Mutex::new(Vec::new()),
            broadcast: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            #[cfg(target_os = "linux")]
            fdstore_parked: Mutex::new(None),
            #[cfg(target_os = "linux")]
            lossy_restore: None,
            reader_stop: ReaderStop::default(),
            #[cfg(target_os = "linux")]
            reader_wake,
            exit: Mutex::new(None),
            ended: ChildEnded::default(),
        });

        session.seed_program();

        // A single-purpose / devserver CONTROL tenant echoes a banner naming
        // the command it is about to run, so the user sees the launch command
        // before its output. Recorded into the replay ring HERE -- after the
        // session exists but BEFORE the reader thread starts -- so the banner is
        // the first ring bytes (precedes the child's output) and survives
        // scrollback replay on reload. Display-only: the executed command
        // (`command_builder` above) is untouched; this never wraps or re-quotes
        // it.
        if announce {
            if let Some(command) = session.spawn_opts.command.as_deref() {
                session.record_output(format!("{command}\r\n").as_bytes());
            }
        }

        {
            let session = session.clone();
            let running = ReaderRunning::start(&session);
            let registry_last_exit = registry_last_exit.clone();
            std::thread::Builder::new()
                .name("chan-terminal-reader".into())
                .spawn(move || {
                    session.read_output(reader.as_mut(), running, false, &registry_last_exit);
                })?;
        }

        {
            let session = session.clone();
            std::thread::Builder::new()
                .name("chan-terminal-controller".into())
                .spawn(move || {
                    let _ended = ChildEndedOnReturn(session.clone(), registry_last_exit.clone());
                    let mut status_replies = program_status_query::ReplyWriter::default();
                    loop {
                        while let Ok(cmd) = command_rx.try_recv() {
                            match cmd {
                                PtyCommand::ProgramStatusReply(reply) => {
                                    if let Err(e) = session.write_status_reply(
                                        reply,
                                        &mut status_replies,
                                        writer.as_mut(),
                                        |_| {
                                            program_status_query::master_echoes_query(
                                                pair.master.as_ref(),
                                            )
                                        },
                                    ) {
                                        session.broadcast(SessionEvent::Error(format!(
                                            "terminal status reply failed: {e}"
                                        )));
                                        terminate_child(child.as_mut());
                                        return;
                                    }
                                }
                                PtyCommand::Input(data) => {
                                    if let Err(e) = write_input_parts(
                                        writer.as_mut(),
                                        &[data],
                                        Duration::ZERO,
                                        std::thread::sleep,
                                    ) {
                                        session.broadcast(SessionEvent::Error(format!(
                                            "terminal write failed: {e}"
                                        )));
                                        terminate_child(child.as_mut());
                                        return;
                                    }
                                }
                                PtyCommand::InputSequence { parts, gap } => {
                                    if let Err(e) = write_input_parts(
                                        writer.as_mut(),
                                        &parts,
                                        gap,
                                        std::thread::sleep,
                                    ) {
                                        session.broadcast(SessionEvent::Error(format!(
                                            "terminal write failed: {e}"
                                        )));
                                        terminate_child(child.as_mut());
                                        return;
                                    }
                                }
                                PtyCommand::Resize(size) => {
                                    if let Err(e) = pair.master.resize(size) {
                                        session.broadcast(SessionEvent::Error(format!(
                                            "terminal resize failed: {e}"
                                        )));
                                    } else {
                                        *session
                                            .winsize
                                            .lock()
                                            .expect("terminal winsize poisoned") = size;
                                        session.broadcast(SessionEvent::Resize(size));
                                    }
                                }
                                PtyCommand::Redraw => {
                                    let size =
                                        *session.winsize.lock().expect("terminal winsize poisoned");
                                    let result = force_redraw_with_wobble(
                                        size,
                                        REDRAW_WOBBLE_DELAY,
                                        |size| pair.master.resize(size),
                                    );
                                    if let Err(e) = result {
                                        session.broadcast(SessionEvent::Error(format!(
                                            "terminal redraw resize failed: {e}"
                                        )));
                                    } else {
                                        session.broadcast(SessionEvent::Resize(size));
                                    }
                                }
                                PtyCommand::Kill => {
                                    terminate_child(child.as_mut());
                                    return;
                                }
                            }
                        }

                        // The controller owns the writer, so the DSR fallback rides
                        // its existing 25 ms tick rather than contending for it.
                        if let Some(answer) = session.take_due_dsr_answer() {
                            if let Err(e) = write_input_parts(
                                writer.as_mut(),
                                &[answer.to_vec()],
                                Duration::ZERO,
                                std::thread::sleep,
                            ) {
                                session.broadcast(SessionEvent::Error(format!(
                                    "terminal cursor-report answer failed: {e}"
                                )));
                            }
                        }

                        match child.try_wait() {
                            Ok(Some(status)) => {
                                let exit = TerminalExit::from_status(&status);
                                session.record_terminal_exit(exit, &registry_last_exit);
                                return;
                            }
                            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                            Err(e) => {
                                session.unpark_fdstore();
                                session.broadcast(SessionEvent::Error(format!(
                                    "terminal wait failed: {e}"
                                )));
                                return;
                            }
                        }
                    }
                })?;
        }

        Ok(session)
    }

    /// A manifest carrying `generation` for this session was committed. A
    /// restore that may end behind its previous process keeps the stop mark
    /// on its ring file while only the previous generation is durable, so a
    /// process that dies before this commit leaves the next restore lossy
    /// too; once this process's generation is durable, a next restore from
    /// the file can be exact.
    #[cfg(target_os = "linux")]
    fn fdstore_manifest_committed(&self, generation: u64) {
        if self.lossy_restore.is_some() && generation == self.generation {
            self.output
                .lock()
                .expect("terminal ring poisoned")
                .ring
                .clear_stop_mark();
        }
    }

    /// An entry for callers that have only this session's configured root. That root is compared as given; a root spelled through a symlink uses the spawn cwd.
    #[cfg(target_os = "linux")]
    fn fdstore_manifest_entry(&self, tenant_prefix: &str) -> Option<FdStoreManifestEntry> {
        self.fdstore_manifest_entry_in_root(tenant_prefix, &self.workspace_root, false)
    }

    /// Describe a parked session using the kernel's cwd when it lies under
    /// `root`, otherwise its spawn cwd. The comparison reads no root path;
    /// the entry also carries a bounded replay tail and no duplicated fd.
    #[cfg(target_os = "linux")]
    fn fdstore_manifest_entry_in_root(
        &self,
        tenant_prefix: &str,
        root: &std::path::Path,
        seal: bool,
    ) -> Option<FdStoreManifestEntry> {
        if self.closed.load(Ordering::Relaxed) {
            return None;
        }
        // A tmux pane session is never parked, so it has no entry here.
        let (fd_name, ring_fd_name) = {
            let parked = self
                .fdstore_parked
                .lock()
                .expect("terminal fdstore parked poisoned");
            let parked = parked.as_ref()?;
            (parked.name.clone(), parked.ring_name.clone())
        };
        let size = *self.winsize.lock().expect("terminal winsize poisoned");
        let private_modes = self
            .private_modes
            .lock()
            .expect("terminal private modes poisoned")
            .iter()
            .copied()
            .collect();
        let live_metadata = self.live_metadata();
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::ManifestBeforeReplayTail);
        // The PTY reader keeps running while the manifest is rewritten, and a
        // next process without the ring file rebuilds the ring as this tail
        // ending at this `seq`, so both come from one snapshot under the ring
        // lock, the lock `record_output` pushes under.
        let (seq, replay, program_status) = self.fdstore_replay_tail(seal);
        let meta = FdStoreSessionMeta {
            tenant_prefix: tenant_prefix.to_string(),
            session_id: self.id.clone(),
            tab_name: live_metadata.name,
            tab_group: Some(live_metadata.group),
            spawn_name: self.spawn_name.clone(),
            spawn_group: self.spawn_group.clone(),
            window_id: self.window_id(),
            pane_id: self.pane_id(),
            side: self.side(),
            tab_id: self.tab_id(),
            cwd: self
                .fdstore_manifest_cwd(root)
                .or_else(|| self.spawn_opts.cwd.clone()),
            command: self.spawn_opts.command.clone(),
            env: self.spawn_opts.env.clone(),
            // Exported so a session that survives a server restart through the
            // fd store comes back on the shell it was opened with, rather than
            // silently reverting to the default profile.
            profile: self.spawn_opts.profile.clone(),
            mcp_env: self.spawn_opts.mcp_env,
            child_pid: self.child_pid,
            size: size.into(),
            seq,
            generation: self.generation,
            alt_screen: self.in_alt_screen.load(Ordering::Relaxed),
            private_modes,
            program_status: Some(program_status),
        };
        Some(FdStoreManifestEntry {
            fd_name,
            ring_fd_name,
            meta,
            child_start_time: self.child_start_time,
            replay,
        })
    }

    /// Read the child's directory from procfs and compare path components
    /// without resolving the directory or root on their filesystem.
    #[cfg(target_os = "linux")]
    fn fdstore_manifest_cwd(&self, root: &std::path::Path) -> Option<PathBuf> {
        let cwd = process_cwd(self.child_pid?)?;
        cwd.starts_with(root).then_some(cwd)
    }

    /// Rebuild a session a previous process parked. `next_generation` mints
    /// the generation of a restore that may end behind that process.
    #[cfg(target_os = "linux")]
    fn from_imported(
        config: RegistryConfig,
        import: FdStoreSessionImport,
        registry_last_exit: Arc<Mutex<Option<TerminalExit>>>,
        reader_wake: Arc<ReaderWake>,
        next_generation: impl FnOnce() -> u64,
    ) -> anyhow::Result<Arc<Self>> {
        let FdStoreSessionImport {
            meta,
            child_identity,
            master_fd,
            ring_fd,
            replay,
            sealed_manifest,
        } = import;
        let child_pin = meta
            .child_pid
            .map(|pid| child_identity.pin(pid, current_boot_id().as_deref()))
            .transpose()
            .map_err(anyhow::Error::msg)?;
        let manifest_state = TerminalState {
            alt_screen: meta.alt_screen,
            private_modes: meta
                .private_modes
                .iter()
                .copied()
                .filter(|mode| TRACKED_PRIVATE_MODES.contains(mode))
                .collect(),
        };
        let RestoredRing {
            ring,
            state,
            behind,
            program_status_eligible,
        } = restored_ring(
            config.terminal.ring_bytes,
            &meta.session_id,
            RestoreSource {
                seq: meta.seq,
                tail: &replay,
                state: manifest_state,
                sealed: sealed_manifest,
            },
            ring_fd,
        );
        // A restore that ends where its previous process did continues that
        // process's output, so the trackers carry on the sequence its last
        // read began. One that may end behind it cannot tell what followed.
        let open_sequence = if behind {
            OpenSequence::None
        } else {
            ring.open_sequence()
        };
        let mut output = SessionOutput::new(ring, config.terminal.program_status);
        if program_status_eligible && config.terminal.program_status {
            if let Some(stored) = meta.program_status {
                output.status = ProgramStatus::restored(stored);
            }
        }
        // Clients of the previous process hold its generation, so a new one
        // tells their cursors apart from this process's.
        let (generation, lossy_restore) = if behind {
            let restored = LossyRestore {
                generation: meta.generation,
                seq: output.ring.end_seq(),
            };
            (next_generation(), Some(restored))
        } else {
            (meta.generation, None)
        };
        // The kernel holds the PTY's real size. The manifest's lags it when
        // a resize was applied after the last manifest write, and an attach
        // that compared against that record would skip a fit it needs.
        let size = imported_master_size(&master_fd).unwrap_or_else(|| meta.size.into());
        let cwd = meta
            .cwd
            .clone()
            .unwrap_or_else(|| config.workspace_root.clone());
        let reader_fd = master_fd.as_fd().try_clone_to_owned()?;
        let writer_fd = master_fd.as_fd().try_clone_to_owned()?;
        let mut reader = ImportedPtyFd(File::from(reader_fd));
        let mut writer = File::from(writer_fd);
        let (command_tx, command_rx) = std::sync::mpsc::channel::<PtyCommand>();
        let (output_tx, _) = broadcast::channel::<SessionEvent>(BROADCAST_CAP);
        let (write_queue, last_deliver_at, awaiting_gen) = fresh_queue_state();
        let session = Arc::new(Self {
            id: meta.session_id.clone(),
            live_metadata: Mutex::new(LiveTerminalMetadata {
                name: meta.tab_name.clone(),
                group: meta
                    .tab_group
                    .clone()
                    .unwrap_or_else(|| DEFAULT_TERMINAL_GROUP.to_string()),
            }),
            spawn_name: meta.spawn_name.clone(),
            spawn_group: meta.spawn_group.clone(),
            window_id: Mutex::new(meta.window_id.clone()),
            pane_id: Mutex::new(meta.pane_id.clone()),
            side: Mutex::new(meta.side),
            tab_id: Mutex::new(meta.tab_id.clone()),
            generation,
            workspace_root: config.workspace_root.clone(),
            spawn_opts: CreateOptions {
                size,
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: meta.mcp_env,
                cwd: Some(cwd),
                command: meta.command.clone(),
                env: meta.env.clone(),
                // Restored so a later restart of an fd-store-adopted session
                // reproduces its original shell. An entry without one spawned
                // the built-in default, which `None` reproduces.
                profile: meta.profile.clone(),
            },
            // The manifest carries no argv: only the systemd devserver parks
            // sessions, and exec tenants are desktop launches that never
            // reach it, so an adopted session is always a shell session.
            exec_argv: None,
            tmux_pane: None,
            tmux_name: Mutex::new(None),
            tmux_control_window: Mutex::new(None),
            child_pid: meta.child_pid,
            child_start_time: child_identity.start_time,
            master_fd: Some(master_fd),
            command_tx: CommandSink::Pty(command_tx),
            output_tx,
            lifecycle_tx: watch::channel(None).0,
            pacing: Pacing::new(config.terminal.ring_bytes, output.ring.end_seq()),
            output: Mutex::new(output),
            program_refresh: OnceLock::new(),
            last_activity: AtomicI64::new(now_unix_secs() as i64),
            last_output_at: AtomicI64::new(now_unix_millis()),
            visible_scan: Mutex::new(VisibleScan::default()),
            tmux: Mutex::new(tmux_gate::TmuxGate::new(
                config.terminal.tmux.clone(),
                config.terminal.scrollback_mb,
            )),
            #[cfg(unix)]
            tmux_foreground_group: std::sync::atomic::AtomicU32::new(0),
            tmux_work: Mutex::new(VecDeque::new()),
            #[cfg(test)]
            tmux_foreground: Mutex::new(None),
            write_queue,
            last_deliver_at,
            awaiting_gen,
            attach_count: AtomicUsize::new(0),
            detached_at: AtomicI64::new(now_unix_secs() as i64),
            winsize: Mutex::new(size),
            // A live restored PTY retains its size even when only hidden
            // pages reconnect. No saved sizing history is needed.
            requested_size: Mutex::new(RequestedSize {
                size,
                client_sized: true,
            }),
            focus_epoch: AtomicU64::new(0),
            bytes_since_focus: AtomicU64::new(0),
            in_alt_screen: AtomicBool::new(state.alt_screen),
            output_tail: Mutex::new(open_sequence),
            private_modes: Mutex::new(state.private_modes),
            dsr_query_at: AtomicI64::new(0),
            reply_forwarded_at: AtomicI64::new(0),
            dsr_tail: Mutex::new(Vec::new()),
            broadcast: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            #[cfg(target_os = "linux")]
            fdstore_parked: Mutex::new(None),
            #[cfg(target_os = "linux")]
            lossy_restore,
            reader_stop: ReaderStop::default(),
            #[cfg(target_os = "linux")]
            reader_wake,
            exit: Mutex::new(None),
            ended: ChildEnded::default(),
        });

        session.seed_program();

        {
            let session = session.clone();
            let registry_last_exit = registry_last_exit.clone();
            let running = ReaderRunning::start(&session);
            std::thread::Builder::new()
                .name("chan-terminal-fdstore-reader".into())
                .spawn(move || {
                    session.read_output(&mut reader, running, true, &registry_last_exit);
                })?;
        }

        {
            let session = session.clone();
            std::thread::Builder::new()
                .name("chan-terminal-fdstore-controller".into())
                .spawn(move || {
                    let mut status_replies = program_status_query::ReplyWriter::default();
                    loop {
                        // The pin identifies the adopted child even if a descendant
                        // keeps the slave open after that child exits.
                        let cmd = if let Some(pin) = child_pin.as_ref() {
                            if imported_child_exited_within(pin, Duration::ZERO) {
                                session.record_terminal_exit(
                                    TerminalExit::Unknown,
                                    &registry_last_exit,
                                );
                                session.ended.record(true);
                                return;
                            }
                            match command_rx.recv_timeout(Duration::from_millis(25)) {
                                Ok(cmd) => cmd,
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                            }
                        } else {
                            match command_rx.recv() {
                                Ok(cmd) => cmd,
                                Err(_) => return,
                            }
                        };
                        match cmd {
                            PtyCommand::ProgramStatusReply(reply) => {
                                if let Err(e) = session.write_status_reply(
                                    reply,
                                    &mut status_replies,
                                    &mut writer,
                                    program_status_query::fd_echoes_query,
                                ) {
                                    session.broadcast(SessionEvent::Error(format!(
                                        "terminal status reply failed: {e}"
                                    )));
                                    return;
                                }
                            }
                            PtyCommand::Input(data) => {
                                if let Err(e) = write_input_parts(
                                    &mut writer,
                                    &[data],
                                    Duration::ZERO,
                                    std::thread::sleep,
                                ) {
                                    session.broadcast(SessionEvent::Error(format!(
                                        "terminal write failed: {e}"
                                    )));
                                    return;
                                }
                            }
                            PtyCommand::InputSequence { parts, gap } => {
                                if let Err(e) =
                                    write_input_parts(&mut writer, &parts, gap, std::thread::sleep)
                                {
                                    session.broadcast(SessionEvent::Error(format!(
                                        "terminal write failed: {e}"
                                    )));
                                    return;
                                }
                            }
                            PtyCommand::Resize(size) => {
                                if let Err(e) = resize_imported_master(&writer, size) {
                                    session.broadcast(SessionEvent::Error(format!(
                                        "terminal resize failed: {e}"
                                    )));
                                } else {
                                    *session.winsize.lock().expect("terminal winsize poisoned") =
                                        size;
                                    session.broadcast(SessionEvent::Resize(size));
                                }
                            }
                            PtyCommand::Redraw => {
                                let size =
                                    *session.winsize.lock().expect("terminal winsize poisoned");
                                let result =
                                    force_redraw_with_wobble(size, REDRAW_WOBBLE_DELAY, |size| {
                                        resize_imported_master(&writer, size)
                                    });
                                if let Err(e) = result {
                                    session.broadcast(SessionEvent::Error(format!(
                                        "terminal redraw resize failed: {e}"
                                    )));
                                } else {
                                    session.broadcast(SessionEvent::Resize(size));
                                }
                            }
                            PtyCommand::Kill => {
                                let ended =
                                    child_pin.as_ref().is_some_and(terminate_imported_child);
                                session.ended.record(ended);
                                return;
                            }
                        }
                    }
                })?;
        }

        Ok(session)
    }

    fn read_output(
        &self,
        reader: &mut (impl Read + ?Sized),
        running: ReaderRunning,
        imported: bool,
        registry_last_exit: &Arc<Mutex<Option<TerminalExit>>>,
    ) {
        #[cfg(target_os = "linux")]
        let mut wait = ReaderWait::default();
        // Only a Linux reader with a master to poll knows, before it reads,
        // that the program has output for it.
        #[cfg(target_os = "linux")]
        let polled = self.master_fd.is_some();
        #[cfg(not(target_os = "linux"))]
        let polled = false;
        let mut buf = vec![0u8; PTY_READ_BYTES];
        let ended = loop {
            #[cfg(target_os = "linux")]
            if !self.reader_may_read(&mut wait) {
                break false;
            }
            // A control session carries all its tmux panes. Those panes use
            // bounded replay, so a slow view of the control terminal must not
            // hold their shared protocol stream.
            let control_mode = self
                .tmux
                .lock()
                .expect("terminal tmux gate poisoned")
                .in_control_mode();
            let read = if control_mode {
                reader.read(&mut buf)
            } else {
                self.paced_read(reader, &mut buf, polled)
            };
            match read {
                Ok(0) => break imported,
                Ok(n) => {
                    #[cfg(any(test, feature = "test-util"))]
                    fire_attach_seam(&self.id, AttachSeam::ReaderBeforeRecord);
                    self.record_output(&buf[..n]);
                }
                Err(error) => {
                    self.broadcast(SessionEvent::Error(format!(
                        "terminal read failed: {error}"
                    )));
                    break true;
                }
            }
        };
        // A controller can already own exit and be waiting for this reader.
        // Release its wait before competing for that same exit ownership.
        drop(running);
        if ended {
            self.record_terminal_exit(TerminalExit::Unknown, registry_last_exit);
        }
    }

    /// One read of the program's output under the views' credit. A reader
    /// that has not seen the PTY readable (`polled` false) and that a view
    /// would hold first blocks for the program's next byte: until the
    /// program has output pending it is not held, and a wait for credit
    /// would start the view's clock and mark the program's silence as a
    /// hold for the write queue. That byte is then admitted like any read,
    /// so a view that has used its window still holds it. Such a reader
    /// learns whether a view holds it and what it may read in one decision
    /// that never waits, so a view that uses its credit after that cannot
    /// hold it with nothing read; the read takes the credit it was given.
    fn paced_read(
        &self,
        reader: &mut (impl Read + ?Sized),
        buf: &mut [u8],
        polled: bool,
    ) -> std::io::Result<usize> {
        let on_wait = || {
            #[cfg(any(test, feature = "test-util"))]
            fire_attach_seam(&self.id, AttachSeam::ReaderWaitingForProgress);
        };
        if polled {
            let credit = self.pacing.credit(buf.len(), on_wait);
            return reader.read(&mut buf[..credit]);
        }
        let Some(credit) = self.pacing.try_credit(buf.len()) else {
            let read = reader.read(&mut buf[..1])?;
            if read > 0 {
                self.pacing.credit(read, on_wait);
            }
            return Ok(read);
        };
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::ReaderFoundNoHold);
        reader.read(&mut buf[..credit])
    }

    #[cfg(target_os = "linux")]
    fn request_reader_stop(&self) {
        self.reader_stop.request();
        self.pacing.bypass();
    }

    /// Wait until the PTY has output for the reader. False once a restart
    /// seal has asked the reader to stop and it has read what the PTY already
    /// held, or `READER_STOP_DRAIN_READS` more reads, whichever comes first.
    /// The wait polls the master beside the registry's [`ReaderWake`] with no
    /// timeout, so an idle reader sleeps until output or a stop request. A
    /// reader that cannot watch the wake (no pipe, or it has already seen the
    /// wake fire for a request that was not its own, and a descriptor that
    /// stays readable would turn the wait into a spin) looks for a request
    /// every `READER_STOP_FALLBACK_POLL` instead. Without a master fd to poll
    /// the reader blocks in its read as it always would, and the seal's wait
    /// runs out.
    #[cfg(target_os = "linux")]
    fn reader_may_read(&self, wait: &mut ReaderWait) -> bool {
        let Some(fd) = self.master_fd.as_ref() else {
            return true;
        };
        loop {
            let stopping = self.reader_stop.requested();
            if stopping && wait.drained >= READER_STOP_DRAIN_READS {
                return false;
            }
            let wake_fd = if stopping || wait.wake_seen {
                None
            } else {
                self.reader_wake.fd()
            };
            // poll(2) skips an entry with a negative fd.
            let mut poll = [
                filedescriptor::pollfd {
                    fd: fd.as_raw_fd(),
                    events: filedescriptor::POLLIN,
                    revents: 0,
                },
                filedescriptor::pollfd {
                    fd: wake_fd.unwrap_or(-1),
                    events: filedescriptor::POLLIN,
                    revents: 0,
                },
            ];
            let timeout = if stopping {
                Some(Duration::ZERO)
            } else if wake_fd.is_some() {
                None
            } else {
                Some(READER_STOP_FALLBACK_POLL)
            };
            match filedescriptor::poll(&mut poll, timeout) {
                Ok(0) if stopping => return false,
                Ok(_) if poll[0].revents == 0 => {
                    if poll[1].revents != 0 {
                        wait.wake_seen = true;
                    }
                    // A request this reader has not seen yet is picked up at
                    // the top of the loop.
                    if !self.reader_stop.requested() {
                        #[cfg(any(test, feature = "test-util"))]
                        fire_attach_seam(&self.id, AttachSeam::ReaderIdleWake);
                    }
                }
                // Readable, hung up or failed: the read reports which.
                _ => {
                    if stopping {
                        wait.drained += 1;
                    }
                    return true;
                }
            }
        }
    }

    /// The ring's end `seq` and its bounded replay tail, read under one ring
    /// lock so the tail ends exactly at that `seq`. A ring its file mirrors
    /// has no tail: the file holds the whole ring and the manifest's `seq`
    /// is only the threshold it must reach. A ring without a mirror, never
    /// made or stopped by a failed write, keeps the tail as its fallback.
    #[cfg(target_os = "linux")]
    fn fdstore_replay_tail(&self, seal: bool) -> (u64, Vec<u8>, StoredProgramStatus) {
        let (seq, chunks, status) = {
            let mut output = self.output.lock().expect("terminal output poisoned");
            if seal {
                output.status.seal();
            }
            let status = output.status.stored();
            let ring = &output.ring;
            if ring.is_mirrored() {
                return (ring.end_seq(), Vec::new(), status);
            }
            (ring.end_seq(), ring.snapshot_since(None).0, status)
        };
        let replay = chunks.concat();
        if replay.len() <= FDSTORE_REPLAY_BYTES {
            return (seq, replay, status);
        }
        (
            seq,
            replay[replay.len() - FDSTORE_REPLAY_BYTES..].to_vec(),
            status,
        )
    }

    #[cfg(any(test, feature = "test-util"))]
    fn attach(self: Arc<Self>, since: Option<u64>) -> AttachHandle {
        self.attach_resuming_with_progress(Resume::Since(since), None)
    }

    fn attach_resuming_with_progress(
        self: Arc<Self>,
        resume: Resume,
        flow: Option<OutputFlow>,
    ) -> AttachHandle {
        self.attach_count.fetch_add(1, Ordering::Relaxed);
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::AttachBeforeRingLock);
        // Subscribe, snapshot and read the cursor under the ring lock that
        // `record_output` holds across its push and broadcast. Every chunk is
        // then either in the snapshot or still to come on `rx`, never both and
        // never neither, and `seq` is exactly where the snapshot ends, so the
        // client's cursor (`seq` plus the live bytes after it) stays true.
        // The exit is read with them under the exit lock, taken first as the
        // exit owner takes it before the ring lock to finalize the status: an
        // exit not yet recorded is broadcast after this subscription, and a
        // recorded one comes with its final status.
        let (
            exit,
            rx,
            lifecycle_rx,
            progress,
            alt_screen,
            replay,
            missed_bytes,
            seq,
            mode_reassert,
            replay_screen,
            initial_program_status,
            program_status_rx,
            initial_program,
            program_rx,
        ) = {
            let exit = self.lock_exit();
            let mut output = self.output.lock().expect("terminal output poisoned");
            output.program_dirty = !output.program_ended;
            let ring = &output.ring;
            let alt_screen = self.in_alt_screen.load(Ordering::Relaxed);
            let (replay, missed_bytes) = if alt_screen && !matches!(resume, Resume::Live(_)) {
                (Vec::new(), 0)
            } else {
                match resume {
                    Resume::Since(since) => ring.snapshot_since(since),
                    Resume::Live(since) => ring.snapshot_since(Some(since)),
                    Resume::OtherLife => ring.snapshot_since(None),
                    #[cfg(target_os = "linux")]
                    Resume::PastLossyRestore { since, restored } => {
                        ring.snapshot_past(since, restored)
                    }
                }
            };
            // A client cursor the replay misses bytes for names a screen
            // that parsed bytes this replay does not hold: a live view's,
            // a cursor the ring has moved past, or a lossy-restore client's
            // cursor ahead of what the restore kept. A fresh view, dialed
            // at 0, has no such screen.
            // The session-frame `reconciles` in
            // `web/packages/workspace-app/src/terminal/attachReplay.ts` mirrors
            // this classification, including a live socket's recovery. Change
            // both predicates together when the resume rules change.
            let reconciles = missed_bytes > 0
                && match resume {
                    Resume::Live(_) => true,
                    Resume::Since(Some(since)) => since > 0,
                    #[cfg(target_os = "linux")]
                    Resume::PastLossyRestore { .. } => true,
                    _ => false,
                };
            let mode_reassert = if reconciles {
                self.private_mode_recovery_prelude(alt_screen)
            } else if matches!(resume, Resume::Live(_)) {
                Vec::new()
            } else {
                self.private_mode_prelude()
            };
            // A reconciling attach misses bytes, so its replay starts at the
            // ring's first byte; an empty ring starts where it ends.
            let replay_screen = if reconciles {
                match ring.start_screen() {
                    Some(mark) => replay_start_screen(mark, &replay),
                    None => Some(alt_screen),
                }
                .map(TerminalScreen::of)
            } else {
                None
            };
            let sent_seq = ring
                .end_seq()
                .saturating_sub(replay.iter().map(|chunk| chunk.len() as u64).sum::<u64>());
            let ((rx, lifecycle_rx), progress) = self.pacing.subscribe(sent_seq, flow, || {
                (self.output_tx.subscribe(), self.lifecycle_tx.subscribe())
            });
            let mut program_status_rx = output.status.published.subscribe();
            let initial_program_status = program_status_rx.borrow_and_update().clone();
            let mut program_rx = output.program_tx.subscribe();
            let initial_program = program_rx.borrow_and_update().clone();
            (
                exit.clone(),
                rx,
                lifecycle_rx,
                progress,
                alt_screen,
                replay,
                missed_bytes,
                ring.end_seq(),
                mode_reassert,
                replay_screen,
                initial_program_status,
                program_status_rx,
                initial_program,
                program_rx,
            )
        };
        self.request_program_refresh();
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::AttachAfterRingLock);
        let generation = self.generation;
        let (initial_tmux_consent, tmux_consent_rx) = self
            .tmux
            .lock()
            .expect("terminal tmux gate poisoned")
            .subscribe();
        let replaces_view = match resume {
            Resume::OtherLife => true,
            #[cfg(target_os = "linux")]
            Resume::PastLossyRestore { .. } => !replay.is_empty(),
            _ => false,
        };
        AttachHandle {
            id: self.id.clone(),
            session: self,
            focus_epoch: std::sync::atomic::AtomicU64::new(0),
            rx,
            lifecycle_rx,
            progress,
            initial_program_status,
            program_status_rx,
            initial_program,
            program_rx,
            initial_tmux_consent,
            tmux_consent_rx,
            replay,
            seq,
            generation,
            missed_bytes,
            alt_screen,
            exit,
            mode_reassert,
            replay_screen,
            continues_view: matches!(resume, Resume::Live(_)),
            replaces_view,
        }
    }

    fn send_input(&self, data: &[u8]) {
        self.last_activity
            .store(now_unix_secs() as i64, Ordering::Relaxed);
        if !self.accepts_tmux_input() {
            return;
        }
        // An attached frontend answering a DSR stands the library's fallback
        // down; see `take_due_dsr_answer`.
        if contains_cursor_position_report(data) {
            self.reply_forwarded_at
                .store(now_unix_millis(), Ordering::Relaxed);
        }
        self.command_tx.send(PtyCommand::Input(data.to_vec()));
    }

    fn send_input_plan(&self, parts: Vec<Vec<u8>>) {
        if !self.accepts_tmux_input() {
            return;
        }
        self.last_activity
            .store(now_unix_secs() as i64, Ordering::Relaxed);
        let command = if parts.len() == 1 {
            PtyCommand::Input(parts.into_iter().next().unwrap_or_default())
        } else {
            PtyCommand::InputSequence {
                parts,
                gap: write_queue_input_gap(),
            }
        };
        self.command_tx.send(command);
    }

    /// One drainer step for this session's logical input queue. At one safe
    /// idle opportunity, pop the maximal eligible notification prefix and
    /// deliver it as one agent turn. Boundaries and singletons retain their
    /// normal encoding. The generation-start wait applies once to the whole
    /// delivery plan.
    fn try_drain_batch(&self, now_ms: i64) {
        if self
            .write_queue
            .lock()
            .expect("terminal write queue poisoned")
            .is_empty()
        {
            // Nothing pending: clear the post-deliver await state so the next
            // enqueue starts clean.
            self.last_deliver_at.store(0, Ordering::Relaxed);
            self.awaiting_gen.store(false, Ordering::Relaxed);
            return;
        }
        // A program blocked behind a view prints nothing, so neither the
        // generation gate below nor the quiet period can read its silence.
        let Some(credit_wait_ended_at) = self.pacing.credit_wait_ended_at() else {
            return;
        };
        let last_output = self.last_output_at.load(Ordering::Relaxed);
        // After a deliver, hold the next message until the agent's generation
        // has STARTED (output advanced past the delivery) or the cap elapses
        // (the message did not trigger generation), so two messages never
        // fire into one compose in the post-submit, pre-generation window.
        if self.awaiting_gen.load(Ordering::Relaxed) {
            let delivered_at = self.last_deliver_at.load(Ordering::Relaxed);
            let generation_started = last_output > delivered_at;
            let timed_out = now_ms - delivered_at >= WRITE_QUEUE_GEN_START_CAP_MS;
            if generation_started || timed_out {
                self.awaiting_gen.store(false, Ordering::Relaxed);
            } else {
                return;
            }
        }
        // Deliver only once the agent is idle (the previous turn, if any, has
        // quiesced).
        if now_ms - last_output.max(credit_wait_ended_at) < WRITE_QUEUE_QUIET_MS {
            return;
        }
        // Select and pop under the queue mutex; frame and encode outside it.
        let next = {
            let mut q = self
                .write_queue
                .lock()
                .expect("terminal write queue poisoned");
            let (messages, stop) = pop_batch(&mut q, WRITE_QUEUE_BATCH_MAX_BYTES);
            let depth = msg_depth(&q);
            (!messages.is_empty()).then_some((messages, depth, stop))
        };
        if let Some((mut messages, depth, stop)) = next {
            let count = messages.len();
            let batched = count > 1;
            let source = messages[0].source.as_str();
            let submit = messages[0].submit.clone();
            let part = messages[0].part;
            let agent = submit
                .as_ref()
                .map(|resolved| resolved.agent.name())
                .unwrap_or("none");
            let prompt_id = (!batched).then(|| messages[0].prompt_id.clone()).flatten();
            let text = if batched {
                let refs: Vec<&QueuedMessage> = messages.iter().collect();
                format_notification_batch(&refs)
            } else {
                messages.pop().expect("non-empty selected batch").data
            };
            let plan = match part {
                // A batch is always whole `cs terminal write` messages: a split
                // entry is a FIFO boundary, so `part` here is the singleton's.
                MessagePart::Whole => plan_submitted_input(text, submit.as_ref(), batched),
                MessagePart::Body => PtyInputPlan {
                    parts: vec![chan_shell::submitted_body_bytes(
                        &text,
                        submit
                            .as_ref()
                            .expect("a body entry carries its submit spec"),
                    )],
                },
                MessagePart::Chord => PtyInputPlan {
                    parts: vec![chan_shell::submit_chord_bytes(
                        submit
                            .as_ref()
                            .expect("a chord entry carries its submit spec"),
                    )],
                },
            };
            let bytes = plan.parts.iter().map(Vec::len).sum::<usize>();
            tracing::trace!(
                event = "terminal_write_drain",
                session = %self.id,
                messages = count,
                bytes,
                parts = plan.parts.len(),
                remaining = depth,
                agent,
                delivery = if batched { "batch" } else { "single" },
                source,
                boundary = stop.as_str()
            );
            self.send_input_plan(plan.parts);
            self.last_deliver_at.store(now_ms, Ordering::Relaxed);
            self.awaiting_gen.store(true, Ordering::Relaxed);
            // Only a TAIL drain completes a message; a split body leaves its
            // message pending until the chord lands one idle gate later, so it
            // emits nothing (the message depth did not change).
            if part.is_tail() {
                if let Some(id) = prompt_id {
                    self.broadcast(SessionEvent::PromptDelivered { id, depth });
                }
                self.broadcast(SessionEvent::QueueDepth(depth));
            }
        }
    }

    /// The submit agent this session's terminal runs, derived from its own
    /// spawn command and `CHAN_AGENT` spawn env -- the same
    /// `SubmitAgent::derive` rule the SPA session frame uses
    /// (`routes/terminal.rs::session_frame`). This is the server-side
    /// authority for chord selection on the write path: `None` is a shell
    /// session that never receives a chord.
    fn derived_submit_agent(&self) -> Option<SubmitAgent> {
        SubmitAgent::derive(
            self.spawn_opts.command.as_deref().unwrap_or_default(),
            self.spawn_opts.env.get("CHAN_AGENT").map(String::as_str),
        )
    }

    /// Push one `cs terminal write` message, all-or-nothing at the byte and
    /// entry caps (a partial push could deliver a body whose chord was silently
    /// dropped).
    /// Returns the message depth after the push: the poke's 1-based position
    /// among the PENDING MESSAGES, the same number the SPA badge and
    /// `cs terminal list --json` show. A Gemini poke occupies two entries and
    /// still reports position 1 on an empty queue.
    fn enqueue_cs_write(&self, data: String, submit: Option<ResolvedSubmit>) -> Option<usize> {
        self.enqueue(data, submit, QueueSource::CsWrite, None)
    }

    /// Push a Rich Prompt as one logical message, all-or-nothing at the byte
    /// and entry caps. Returns the message depth after the push, its 1-based
    /// queue position.
    fn enqueue_prompt(
        &self,
        data: String,
        submit: Option<ResolvedSubmit>,
        prompt_id: Option<String>,
    ) -> Option<usize> {
        self.enqueue(data, submit, QueueSource::RichPrompt, prompt_id)
    }

    /// Push one message from `source` and announce the new depth.
    fn enqueue(
        &self,
        data: String,
        submit: Option<ResolvedSubmit>,
        source: QueueSource,
        prompt_id: Option<String>,
    ) -> Option<usize> {
        let depth = {
            let mut q = self
                .write_queue
                .lock()
                .expect("terminal write queue poisoned");
            push_message(&mut q, data, submit, source, prompt_id)?;
            msg_depth(&q)
        };
        // Outside the QUEUE guard. The enqueue_write_matching caller does
        // hold the REGISTRY guard here, which is fine: broadcast::send is
        // sync, takes only the channel's internal lock, and nothing it
        // wakes can re-enter the registry synchronously.
        self.broadcast(SessionEvent::QueueDepth(depth));
        Some(depth)
    }

    /// Recall a still-queued Rich Prompt message: drop EVERY entry sharing
    /// `prompt_id` (a split body plus its chord) atomically under the queue
    /// lock, so the all-or-nothing invariant and the tail count stay
    /// consistent. Returns whether anything was removed; on a removal, re-emit
    /// `QueueDepth` so every attached socket re-syncs its badge.
    ///
    /// The in-flight entry is `pop_front`'ed before delivery
    /// (`try_drain_batch`), so it is NOT in `write_queue`: the retain-filter can
    /// never touch or reorder the message currently being delivered. The
    /// cancel-vs-drain race is resolved here under the lock -- if the message
    /// drained the same tick, `removed` is `false` and the caller acks that so
    /// the UI does not claim to recall a message that already hit the PTY.
    fn cancel_prompt(&self, prompt_id: &str) -> bool {
        let (removed, depth) = {
            let mut q = self
                .write_queue
                .lock()
                .expect("terminal write queue poisoned");
            let before = q.len();
            q.retain(|message| message.prompt_id.as_deref() != Some(prompt_id));
            (q.len() != before, msg_depth(&q))
        };
        if removed {
            self.broadcast(SessionEvent::QueueDepth(depth));
        }
        removed
    }

    /// The `prompt_id`s of the tail-bearing entries still queued, in FIFO
    /// order -- one id per Rich Prompt message. `cs terminal write` pokes carry
    /// no `prompt_id` and are skipped, so membership is exact (a restored
    /// pending id is in the list iff still queued).
    fn queued_prompt_ids(&self) -> Vec<String> {
        self.write_queue
            .lock()
            .expect("terminal write queue poisoned")
            .iter()
            .filter(|message| message.part.is_tail())
            .filter_map(|message| message.prompt_id.clone())
            .collect()
    }

    /// Current logical MESSAGE depth of the write queue (tail count).
    fn queue_depth(&self) -> usize {
        msg_depth(
            &self
                .write_queue
                .lock()
                .expect("terminal write queue poisoned"),
        )
    }

    /// The full replay ring, flattened, for `cs terminal scrollback`.
    /// `snapshot_since(None)` returns every chunk currently held (no
    /// `missed`, since we ask from the ring's own start), so this is the
    /// whole scrollback the ring still has, raw PTY bytes and all. Unlike
    /// `attach`, this does not special-case the alt screen: a scrollback
    /// dump wants whatever bytes the ring holds, including a live TUI draw.
    fn scrollback(&self) -> Vec<u8> {
        let (chunks, _missed) = self
            .output
            .lock()
            .expect("terminal ring poisoned")
            .ring
            .snapshot_since(None);
        chunks.concat()
    }

    fn resize(&self, size: PtySize) {
        let mut requested = self
            .requested_size
            .lock()
            .expect("terminal requested size poisoned");
        requested.client_sized = true;
        requested.size = size;
        self.command_tx.send(PtyCommand::Resize(size));
    }

    fn fit(&self, size: PtySize, only_if_unsized: bool) -> bool {
        let mut requested = self
            .requested_size
            .lock()
            .expect("terminal requested size poisoned");
        if only_if_unsized && requested.client_sized {
            return false;
        }
        requested.client_sized = true;
        if (requested.size.cols, requested.size.rows) == (size.cols, size.rows) {
            return false;
        }
        requested.size = size;
        self.command_tx.send(PtyCommand::Resize(size));
        true
    }

    fn set_focused(&self, focused: bool) -> Option<u64> {
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::FocusBeforeRingLock);
        let mut output = self.output.lock().expect("terminal output poisoned");
        if !focused {
            self.focus_epoch.store(0, Ordering::Relaxed);
            return None;
        }
        let epoch = FOCUS_EPOCHS.fetch_add(1, Ordering::Relaxed) + 1;
        self.focus_epoch.store(epoch, Ordering::Relaxed);
        output.status.mark_seen();
        self.bytes_since_focus.store(0, Ordering::Relaxed);
        self.broadcast(SessionEvent::Activity {
            bytes_since_focus: 0,
        });
        Some(epoch)
    }

    fn withdraw_focus(&self, epoch: u64) -> bool {
        let _output = self.output.lock().expect("terminal output poisoned");
        self.focus_epoch
            .compare_exchange(epoch, 0, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    fn bytes_since_focus(&self) -> u64 {
        self.bytes_since_focus.load(Ordering::Relaxed)
    }

    fn set_broadcast(&self, on: bool) {
        self.broadcast.store(on, Ordering::Relaxed);
    }

    fn request_redraw(&self) {
        self.command_tx.send(PtyCommand::Redraw);
    }

    /// Whether this session is a tmux pane, with no PTY of its own.
    fn is_tmux_pane(&self) -> bool {
        self.tmux_pane.is_some()
    }

    /// What tmux calls this session's pane; see [`RosterEntry::tmux_name`].
    fn tmux_name(&self) -> Option<String> {
        self.tmux_name
            .lock()
            .expect("terminal tmux name poisoned")
            .clone()
    }

    fn set_tmux_name(&self, name: Option<String>) {
        *self.tmux_name.lock().expect("terminal tmux name poisoned") = name;
    }

    /// A session for one pane of a tmux connection: no PTY and no threads of
    /// its own, its ring fed by the connection and its commands sent to the
    /// connection's channel. Program status is on, since a program in the
    /// pane can report it; the gate is off, so a marker printed inside the
    /// pane is pane bytes and not a nested session.
    fn for_tmux_pane(
        id: String,
        config: &RegistryConfig,
        spec: TmuxPaneSpec,
        sink: std::sync::mpsc::Sender<PaneCommand>,
        generation: u64,
    ) -> Arc<Self> {
        let (output_tx, _) = broadcast::channel(BROADCAST_CAP);
        let (write_queue, last_deliver_at, awaiting_gen) = fresh_queue_state();
        let TmuxPaneSpec {
            pane,
            name,
            group,
            window_id,
            size,
        } = spec;
        let spawn_opts = CreateOptions {
            size,
            tab_name: name.clone(),
            tab_group: Some(group.clone()),
            window_id: window_id.clone(),
            mcp_env: false,
            cwd: None,
            command: None,
            profile: None,
            env: BTreeMap::new(),
        };
        Arc::new(Session {
            id,
            live_metadata: Mutex::new(LiveTerminalMetadata {
                name: name.clone(),
                group: group.clone(),
            }),
            spawn_name: name,
            spawn_group: Some(group),
            window_id: Mutex::new(window_id),
            pane_id: Mutex::new(None),
            side: Mutex::new(None),
            tab_id: Mutex::new(None),
            generation,
            #[cfg(target_os = "linux")]
            lossy_restore: None,
            workspace_root: config.workspace_root.clone(),
            spawn_opts,
            exec_argv: None,
            tmux_pane: Some(pane),
            tmux_name: Mutex::new(None),
            tmux_control_window: Mutex::new(None),
            child_pid: None,
            #[cfg(target_os = "linux")]
            child_start_time: None,
            #[cfg(unix)]
            master_fd: None,
            command_tx: CommandSink::TmuxPane {
                pane: pane.pane,
                tx: sink,
            },
            output_tx,
            lifecycle_tx: watch::channel(None).0,
            pacing: Pacing::new(config.terminal.ring_bytes, 0),
            output: Mutex::new(SessionOutput::new(
                RingBuffer::new(config.terminal.ring_bytes),
                config.terminal.program_status,
            )),
            program_refresh: OnceLock::new(),
            last_activity: AtomicI64::new(now_unix_secs() as i64),
            last_output_at: AtomicI64::new(now_unix_millis()),
            visible_scan: Mutex::new(VisibleScan::default()),
            tmux: Mutex::new(tmux_gate::TmuxGate::new(
                TerminalTmuxConfig {
                    enabled: false,
                    trust: Vec::new(),
                },
                config.terminal.scrollback_mb,
            )),
            #[cfg(unix)]
            tmux_foreground_group: std::sync::atomic::AtomicU32::new(0),
            tmux_work: Mutex::new(VecDeque::new()),
            #[cfg(test)]
            tmux_foreground: Mutex::new(None),
            write_queue,
            last_deliver_at,
            awaiting_gen,
            attach_count: AtomicUsize::new(0),
            detached_at: AtomicI64::new(now_unix_secs() as i64),
            winsize: Mutex::new(size),
            requested_size: Mutex::new(RequestedSize {
                size,
                client_sized: false,
            }),
            focus_epoch: AtomicU64::new(0),
            bytes_since_focus: AtomicU64::new(0),
            in_alt_screen: AtomicBool::new(false),
            output_tail: Mutex::new(OpenSequence::None),
            private_modes: Mutex::new(BTreeSet::new()),
            dsr_query_at: AtomicI64::new(0),
            reply_forwarded_at: AtomicI64::new(0),
            dsr_tail: Mutex::new(Vec::new()),
            broadcast: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            #[cfg(target_os = "linux")]
            fdstore_parked: Mutex::new(None),
            reader_stop: ReaderStop::default(),
            #[cfg(target_os = "linux")]
            reader_wake: Arc::new(ReaderWake::new()),
            exit: Mutex::new(None),
            ended: ChildEnded::default(),
        })
    }

    fn cwd(&self) -> Option<PathBuf> {
        let cwd = process_cwd(self.child_pid?)?;
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::CwdBeforeRootCheck);
        // The directory this session was spawned in bounds the report beside
        // the registry root: a standalone terminal window's registry root is
        // the home directory while its spawns may start anywhere on the
        // machine, and a report that hid such a shell's directory would read
        // as a shell with no directory at all.
        let inside = path_inside_root(&cwd, &self.workspace_root)
            || self
                .spawn_opts
                .cwd
                .as_deref()
                .is_some_and(|start| path_inside_root(&cwd, start));
        inside.then_some(cwd)
    }

    fn restart_options(&self) -> CreateOptions {
        let mut opts = self.spawn_opts.clone();
        let metadata = self.live_metadata();
        opts.size = *self.winsize.lock().expect("terminal winsize poisoned");
        opts.tab_name = metadata.name;
        opts.tab_group = Some(metadata.group);
        opts.window_id = self.window_id();
        opts
    }

    fn close(&self, reason: CloseReason) {
        if self.closed.swap(true, Ordering::Relaxed) {
            return;
        }
        self.pacing.bypass();
        {
            let mut output = self.output.lock().expect("terminal output poisoned");
            output.status.clear_requests();
            output.end_program();
        }
        // After the swap guard: a DETACHED session (closed=true, still
        // parked) must keep its store entry through process exit, so a late
        // close() on it returns above without unparking.
        self.unpark_fdstore();
        self.broadcast(SessionEvent::Closed(reason));
        self.command_tx.send(PtyCommand::Kill);
    }

    /// Reserve the parked state, then store the fds and durably commit the
    /// manifest, or leave the commit to the caller as `commit` says. The
    /// reservation is made visible BEFORE the park call so the commit's host
    /// snapshot includes this session, and rolled back if the hook reports
    /// failure. Never called under a registry sessions lock.
    ///
    /// The ring file is made here rather than at spawn, because only a
    /// parked session has a store to cross a restart in: an unparked one
    /// pays nothing for it. It is seeded from the ring under the ring lock
    /// and parked with the PTY master in one call that stores both or
    /// neither. A session whose file cannot be made parks its PTY alone and
    /// restores from the manifest's tail.
    #[cfg(target_os = "linux")]
    fn park_fdstore(&self, parker: &FdStoreParker, commit: ManifestCommit) {
        if self.closed.load(Ordering::Relaxed) || self.is_fdstore_parked() {
            return;
        }
        let Some(master_fd) = self.master_fd.as_ref() else {
            return;
        };
        let name = fdstore_fd_name(&self.id, self.child_pid);
        let capacity = self
            .output
            .lock()
            .expect("terminal ring poisoned")
            .ring
            .capacity();
        let ring_file = RingFile::create(capacity)
            .inspect_err(|error| {
                tracing::warn!(
                    session = %self.id, error = %error,
                    "creating the terminal ring file failed; parking the PTY alone"
                );
            })
            .ok();
        let ring_name = ring_file
            .as_ref()
            .map(|_| fdstore_ring_fd_name(&self.id, self.child_pid));
        {
            let mut parked = self
                .fdstore_parked
                .lock()
                .expect("terminal fdstore parked poisoned");
            if parked.is_some() {
                return;
            }
            *parked = Some(ParkedFd {
                name: name.clone(),
                ring_name: ring_name.clone(),
                parker: parker.clone(),
            });
        }
        // Attached only once the reservation is ours, so a racing park that
        // lost cannot replace the winner's mirror with a file never stored.
        let ring_fd = ring_file.and_then(|file| self.start_ring_mirror(file));
        let ring_name = match ring_fd {
            Some(_) => ring_name,
            None => {
                if let Some(parked) = self
                    .fdstore_parked
                    .lock()
                    .expect("terminal fdstore parked poisoned")
                    .as_mut()
                    .filter(|parked| parked.name == name)
                {
                    parked.ring_name = None;
                }
                None
            }
        };
        let mut fds = vec![(name.as_str(), master_fd.as_fd())];
        if let (Some(ring_name), Some(ring_fd)) = (ring_name.as_deref(), ring_fd.as_ref()) {
            fds.push((ring_name, ring_fd.as_fd()));
        }
        let names: Vec<&str> = fds.iter().map(|(name, _)| *name).collect();
        if !parker.park(&fds, commit) {
            self.stop_ring_mirror();
            self.fdstore_parked
                .lock()
                .expect("terminal fdstore parked poisoned")
                .take();
            return;
        }
        // Did the reservation survive the in-flight park? A concurrent
        // close/exit may have CONSUMED it while `park` ran: its take-once
        // unpark then sent FDSTOREREMOVE before our FDSTORE landed, so the
        // just-stored fds are ownerless and no later take can ever remove them.
        let survived = self
            .fdstore_parked
            .lock()
            .expect("terminal fdstore parked poisoned")
            .as_ref()
            .is_some_and(|parked| parked.name == name);
        if !survived {
            // Compensate directly: the reservation is gone, so this is the
            // only remover left for the stored names.
            parker.unpark(&names);
            self.stop_ring_mirror();
            return;
        }
        // Exit/close may have LANDED without consuming the reservation yet
        // (between the closed swap and its take): converge through the
        // take-once unpark, which exactly one of the two sides wins.
        if self.closed.load(Ordering::Relaxed)
            || self.exit.lock().expect("session exit poisoned").is_some()
        {
            self.unpark_fdstore();
        }
    }

    /// Whether the session's parked state names a ring file.
    #[cfg(target_os = "linux")]
    fn has_ring_file(&self) -> bool {
        self.fdstore_parked
            .lock()
            .expect("terminal fdstore parked poisoned")
            .as_ref()
            .is_some_and(|parked| parked.ring_name.is_some())
    }

    /// Park a ring file for a session whose PTY is parked without one: create
    /// it, name it in the parked state, seed it from the live ring, then store
    /// it alone through the hook, which counts it against the store's cap and
    /// leaves the manifest commit to the reconcile's caller. A refusal leaves
    /// the session as it was, its PTY parked and restoring from the manifest's
    /// tail.
    #[cfg(target_os = "linux")]
    fn park_ring_fdstore(&self, parker: &FdStoreParker) {
        if self.closed.load(Ordering::Relaxed) || self.has_ring_file() {
            return;
        }
        let capacity = self
            .output
            .lock()
            .expect("terminal ring poisoned")
            .ring
            .capacity();
        let file = match RingFile::create(capacity) {
            Ok(file) => file,
            Err(error) => {
                tracing::warn!(
                    session = %self.id, error = %error,
                    "creating the terminal ring file failed; the session keeps restoring from the manifest's tail"
                );
                return;
            }
        };
        let ring_name = fdstore_ring_fd_name(&self.id, self.child_pid);
        let pty_name = {
            let mut parked = self
                .fdstore_parked
                .lock()
                .expect("terminal fdstore parked poisoned");
            let Some(parked) = parked.as_mut().filter(|parked| parked.ring_name.is_none()) else {
                return;
            };
            parked.ring_name = Some(ring_name.clone());
            parked.name.clone()
        };
        // Whether the parked state still names this pair: an unpark takes it
        // once, and a restart's new incarnation parks under other names.
        let still_ours = || {
            self.fdstore_parked
                .lock()
                .expect("terminal fdstore parked poisoned")
                .as_ref()
                .is_some_and(|parked| {
                    parked.name == pty_name && parked.ring_name.as_deref() == Some(&*ring_name)
                })
        };
        let clear_ring_name = || {
            if let Some(parked) = self
                .fdstore_parked
                .lock()
                .expect("terminal fdstore parked poisoned")
                .as_mut()
                .filter(|parked| parked.name == pty_name)
            {
                parked.ring_name = None;
            }
        };
        let Some(ring_fd) = self.start_ring_mirror(file) else {
            clear_ring_name();
            return;
        };
        if !parker.park(
            &[(ring_name.as_str(), ring_fd.as_fd())],
            ManifestCommit::Deferred,
        ) {
            self.stop_ring_mirror();
            clear_ring_name();
            return;
        }
        if !still_ours() {
            // The unpark that consumed the parked state removed the ring's
            // name before this store landed, so this is its only remover.
            parker.unpark(&[ring_name.as_str()]);
            self.stop_ring_mirror();
            return;
        }
        if self.closed.load(Ordering::Relaxed)
            || self.exit.lock().expect("session exit poisoned").is_some()
        {
            self.unpark_fdstore();
        }
    }

    /// Mirror the ring into `file` from now on, returning the file to park.
    /// `None` when seeding it failed; the ring then has no mirror.
    #[cfg(target_os = "linux")]
    fn start_ring_mirror(&self, file: RingFile) -> Option<Arc<File>> {
        let shared = file.shared_file();
        let mut output = self.output.lock().expect("terminal output poisoned");
        let ring = &mut output.ring;
        match ring.mirror_into(file, &self.terminal_state(), false) {
            Ok(()) => Some(shared),
            Err(error) => {
                tracing::warn!(
                    session = %self.id, error = %error,
                    "seeding the terminal ring file failed; parking the PTY alone"
                );
                None
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn stop_ring_mirror(&self) {
        self.output
            .lock()
            .expect("terminal ring poisoned")
            .ring
            .stop_mirror();
    }

    /// Record the inherited fds the store already retains (boot restore):
    /// the PTY master, and the ring file when the import took the ring over
    /// from it. Same reservation/rollback shape as [`Session::park_fdstore`],
    /// without a store call.
    #[cfg(target_os = "linux")]
    fn adopt_fdstore(&self, parker: &FdStoreParker) {
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        let name = fdstore_fd_name(&self.id, self.child_pid);
        let ring_name = self
            .output
            .lock()
            .expect("terminal ring poisoned")
            .ring
            .is_mirrored()
            .then(|| fdstore_ring_fd_name(&self.id, self.child_pid));
        {
            let mut parked = self
                .fdstore_parked
                .lock()
                .expect("terminal fdstore parked poisoned");
            if parked.is_some() {
                return;
            }
            *parked = Some(ParkedFd {
                name: name.clone(),
                ring_name,
                parker: parker.clone(),
            });
        }
        if !parker.adopt(&name) {
            self.fdstore_parked
                .lock()
                .expect("terminal fdstore parked poisoned")
                .take();
            return;
        }
        // Same exit/close race convergence as `park_fdstore`: the imported
        // reader may observe an instant EOF before the adoption lands.
        if self.closed.load(Ordering::Relaxed)
            || self.exit.lock().expect("session exit poisoned").is_some()
        {
            self.unpark_fdstore();
        }
    }

    /// Remove this session's fd-store entries, exactly once. Every close/exit
    /// path converges here: explicit close, in-place restart, child exit,
    /// read failure, registry removal. Safe to call repeatedly and from any
    /// state; a never-parked or already-unparked session is a no-op.
    #[cfg(target_os = "linux")]
    fn unpark_fdstore(&self) {
        let taken = self
            .fdstore_parked
            .lock()
            .expect("terminal fdstore parked poisoned")
            .take();
        if let Some(parked) = taken {
            parked.parker.unpark(&parked.names());
            // No store holds the ring file any more, so nothing will read it.
            if parked.ring_name.is_some() {
                self.stop_ring_mirror();
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn unpark_fdstore(&self) {}

    #[cfg(target_os = "linux")]
    fn is_fdstore_parked(&self) -> bool {
        self.fdstore_parked
            .lock()
            .expect("terminal fdstore parked poisoned")
            .is_some()
    }

    /// Republish parked metadata after a manifest-relevant change.
    #[cfg(target_os = "linux")]
    fn parked_changed(&self) {
        let parker = self
            .fdstore_parked
            .lock()
            .expect("terminal fdstore parked poisoned")
            .as_ref()
            .map(|parked| parked.parker.clone());
        if let Some(parker) = parker {
            parker.changed();
        }
    }

    /// Mark closed WITHOUT killing the child or unparking: the master stays
    /// in the systemd fd store and the child keeps running for the next
    /// devserver instance to re-import. Only the graceful-shutdown detach
    /// sweep calls this.
    #[cfg(target_os = "linux")]
    fn detach_for_fdstore_restart(&self) {
        if self.closed.swap(true, Ordering::Relaxed) {
            return;
        }
        self.pacing.bypass();
        self.output
            .lock()
            .expect("terminal output poisoned")
            .end_program();
        self.broadcast(SessionEvent::Closed(CloseReason::Parked));
    }

    /// Like [`close`](Self::close) but signals an in-place RESTART instead of a
    /// teardown: broadcast [`SessionEvent::Restarted`] (not `Closed`) before
    /// killing the old PTY, so an attached `/ws` reader re-attaches to the
    /// relaunched session (same id) rather than dropping the tab. The `Kill`
    /// command returns the controller thread before its `try_wait` `Exit`
    /// branch, so no `Exit` leaks either; and the reader moves to the new
    /// channel on `Restarted`, so any racing old-PTY event goes unseen.
    fn close_for_restart(&self) {
        if self.closed.swap(true, Ordering::Relaxed) {
            return;
        }
        self.pacing.bypass();
        {
            let mut output = self.output.lock().expect("terminal output poisoned");
            output.status.clear_requests();
            output.end_program();
        }
        // The replacement incarnation is already parked under its own name
        // (the pid differs), so removing this one's entry cannot touch it.
        self.unpark_fdstore();
        self.broadcast(SessionEvent::Restarted);
        self.command_tx.send(PtyCommand::Kill);
    }

    /// The window (`?w=` label) this session currently belongs to.
    fn window_id(&self) -> Option<String> {
        self.window_id
            .lock()
            .expect("terminal window_id poisoned")
            .clone()
    }

    fn tmux_control_window(&self) -> Option<String> {
        self.tmux_control_window
            .lock()
            .expect("terminal tmux control window poisoned")
            .clone()
    }

    fn set_tmux_control_window(&self, window_id: Option<String>) {
        *self
            .tmux_control_window
            .lock()
            .expect("terminal tmux control window poisoned") = window_id;
    }

    /// This session incarnation's epoch. Stable for the PTY's life; a restart
    /// mints a new session under the same id with a higher value.
    fn generation(&self) -> u64 {
        self.generation
    }

    /// Where a client echoing `generation`, which is not this session's,
    /// resumes. A client of the process a lossy restore came from has a
    /// cursor that agrees with this process's numbering only up to the
    /// restored `seq`. Any other generation replays the ring as
    /// [`Resume::OtherLife`]: an earlier life's, or one from before a lossy
    /// restore and a further restore.
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    fn resume_other_generation(&self, generation: u64, since: Option<u64>) -> Resume {
        #[cfg(target_os = "linux")]
        if let Some(lossy) = self
            .lossy_restore
            .filter(|lossy| lossy.generation == generation)
        {
            return match since {
                Some(since) => Resume::PastLossyRestore {
                    since,
                    restored: lossy.seq,
                },
                None => Resume::Since(None),
            };
        }
        Resume::OtherLife
    }

    /// Rebind the owning window on reattach. A `None`
    /// (windowless) reattach does NOT clear an existing binding -- only a real
    /// attaching window re-homes the session.
    fn set_window_id(&self, window_id: Option<String>) {
        if window_id.is_none() {
            return;
        }
        *self.window_id.lock().expect("terminal window_id poisoned") = window_id;
    }

    /// The SPA pane id this session was last attached under (`cs term list`).
    fn pane_id(&self) -> Option<String> {
        self.pane_id
            .lock()
            .expect("terminal pane_id poisoned")
            .clone()
    }

    /// The Hybrid side this session was last attached under.
    fn side(&self) -> Option<PaneSide> {
        *self.side.lock().expect("terminal side poisoned")
    }

    /// The SPA tab id this session was last attached under (`cs term list`).
    fn tab_id(&self) -> Option<String> {
        self.tab_id
            .lock()
            .expect("terminal tab_id poisoned")
            .clone()
    }

    /// Rebind the pane id on reattach. Like [`Session::set_window_id`], a `None`
    /// (the id was not reported) does NOT clear an existing binding.
    fn set_pane_id(&self, pane_id: Option<String>) {
        if pane_id.is_none() {
            return;
        }
        *self.pane_id.lock().expect("terminal pane_id poisoned") = pane_id;
    }

    /// Rebind the Hybrid side on attach or a live placement update.
    fn set_side(&self, side: Option<PaneSide>) {
        if side.is_none() {
            return;
        }
        *self.side.lock().expect("terminal side poisoned") = side;
    }

    /// Rebind the tab id on reattach. A `None` does NOT clear the binding.
    fn set_tab_id(&self, tab_id: Option<String>) {
        if tab_id.is_none() {
            return;
        }
        *self.tab_id.lock().expect("terminal tab_id poisoned") = tab_id;
    }

    /// This session's recorded exit, for a registry call. It waits for an
    /// exit owner that is still in its reader drain, so the caller holds no
    /// registry lock around it.
    fn recorded_exit(&self) -> Option<TerminalExit> {
        self.lock_exit().clone()
    }

    /// The exit lock, for a reader other than the exit owner: a registry call
    /// or an attach. The owner holds it for the whole reader drain, so the
    /// caller holds neither a registry lock nor this session's ring lock.
    fn lock_exit(&self) -> std::sync::MutexGuard<'_, Option<TerminalExit>> {
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::RegistryBeforeSessionExit);
        self.exit.lock().expect("session exit poisoned")
    }

    fn record_terminal_exit(
        &self,
        exit: TerminalExit,
        registry_last_exit: &Arc<Mutex<Option<TerminalExit>>>,
    ) {
        self.record_exit(exit, Some(registry_last_exit));
    }

    /// The exit of a tmux pane session: its connection ended, or tmux closed
    /// the pane. The registry's last-exit copy is for a tenant's one PTY and
    /// is left alone.
    fn record_tmux_pane_exit(&self, exit: TerminalExit) {
        self.record_exit(exit, None);
        self.ended.record(true);
    }

    fn record_exit(
        &self,
        exit: TerminalExit,
        registry_last_exit: Option<&Arc<Mutex<Option<TerminalExit>>>>,
    ) {
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        // The bounded final drain must not wait on a WebSocket's credit.
        self.pacing.bypass();
        // A tmux connection this session carried ends with its process,
        // whatever tmux managed to say first.
        let connection_actions = self
            .tmux
            .lock()
            .expect("terminal tmux gate poisoned")
            .control_exited();
        self.perform_tmux_actions(connection_actions);
        // Remove the stored master before waiting, so a restart cannot import
        // a dead child while its reader drains. The parker runs without the
        // exit lock, since a parker may inspect the registry's exit state.
        self.unpark_fdstore();
        let mut stored = self.exit.lock().expect("session exit poisoned");
        if stored.is_some() {
            return;
        }
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::ExitBeforeReaderDrain);
        self.reader_stop
            .wait_with(std::time::Instant::now() + EXIT_READER_DRAIN_BOUND, || {
                #[cfg(any(test, feature = "test-util"))]
                fire_attach_seam(&self.id, AttachSeam::ExitWaitingForReader);
            });
        {
            let mut output = self.output.lock().expect("terminal output poisoned");
            output.status.finalize();
            output.end_program();
        }
        *stored = Some(exit.clone());
        // The registry's copy is written before this session's exit is
        // released: a reader that finds the exit here may remove the session
        // at once, and must still find the exit in the registry. A reader
        // waits on this lock for as long as the reader drain above lasts, so
        // it runs the moment the lock is released. `Registry::last_exit`
        // lets go of the registry's copy before it takes a session's exit,
        // which keeps this nesting free of a cycle.
        if let Some(registry_last_exit) = registry_last_exit {
            *registry_last_exit
                .lock()
                .expect("terminal registry poisoned") = Some(exit.clone());
        }
        drop(stored);
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::ExitReadable);
        self.broadcast(SessionEvent::Exit(exit));
    }

    /// Attribution follows the PTY foreground group at admission, not the
    /// writer. A background report can belong to another foreground job;
    /// a job gone before the read can leave no tag. ssh/tmux/screen groups
    /// can outlive an inner job, and group-id reuse can retain a record.
    /// Tags are ephemeral and are not restored across a server restart.
    fn foreground_program_group(&self) -> Option<u32> {
        self.raw_foreground_group()
            .filter(|group| Some(*group) != self.child_pid)
    }

    /// The foreground group includes the shell at its prompt.
    fn raw_foreground_group(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            foreground_group_of(self.master_fd.as_ref()?.as_fd())
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    fn program_foreground(&self) -> Foreground {
        if cfg!(windows) {
            Foreground::TitleOnly
        } else {
            self.raw_foreground_group()
                .map_or(Foreground::Unavailable, Foreground::Group)
        }
    }

    fn prune_program_groups(&self) {
        #[cfg(unix)]
        self.prune_program_groups_with(rustix::process::test_kill_process_group);
    }

    #[cfg(unix)]
    fn prune_program_groups_with(
        &self,
        mut probe: impl FnMut(rustix::process::Pid) -> rustix::io::Result<()>,
    ) {
        let tagged = self
            .output
            .lock()
            .expect("terminal output poisoned")
            .status
            .tagged_records();
        if tagged.is_empty() {
            return;
        }
        let gone: Vec<u64> = tagged
            .into_iter()
            .filter_map(|(order, group)| {
                let pid = i32::try_from(group)
                    .ok()
                    .and_then(rustix::process::Pid::from_raw)?;
                (probe(pid) == Err(rustix::io::Errno::SRCH)).then_some(order)
            })
            .collect();
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::ProgramGroupsBeforeRemoval);
        // Reports can be replaced while the kernel probes run. Their
        // monotonic update orders identify exactly what was inspected.
        self.output
            .lock()
            .expect("terminal output poisoned")
            .status
            .remove_gone_groups(&gone);
    }

    /// Output the PTY produced. The tmux gate reads it first: outside control
    /// mode the bytes go on to the ring as they are; inside it they are the
    /// protocol, which never draws.
    fn record_output(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut gate = self.tmux.lock().expect("terminal tmux gate poisoned");
        let ended = self.end_gone_tmux_foreground(&mut gate);
        let fed = gate.feed(bytes, std::time::Instant::now(), || {
            self.foreground_for_tmux()
        });
        drop(gate);
        self.perform_tmux_actions(ended);
        self.perform_tmux_actions(fed.actions);
        if !fed.passthrough.is_empty() {
            self.record_plain_output(&fed.passthrough);
        }
    }

    /// Output as the terminal shows it: counted, scanned, pushed to the ring
    /// and broadcast.
    fn record_plain_output(&self, bytes: &[u8]) {
        self.record_plain_output_with_foreground(bytes, || self.program_foreground());
    }

    fn record_plain_output_with_foreground(
        &self,
        bytes: &[u8],
        foreground: impl FnOnce() -> Foreground,
    ) {
        self.last_activity
            .store(now_unix_secs() as i64, Ordering::Relaxed);
        let visible = self
            .visible_scan
            .lock()
            .expect("terminal visible scan poisoned")
            .count(bytes);
        // The write queue's idle/quiescence signal (the agent is rendering /
        // generating). PTYs emit cursor motion, SGR, OSC title changes, BEL,
        // and CR/LF redraw noise while idle, some TUIs on every frame, so only
        // user-visible non-whitespace text counts as the agent printing.
        if visible > 0 {
            self.last_output_at
                .store(now_unix_millis(), Ordering::Relaxed);
        }
        self.note_dsr_query(bytes);
        // Push and broadcast under one ring lock, the lock `attach` subscribes
        // and snapshots under, so an attaching client gets this chunk once: in
        // its replay if it attaches after the push, on its receiver if before.
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::OutputBeforeRingLock);
        let mut output = self.output.lock().expect("terminal output poisoned");
        // The attach's screen/mode suffix and the ring frontier describe the
        // same committed bytes, including a live recovery after output loss.
        let (screen, state_changed) = self.update_screen_and_modes(bytes);
        if !self.is_tmux_pane() && !self.closed.load(Ordering::Relaxed) && !output.program_ended {
            if output.program.feed(bytes, foreground) {
                output.program_dirty = true;
                self.request_program_refresh();
            }
            output.publish_program();
        }
        let focused = self.focus_epoch.load(Ordering::Relaxed) != 0;
        let SessionOutput {
            status, replies, ..
        } = &mut *output;
        status.feed(
            bytes,
            focused,
            || self.foreground_program_group(),
            |end| {
                if let Some(reply) = replies.reserve(end) {
                    self.command_tx.send(PtyCommand::ProgramStatusReply(reply));
                }
            },
        );
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::OutputBeforeRingPush);
        let ring = &mut output.ring;
        // The ring file carries the state these bytes leave beside them.
        #[cfg(target_os = "linux")]
        if state_changed {
            ring.push_with_state(bytes, screen, &self.terminal_state());
        } else {
            ring.push(bytes, screen);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = state_changed;
            ring.push(bytes, screen);
        }
        // The tab activity dot trips on the same visible text, for the same
        // reason.
        if visible > 0 && self.focus_epoch.load(Ordering::Relaxed) == 0 {
            let previous = self.bytes_since_focus.fetch_add(visible, Ordering::Relaxed);
            if previous == 0 {
                self.broadcast(SessionEvent::Activity {
                    bytes_since_focus: visible,
                });
            }
        }
        self.broadcast(SessionEvent::Output(bytes.to_vec()));
        drop(output);
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::OutputAfterRingLock);
    }

    fn broadcast(&self, event: SessionEvent) {
        let bytes = match &event {
            SessionEvent::Output(bytes) => bytes.len(),
            _ => 0,
        };
        self.pacing.publish(bytes, || {
            let lifecycle = match &event {
                SessionEvent::Exit(exit) => Some(SessionLifecycle::Exit(exit.clone())),
                SessionEvent::Closed(reason) => Some(SessionLifecycle::Closed(*reason)),
                SessionEvent::Restarted => Some(SessionLifecycle::Restarted),
                _ => None,
            };
            if let Some(lifecycle) = lifecycle {
                self.lifecycle_tx.send_if_modified(|current| {
                    let replace = match (&*current, &lifecycle) {
                        (Some(SessionLifecycle::Restarted), _) => false,
                        (_, SessionLifecycle::Restarted) => true,
                        (Some(SessionLifecycle::Closed(_)), _) => false,
                        (_, SessionLifecycle::Closed(_)) => true,
                        (None, SessionLifecycle::Exit(_)) => true,
                        _ => false,
                    };
                    if replace {
                        *current = Some(lifecycle);
                    }
                    replace
                });
            }
            let _ = self.output_tx.send(event);
        });
    }

    /// Whether typed bytes may reach this session's PTY: not from a tmux
    /// marker until the stream is plain again, since the PTY's input is then
    /// the protocol's and the gate alone writes it.
    fn accepts_tmux_input(&self) -> bool {
        self.tmux
            .lock()
            .expect("terminal tmux gate poisoned")
            .accepts_input()
    }

    /// Follow a tmux policy change; see [`Registry::set_tmux`].
    fn apply_tmux_policy(&self, config: &TerminalTmuxConfig) {
        self.tmux
            .lock()
            .expect("terminal tmux gate poisoned")
            .set_policy(config.clone());
    }

    /// A client's answer to the session's open tmux question. The first
    /// answer wins; one with no question standing changes nothing.
    fn answer_tmux(&self, answer: TmuxAnswer) {
        let actions = self
            .tmux
            .lock()
            .expect("terminal tmux gate poisoned")
            .answer(answer, std::time::Instant::now());
        self.perform_tmux_actions(actions);
    }

    /// A client's request of the live connection.
    fn tmux_request(&self, request: TmuxRequest) {
        let actions = self
            .tmux
            .lock()
            .expect("terminal tmux gate poisoned")
            .request(request, std::time::Instant::now());
        self.perform_tmux_actions(actions);
    }

    /// The gate's deadlines, from the registry's drainer.
    fn tick_tmux(&self, now: std::time::Instant) {
        let mut gate = self.tmux.lock().expect("terminal tmux gate poisoned");
        let mut actions = self.end_gone_tmux_foreground(&mut gate);
        actions.extend(gate.tick(now));
        drop(gate);
        self.perform_tmux_actions(actions);
    }

    /// A killed SSH client cannot send tmux's exit marker. Check the job's
    /// lifetime before decoding the surviving shell's output and on idle ticks.
    fn end_gone_tmux_foreground(&self, gate: &mut tmux_gate::TmuxGate) -> Vec<tmux_gate::Action> {
        #[cfg(unix)]
        {
            if gate.accepts_input() {
                self.tmux_foreground_group.store(0, Ordering::Relaxed);
                return Vec::new();
            }
            let group = self.tmux_foreground_group.load(Ordering::Relaxed);
            if rustix::process::Pid::from_raw(group as i32).is_some_and(|group| {
                rustix::process::test_kill_process_group(group) == Err(rustix::io::Errno::SRCH)
            }) {
                self.tmux_foreground_group.store(0, Ordering::Relaxed);
                return gate.control_exited();
            }
        }
        #[cfg(not(unix))]
        let _ = gate;
        Vec::new()
    }

    /// Writes go to the PTY through its controller, as a client's input
    /// does; a notice is chan's own line in the terminal.
    fn perform_tmux_actions(&self, actions: Vec<tmux_gate::Action>) {
        for action in actions {
            match action {
                tmux_gate::Action::Write(bytes) => {
                    self.command_tx.send(PtyCommand::Input(bytes));
                }
                tmux_gate::Action::Notice(text) => {
                    self.record_plain_output(format!("\r\n[chan] {text}\r\n").as_bytes());
                }
                tmux_gate::Action::Work(work) => {
                    tracing::debug!(session = %self.id, ?work, "tmux work queued");
                    self.tmux_work
                        .lock()
                        .expect("terminal tmux work poisoned")
                        .push_back(work);
                }
                tmux_gate::Action::ControlWindow { title } => {
                    self.tmux_work
                        .lock()
                        .expect("terminal tmux work poisoned")
                        .push_back(tmux_connection::TmuxWork::ControlWindow { title });
                }
            }
        }
    }

    /// The connection's work queued since the last drain.
    fn take_tmux_work(&self) -> Vec<tmux_connection::TmuxWork> {
        self.tmux_work
            .lock()
            .expect("terminal tmux work poisoned")
            .drain(..)
            .collect()
    }

    /// The registry answered a piece of the connection's work.
    fn tmux_work_done(&self, done: tmux_connection::WorkDone) {
        let actions = self
            .tmux
            .lock()
            .expect("terminal tmux gate poisoned")
            .work_done(done, std::time::Instant::now());
        self.perform_tmux_actions(actions);
    }

    /// A pane session's command, delivered by the connection's gateway
    /// thread to the control session that holds the connection.
    fn tmux_pane_command(&self, pane: chan_tmux::PaneId, command: PtyCommand) {
        let actions = self
            .tmux
            .lock()
            .expect("terminal tmux gate poisoned")
            .pane_command(pane, command, std::time::Instant::now());
        self.perform_tmux_actions(actions);
    }

    /// The size tmux gave a pane: a pane session's size is tmux's, not a
    /// client's, so it is set here and told to the clients.
    fn note_tmux_pane_size(&self, size: PtySize) {
        *self.winsize.lock().expect("terminal winsize poisoned") = size;
        self.requested_size
            .lock()
            .expect("terminal requested size poisoned")
            .size = size;
        self.broadcast(SessionEvent::Resize(size));
    }

    /// What runs in the PTY's foreground, for the gate's marker policy: the
    /// group that holds the terminal, read when the marker arrives. Unknown
    /// where the OS does not say, which asks.
    fn foreground_for_tmux(&self) -> tmux_gate::Foreground {
        #[cfg(test)]
        if let Some(foreground) = self
            .tmux_foreground
            .lock()
            .expect("terminal tmux foreground poisoned")
            .clone()
        {
            return foreground;
        }
        #[cfg(unix)]
        {
            let Some(pid) = self
                .master_fd
                .as_ref()
                .and_then(|master| foreground_group_of(master.as_fd()))
            else {
                return tmux_gate::Foreground::default();
            };
            self.tmux_foreground_group.store(pid, Ordering::Relaxed);
            tmux_gate::process_foreground(pid)
        }
        #[cfg(not(unix))]
        {
            tmux_gate::Foreground::default()
        }
    }

    fn write_status_reply<W: Write + ?Sized>(
        &self,
        reply: program_status_query::Reply,
        replies: &mut program_status_query::ReplyWriter,
        writer: &mut W,
        echoes: impl FnOnce(&W) -> bool,
    ) -> std::io::Result<()> {
        #[cfg(any(test, feature = "test-util"))]
        fire_attach_seam(&self.id, AttachSeam::QueryBeforeWrite);
        let echoes = echoes(writer);
        replies.write(reply, writer, echoes, std::time::Instant::now)
    }

    /// Arm the DSR fallback when PTY output carries a cursor-position query.
    /// A query split across reads is carried in `dsr_tail`, so the scan cannot
    /// miss one that straddles a read boundary.
    fn note_dsr_query(&self, bytes: &[u8]) {
        let mut tail = self.dsr_tail.lock().expect("terminal dsr tail poisoned");
        let mut scan = Vec::with_capacity(tail.len() + bytes.len());
        scan.extend_from_slice(&tail);
        scan.extend_from_slice(bytes);
        tail.clear();
        if contains_subslice(&scan, DSR_CURSOR_QUERY) {
            self.dsr_query_at
                .store(now_unix_millis(), Ordering::Relaxed);
            return;
        }
        let keep = scan.len().min(DSR_CURSOR_QUERY.len() - 1);
        tail.extend_from_slice(&scan[scan.len() - keep..]);
    }

    /// One controller-tick step of the DSR fallback. Returns the CPR to write
    /// when a query has gone unanswered past [`DSR_ANSWER_GRACE_MS`], and
    /// `None` otherwise -- including when an attached frontend answered it,
    /// whose report carries the real cursor position and wins.
    ///
    /// The query is cleared either way, so a frontend-answered query is not
    /// re-examined every tick. A frontend that answers after the grace expires
    /// lands a second CPR at the PTY: on a local attach that window is narrow,
    /// but a frontend whose round trip exceeds the grace (a tunnel-published
    /// devserver at high RTT) loses the race on EVERY query its programs emit,
    /// receiving the library's 1;1 floor first and landing its own report as
    /// stray input. That standing cost is accepted over the alternative,
    /// where an unanswered query costs the whole session.
    fn take_due_dsr_answer(&self) -> Option<&'static [u8]> {
        let query_at = self.dsr_query_at.load(Ordering::Relaxed);
        if query_at == 0 || now_unix_millis() - query_at < DSR_ANSWER_GRACE_MS {
            return None;
        }
        self.dsr_query_at.store(0, Ordering::Relaxed);
        if self.reply_forwarded_at.load(Ordering::Relaxed) >= query_at {
            return None;
        }
        Some(DSR_CURSOR_REPORT)
    }

    /// Track the alternate screen and the live [`TRACKED_PRIVATE_MODES`] set
    /// from PTY output, in one scan of DEC private-mode CSIs (`ESC [ ?
    /// <;-joined decimal params> (h|l)`) and full resets (`ESC c`). `h` adds
    /// each tracked param to the set and `l` removes it; a switch selects
    /// its screen; a reset selects the normal screen and turns every mode
    /// off, in output order with the changes around it. Non-`h`/`l` finals
    /// (a DECRQM `$p` query, a report, ...) change nothing. Sequences can
    /// carry several modes at once (htop emits `\e[?1006;1000h`), and one
    /// split across reads is carried in `output_tail`.
    ///
    /// Returns where the screen tracker stood at `bytes`' first byte, and
    /// whether `bytes` hold a screen switch, a set or reset of a tracked
    /// mode, or a full reset.
    fn update_screen_and_modes(&self, bytes: &[u8]) -> (ScreenMark, bool) {
        let mut tail = self
            .output_tail
            .lock()
            .expect("terminal output tail poisoned");
        let mark = ScreenMark {
            alt_screen: Some(self.in_alt_screen.load(Ordering::Relaxed)),
            partial: *tail,
        };
        let mut last_transition = None;
        let mut mode_changes: Vec<ModeChange> = Vec::new();
        scan_private_modes(&mut tail, bytes, |change| {
            if let Some(on) = change.screen() {
                last_transition = Some(on);
            }
            let tracked = match change {
                ModeChange::Mode(mode, _) => TRACKED_PRIVATE_MODES.contains(&mode),
                ModeChange::Reset => true,
            };
            if tracked {
                mode_changes.push(change);
            }
        });
        drop(tail);

        if let Some(on) = last_transition {
            self.in_alt_screen.store(on, Ordering::Relaxed);
            tracing::debug!(session = %self.id, alt_screen = on, "alt_screen selected");
        }
        if !mode_changes.is_empty() {
            let mut modes = self
                .private_modes
                .lock()
                .expect("terminal private modes poisoned");
            for change in &mode_changes {
                match *change {
                    ModeChange::Mode(mode, true) => {
                        modes.insert(mode);
                    }
                    ModeChange::Mode(mode, false) => {
                        modes.remove(&mode);
                    }
                    ModeChange::Reset => modes.clear(),
                }
            }
        }
        (mark, last_transition.is_some() || !mode_changes.is_empty())
    }

    /// The alternate-screen flag and private modes as the output so far left
    /// them. Taken under the ring lock where the ring file is written; no
    /// path holds the private-mode lock while it takes the ring lock.
    #[cfg(target_os = "linux")]
    fn terminal_state(&self) -> TerminalState {
        TerminalState {
            alt_screen: self.in_alt_screen.load(Ordering::Relaxed),
            private_modes: self
                .private_modes
                .lock()
                .expect("terminal private modes poisoned")
                .clone(),
        }
    }

    /// Reconcile a live view after its raw stream lost bytes. CAN ends any
    /// incomplete escape; the alternate-screen switch preserves its contents.
    /// Every tracked mode is then authoritative, including missed resets.
    /// The caller holds the output lock that also protects mode updates.
    fn private_mode_recovery_prelude(&self, alt_screen: bool) -> Vec<u8> {
        let modes = self
            .private_modes
            .lock()
            .expect("terminal private modes poisoned");
        // The normal-screen head saves the cursor first: the terminal's core,
        // libghostty-vt, restores the saved cursor on ?1049l even on the
        // normal screen (to the top left when nothing was saved), so the
        // resume would otherwise jump to a stale saved position instead of
        // where the replay ended. The alt head is ?1047h rather than ?1049h:
        // the core's ?1049h saves the cursor into the active screen's slot
        // and erases the alternate screen, from either screen, so over a view
        // already on the alternate screen it clobbers the program's own saved
        // cursor and wipes the frame the replay left. ?1047h switches screens
        // without touching any saved slot or the alternate screen's contents,
        // and the guest suite exercises exactly that switch; the core also
        // honors ?47h (shown by the app's recovery tests on the core), which
        // the product does not use. The normal-screen DECSC overwrites the
        // program's own saved cursor, so a restore the program sends later
        // returns to where the replay ended; the server cannot tell which
        // screen the view shows, and without it ?1049l can jump the cursor.
        let mut out = if alt_screen {
            b"\x18\x1b[?1047h".to_vec()
        } else {
            b"\x18\x1b7\x1b[?1049;1047;47l".to_vec()
        };
        // Mouse protocols and encodings can share renderer state: a reset
        // of an absent mode must precede the enable that restores its peer.
        for enabled in [false, true] {
            let action = if enabled { 'h' } else { 'l' };
            for mode in TRACKED_PRIVATE_MODES {
                if modes.contains(mode) == enabled {
                    out.extend_from_slice(format!("\x1b[?{mode}{action}").as_bytes());
                }
            }
        }
        out
    }

    /// Bytes that re-assert the live tracked private-mode set on reattach  --
    /// `ESC [ ? <n> h` per mode currently on, in mode-number order. Empty when
    /// none are on (a plain shell never bloats the prelude).
    fn private_mode_prelude(&self) -> Vec<u8> {
        let modes = self
            .private_modes
            .lock()
            .expect("terminal private modes poisoned");
        let mut out = Vec::new();
        for mode in modes.iter() {
            out.extend_from_slice(format!("\x1b[?{mode}h").as_bytes());
        }
        out
    }
}

#[cfg(target_os = "linux")]
struct ImportedPtyFd(File);

#[cfg(target_os = "linux")]
impl Read for ImportedPtyFd {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.read(buf) {
            // On Linux a PTY master read returns EIO once the last slave fd
            // closes (the shell exited). portable_pty's reader translates
            // that to EOF for freshly spawned sessions; mirror it here so a
            // restored session's shell exit is a clean end-of-stream, not a
            // broadcast "terminal read failed: I/O error" plus a fabricated
            // failure exit. Any other errno is a genuine read failure and
            // still surfaces as one.
            Err(e) if e.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) => Ok(0),
            other => other,
        }
    }
}

/// The process group in the foreground of the terminal behind `fd`, a PTY
/// master. `None` when the read fails or no group holds the terminal yet:
/// a PTY whose shell has not taken it reads 0.
///
/// The read goes through nix, not `rustix::termios::tcgetpgrp`. rustix
/// turns that 0 into an error only on Linux; on macOS it builds its
/// non-zero `Pid` from it, which panics in a debug build and is undefined
/// behaviour in a release one.
#[cfg(unix)]
fn foreground_group_of(fd: BorrowedFd<'_>) -> Option<u32> {
    let group = nix::unistd::tcgetpgrp(fd).ok()?.as_raw();
    if group <= 0 {
        return None;
    }
    u32::try_from(group).ok()
}

#[cfg(unix)]
pub(crate) fn clone_master_fd(raw_fd: RawFd) -> io::Result<OwnedFd> {
    // PTY masters must be duplicated, not reopened through /proc/self/fd:
    // reopening can allocate a different PTY master, so fdstore preserves a
    // handle that is not keeping the live slave-side process attached.
    let fd = filedescriptor::FileDescriptor::dup(&RawMasterFd(raw_fd)).map_err(io::Error::other)?;
    fd.as_fd().try_clone_to_owned()
}

/// What a manifest entry says about a session's ring, for [`restored_ring`].
#[cfg(target_os = "linux")]
struct RestoreSource<'a> {
    /// The ring's end `seq` at the manifest's write.
    seq: u64,
    /// The ring's tail, carried for a session whose ring file is not
    /// mirroring; empty otherwise.
    tail: &'a [u8],
    /// The terminal state at the manifest's write.
    state: TerminalState,
    /// See [`FdStoreSessionImport::sealed_manifest`].
    sealed: bool,
}

/// The generation of a restore that may end behind the process that parked
/// it: past `previous`, the generation that process's clients hold, and
/// never one another process minted. A process that dies before committing
/// a manifest with the generation it minted leaves the next one to restore
/// the same manifest, so a mint from `previous` alone would repeat; the
/// floor is the wall clock in microseconds, since such processes run one
/// after another, and each mint in a process is past the last. It stays
/// under 2^53, which the SPA holds exactly as a number, until the year 2255.
#[cfg(target_os = "linux")]
fn mint_lossy_generation(previous: u64) -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let clock = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
        });
    let floor = previous.saturating_add(1).max(clock);
    let last = LAST
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
            Some(floor.max(last.saturating_add(1)))
        })
        .unwrap_or_else(|last| last);
    floor.max(last.saturating_add(1))
}

/// An imported session's ring, the terminal state its bytes leave, and
/// whether the restore may end behind the process that parked it.
#[cfg(target_os = "linux")]
struct RestoredRing {
    ring: RingBuffer,
    state: TerminalState,
    behind: bool,
    /// Status needs an exact sealed cut, even where byte replay can continue.
    program_status_eligible: bool,
}

/// A restore that may end behind the process that parked the session:
/// the generation that process's clients hold, and the `seq` the restore
/// ended at. Their cursors agree with this process's numbering only up to
/// that `seq`.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LossyRestore {
    generation: u64,
    seq: u64,
}

/// Rebuild an imported session's ring. The ring file parked beside the PTY
/// wins when it reads back intact and ends at or past the manifest's `seq`:
/// it is written on every PTY read and the manifest only at park, unpark,
/// move, rename, placement change, activation and seal, so its end is the
/// session's real `seq` after a crash as well as after a graceful restart,
/// and its header carries the terminal state from the same moment. Such a
/// restore ends behind the session only when the file is marked stopped: by
/// a writer that stopped mirroring after a failed write, or by a restore
/// that might have ended behind its own previous process and had not yet
/// committed a manifest carrying the generation it minted.
///
/// Otherwise the manifest's `seq`, tail and state rebuild the ring: with no
/// file (a partial store, or a manifest from before ring files), with a file
/// that does not read back, and with one that ends behind the manifest
/// because a write to it failed. The tail is empty for a session whose file
/// was mirroring, so the ring restarts empty at that `seq`, and a fresh
/// attach reports the bytes before it as missed. Such a restore ends behind
/// the session unless the manifest is the seal's final write. A file that
/// can still be used is then reset to mirror that ring, marked stopped when
/// the restore may end behind; one that cannot is closed, and the restore
/// reports its store name for removal
/// ([`FdStoreRestoreReport::abandoned_ring_fds`]), since activation parks a
/// new ring under the same name.
#[cfg(target_os = "linux")]
fn restored_ring(
    capacity: usize,
    session_id: &str,
    source: RestoreSource<'_>,
    ring_fd: Option<OwnedFd>,
) -> RestoredRing {
    let RestoreSource {
        seq,
        tail,
        state,
        sealed,
    } = source;
    let from_manifest = |state: TerminalState| RestoredRing {
        ring: RingBuffer::new_with_replay(capacity, seq, tail, state.alt_screen),
        state,
        behind: !sealed,
        program_status_eligible: false,
    };
    let Some(ring_fd) = ring_fd else {
        return from_manifest(state);
    };
    let mut file = match RingFile::adopt(ring_fd) {
        Ok(file) => file,
        Err(error) => {
            tracing::warn!(
                session_id, error = %error,
                "the parked terminal ring file cannot be used; restoring from the manifest"
            );
            return from_manifest(state);
        }
    };
    let reason = match file.read() {
        Ok((end, bytes)) if end >= seq => {
            // A file in the stateless format leaves the state to the manifest.
            let state = file.terminal_state().unwrap_or(state);
            let mut ring = RingBuffer::new_with_replay(capacity, end, &bytes, state.alt_screen);
            let behind = file.stopped();
            let program_status_eligible = sealed && !behind && end == seq;
            if behind {
                tracing::warn!(
                    session_id,
                    end,
                    "the parked terminal ring file stopped mirroring before the restart; the session went on past its end"
                );
            }
            ring.continue_mirror(file, &state, behind);
            return RestoredRing {
                ring,
                state,
                behind,
                program_status_eligible,
            };
        }
        Ok((end, _)) => format!("it ends at {end}, behind the manifest's seq {seq}"),
        Err(reason) => reason,
    };
    tracing::warn!(
        session_id, reason = %reason,
        "the parked terminal ring file does not hold the ring; restoring from the manifest"
    );
    let mut restored = from_manifest(state);
    if let Err(error) = restored
        .ring
        .mirror_into(file, &restored.state, restored.behind)
    {
        tracing::warn!(
            session_id, error = %error,
            "resetting the parked terminal ring file failed; it stops mirroring"
        );
    }
    restored
}

/// The size the kernel holds for an adopted PTY master. `None` when it cannot
/// be read or has no cells, as for a PTY nobody sized, where the manifest's
/// record is the better guess.
#[cfg(target_os = "linux")]
fn imported_master_size(master: impl AsFd) -> Option<PtySize> {
    let size = rustix::termios::tcgetwinsize(master).ok()?;
    (size.ws_col > 0 && size.ws_row > 0).then_some(PtySize {
        rows: size.ws_row,
        cols: size.ws_col,
        pixel_width: size.ws_xpixel,
        pixel_height: size.ws_ypixel,
    })
}

#[cfg(target_os = "linux")]
fn resize_imported_master(master: &File, size: PtySize) -> io::Result<()> {
    let winsize = rustix::termios::Winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: size.pixel_width,
        ws_ypixel: size.pixel_height,
    };
    rustix::termios::tcsetwinsize(master, winsize).map_err(io::Error::from)
}

#[cfg(unix)]
struct RawMasterFd(RawFd);

#[cfg(unix)]
impl AsRawFd for RawMasterFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

#[cfg(target_os = "linux")]
fn capture_child_start_time(
    child: &dyn Child,
    read_start: impl FnOnce(u32) -> Option<u64>,
) -> Option<u64> {
    child.process_id().and_then(read_start)
}

/// End a child restored across a server restart and report whether it is
/// gone. This process is not its parent, so it cannot `wait` on it: it hangs
/// up and asks it to terminate, gives it [`IMPORTED_CHILD_EXIT_GRACE`], then
/// kills it, and observes exit through the retained process descriptor.
#[cfg(target_os = "linux")]
fn terminate_imported_child(pin: &OwnedFd) -> bool {
    #[cfg(test)]
    if let Some(ended) = imported_child_close_hook(pin) {
        return ended;
    }
    terminate_imported_child_with(
        pin,
        |pin, signal| {
            let _ = signal_imported_child(pin, signal);
        },
        imported_child_exited_within,
    )
}

#[cfg(all(test, target_os = "linux"))]
type ImportedChildCloseHook = Box<dyn FnOnce(&OwnedFd) -> bool + Send>;

#[cfg(all(test, target_os = "linux"))]
static IMPORTED_CHILD_CLOSE_HOOKS: Mutex<Vec<(u32, ImportedChildCloseHook)>> =
    Mutex::new(Vec::new());

#[cfg(all(test, target_os = "linux"))]
fn imported_child_close_hook(pin: &OwnedFd) -> Option<bool> {
    // Match the fixture's owned child even when a controller passes a new
    // descriptor for it. A hook keyed by descriptor would miss that mistake.
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", pin.as_raw_fd())).ok()?;
    let pid = info
        .lines()
        .find_map(|line| line.strip_prefix("Pid:\t")?.parse::<u32>().ok())?;
    let hook = {
        let mut hooks = IMPORTED_CHILD_CLOSE_HOOKS.lock().unwrap();
        hooks
            .iter()
            .position(|(child, _)| *child == pid)
            .map(|index| hooks.remove(index).1)
    };
    hook.map(|hook| hook(pin))
}

#[cfg(target_os = "linux")]
fn signal_imported_child(pin: &OwnedFd, signal: rustix::process::Signal) -> rustix::io::Result<()> {
    rustix::process::pidfd_send_signal(pin, signal)
}

#[cfg(target_os = "linux")]
fn imported_child_exited_within(pin: &OwnedFd, bound: Duration) -> bool {
    let deadline = std::time::Instant::now() + bound;
    let mut fds = [filedescriptor::pollfd {
        fd: pin.as_raw_fd(),
        events: filedescriptor::POLLIN,
        revents: 0,
    }];
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match filedescriptor::poll(&mut fds, Some(remaining)) {
            Ok(_) => {
                let exited = filedescriptor::POLLIN | filedescriptor::POLLHUP;
                if fds[0].revents != 0 {
                    return fds[0].revents & exited != 0 && fds[0].revents & !exited == 0;
                }
            }
            Err(filedescriptor::Error::Poll(error))
                if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
    }
}

#[cfg(target_os = "linux")]
fn terminate_imported_child_with<T: Copy>(
    target: T,
    mut signal: impl FnMut(T, rustix::process::Signal),
    mut gone_within: impl FnMut(T, Duration) -> bool,
) -> bool {
    signal(target, rustix::process::Signal::HUP);
    signal(target, rustix::process::Signal::TERM);
    if gone_within(target, IMPORTED_CHILD_EXIT_GRACE) {
        return true;
    }
    signal(target, rustix::process::Signal::KILL);
    gone_within(target, Duration::from_millis(500))
}

enum PtyCommand {
    ProgramStatusReply(program_status_query::Reply),
    Input(Vec<u8>),
    InputSequence { parts: Vec<Vec<u8>>, gap: Duration },
    Resize(PtySize),
    Redraw,
    Kill,
}

/// A tmux pane session's command on its connection's one channel, with the
/// pane it is for.
type PaneCommand = (chan_tmux::PaneId, PtyCommand);

/// Where a session's commands go: the controller thread that owns its PTY,
/// or the gateway thread of the tmux connection whose pane it is, which reads
/// one channel for every pane of the connection.
#[derive(Debug, Clone)]
enum CommandSink {
    Pty(std::sync::mpsc::Sender<PtyCommand>),
    TmuxPane {
        pane: chan_tmux::PaneId,
        tx: std::sync::mpsc::Sender<PaneCommand>,
    },
}

impl CommandSink {
    /// Deliver `command`. A sink whose reader is gone drops it, as a
    /// controller that has returned does.
    fn send(&self, command: PtyCommand) {
        match self {
            CommandSink::Pty(tx) => {
                let _ = tx.send(command);
            }
            CommandSink::TmuxPane { pane, tx } => {
                let _ = tx.send((*pane, command));
            }
        }
    }
}

/// Numbers a tmux connection within one process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TmuxConnectionId(pub u64);

/// How the host mints and drops chan windows for a tmux connection's
/// windows, fills them with tabs for the sessions bound to them, and keeps
/// the connection's record. A connection is named by its control session's
/// id throughout. Every method runs on the registry's drainer with no
/// registry lock held.
pub trait TmuxWindowHook: Send + Sync {
    /// Mint a chan window for a tmux window of `connection`, labelled
    /// `name` (the tmux window's name), and answer its id.
    fn mint(&self, connection: &str, name: &str) -> Option<String>;
    /// Label the chan window `window_id` minted for a tmux window `label`,
    /// the name tmux now gives it, and tell the window's page.
    fn label(&self, window_id: &str, label: &str);
    /// Give `connection` its control window, titled `title`: mint one,
    /// hidden, or mark `existing` as the control window again when the
    /// control session still sits in the window an earlier connection
    /// released. Answers the window's id.
    fn control(&self, connection: &str, title: &str, existing: Option<&str>) -> Option<String>;
    /// Drop a chan window by id.
    fn remove(&self, window_id: &str);
    /// Tell chan window `window_id` to open a tab bound to `session_id`:
    /// delivered to its socket, or parked for its first one.
    fn attach(&self, window_id: &str, session_id: &str);
    /// Tell chan window `window_id` to drop its tab for `session_id`, which
    /// moved to window `to`, without ending the session.
    fn release(&self, window_id: &str, session_id: &str, to: &str);
    /// Tell chan window `window_id` the pane tree it shows: tmux's layout
    /// with each pane's session, delivered to its socket or parked for its
    /// first one, a parked tree replacing an earlier one.
    fn layout(&self, window_id: &str, layout: &serde_json::Value);
    /// The status of `connection`, whose control window is `control_window`,
    /// changed; `control` takes requests of it from outside the registry.
    fn status(
        &self,
        connection: &str,
        control_window: &str,
        status: TmuxConnectionStatus,
        control: TmuxControl,
    );
    /// `connection` ended, its panes ended and its windows removed: its
    /// record goes, and `control_window`, when it has one, is a plain
    /// window again.
    fn ended(&self, connection: &str, control_window: Option<&str>);
}

impl std::fmt::Debug for dyn TmuxWindowHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TmuxWindowHook")
    }
}

/// A handle on a tmux connection's control session for requests from
/// outside the terminal registry (the library's tmux routes). It holds the
/// session weakly, so it never keeps a closed session alive.
#[derive(Clone, Debug)]
pub struct TmuxControl(Weak<Session>);

impl TmuxControl {
    /// A client's request of the connection. `false` when the control
    /// session is gone, and nothing was asked.
    pub fn request(&self, request: TmuxRequest) -> bool {
        match self.0.upgrade() {
            Some(session) => {
                session.tmux_request(request);
                true
            }
            None => false,
        }
    }

    /// A handle on a session that is gone, for a host test of the stores
    /// a handle is kept in.
    #[cfg(test)]
    pub(crate) fn gone() -> Self {
        Self(Weak::new())
    }
}

/// The thread that reads a connection's pane commands and hands each to the
/// control session that holds the connection. It ends with the channel, or
/// with the control session.
fn spawn_tmux_gateway(
    control: std::sync::Weak<Session>,
    rx: std::sync::mpsc::Receiver<PaneCommand>,
) {
    let spawned = std::thread::Builder::new()
        .name("chan-tmux-gateway".into())
        .spawn(move || {
            while let Ok((pane, command)) = rx.recv() {
                let Some(session) = control.upgrade() else {
                    break;
                };
                session.tmux_pane_command(pane, command);
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "tmux gateway thread did not start");
    }
}

/// The tmux connection a pane session belongs to and its pane there. A
/// session with one has no PTY: its output is what tmux reports for the pane
/// and its commands go to the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TmuxPaneRef {
    pub connection: TmuxConnectionId,
    pub pane: chan_tmux::PaneId,
}

/// What a tmux connection gives the registry for a pane session.
#[derive(Debug, Clone)]
pub struct TmuxPaneSpec {
    pub pane: TmuxPaneRef,
    /// What tmux calls the pane, or the label of its id while tmux has
    /// reported no name. The session's tab name is this, settled against the
    /// live names.
    pub name: Option<String>,
    pub group: String,
    pub window_id: Option<String>,
    pub size: PtySize,
}

/// Most pane sessions one registry holds across its tmux connections. Pane
/// sessions have no PTY, so `terminal.session_cap`, which bounds PTYs, does
/// not count them; this bound keeps a connection with many panes from
/// growing the registry without limit.
pub const TMUX_PANE_SESSION_CAP: usize = 256;

/// Terminate and reap a child through the owning handle. A cloned killer can
/// signal from another thread, but only the owner can consume the exit status
/// and release the process-table entry.
fn terminate_child(child: &mut dyn Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Does this client input carry a cursor-position report (`ESC [ <row> ; <col>
/// R`)? Used only to notice that an attached frontend has already answered a
/// DSR query. Deliberately loose: a false positive costs one skipped fallback
/// answer on a session that already has a live frontend forwarding replies.
fn contains_cursor_position_report(data: &[u8]) -> bool {
    let n = data.len();
    for i in 0..n.saturating_sub(2) {
        if data[i] != 0x1b || data[i + 1] != b'[' {
            continue;
        }
        let mut j = i + 2;
        while j < n && (data[j].is_ascii_digit() || data[j] == b';') {
            j += 1;
        }
        if j > i + 2 && j < n && data[j] == b'R' {
            return true;
        }
    }
    false
}

/// Write one input plan to the PTY, flushing each part and pausing `gap`
/// between parts so a following part cannot be coalesced into its predecessor.
/// Shared by the fresh and fdstore-restored controllers so their delivery
/// cannot drift.
///
/// A flush error is as fatal as a write error: the PTY writer is unbuffered,
/// so a failing flush means the fd is already broken and the bytes did not
/// reach the child. Continuing would write a submit chord against a body the
/// agent never received, and the caller's "delivered" acknowledgment would be
/// a lie. Callers tear the session down on `Err`.
fn write_input_parts(
    writer: &mut dyn Write,
    parts: &[Vec<u8>],
    gap: Duration,
    mut sleep: impl FnMut(Duration),
) -> std::io::Result<()> {
    for (index, part) in parts.iter().enumerate() {
        writer.write_all(part)?;
        writer.flush()?;
        if index + 1 < parts.len() {
            sleep(gap);
        }
    }
    Ok(())
}

fn random_session_id() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    mod alt_screen_tests;
    mod control_socket_env_tests;
    mod program_status_tests;
    mod replay_regression_tests;
    mod tmux_connection_tests;
    mod tmux_gate_session_tests;
    mod tmux_pane_session_tests;
    use super::*;
    use chan_shell::{SubmitAgent, SubmitTemplateSource};
    use std::process::Command;

    #[derive(Debug)]
    struct RecordingChild {
        calls: Arc<Mutex<Vec<&'static str>>>,
    }

    #[derive(Debug)]
    struct RecordingKiller(Arc<Mutex<Vec<&'static str>>>);

    impl portable_pty::ChildKiller for RecordingKiller {
        fn kill(&mut self) -> std::io::Result<()> {
            self.0.lock().unwrap().push("clone-kill");
            Ok(())
        }

        fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
            Box::new(Self(self.0.clone()))
        }
    }

    impl portable_pty::ChildKiller for RecordingChild {
        fn kill(&mut self) -> std::io::Result<()> {
            self.calls.lock().unwrap().push("kill");
            Ok(())
        }

        fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
            Box::new(RecordingKiller(self.calls.clone()))
        }
    }

    impl portable_pty::Child for RecordingChild {
        fn try_wait(&mut self) -> std::io::Result<Option<portable_pty::ExitStatus>> {
            Ok(None)
        }

        fn wait(&mut self) -> std::io::Result<portable_pty::ExitStatus> {
            self.calls.lock().unwrap().push("wait");
            Ok(portable_pty::ExitStatus::with_exit_code(0))
        }

        fn process_id(&self) -> Option<u32> {
            Some(1)
        }

        #[cfg(windows)]
        fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
            None
        }
    }

    #[test]
    fn termination_kills_then_waits_on_the_owning_child() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut child = RecordingChild {
            calls: calls.clone(),
        };

        terminate_child(&mut child);

        assert_eq!(*calls.lock().unwrap(), ["kill", "wait"]);
    }

    pub(super) fn built_in_submit(agent: SubmitAgent) -> ResolvedSubmit {
        let template = match agent {
            SubmitAgent::Agy => "\x1b[200~{}\x1b[201~\r",
            SubmitAgent::Claude => "{}\x1b[27;9;13~",
            SubmitAgent::Codex => "\x1b[200~{}\x1b[201~\r",
            SubmitAgent::Gemini => "{}\r",
            SubmitAgent::Kimi => "\x1b[200~{}\x1b[201~\r",
            SubmitAgent::Muse => "\x1b[200~{}\x1b[201~\r",
            SubmitAgent::OpenCode => "\x1b[200~{}\x1b[201~\r",
        };
        ResolvedSubmit {
            agent,
            template: template.to_string(),
            source: SubmitTemplateSource::BuiltIn,
        }
    }

    fn queued_message(
        data: &str,
        submit: Option<ResolvedSubmit>,
        source: QueueSource,
    ) -> QueuedMessage {
        QueuedMessage {
            data: data.to_string(),
            submit,
            source,
            prompt_id: None,
            part: MessagePart::Whole,
        }
    }

    #[derive(Default)]
    struct RecordingWriter {
        writes: Vec<Vec<u8>>,
        flushes: usize,
    }

    impl Write for RecordingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.writes.push(buf.to_vec());
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    #[test]
    fn input_parts_flush_separately_and_sleep_only_between_parts() {
        let mut writer = RecordingWriter::default();
        let parts = vec![b"body".to_vec(), b"chord".to_vec(), b"tail".to_vec()];
        let gap = Duration::from_millis(50);
        let mut sleeps = Vec::new();

        write_input_parts(&mut writer, &parts, gap, |duration| sleeps.push(duration)).unwrap();

        assert_eq!(writer.writes, parts);
        assert_eq!(writer.flushes, 3);
        assert_eq!(sleeps, vec![gap, gap]);
    }

    pub(super) fn test_config(ring_bytes: usize, cap: usize, idle: u64) -> RegistryConfig {
        let tmp = tempfile::tempdir().unwrap();
        let workspace_root = tmp.path().to_path_buf();
        std::mem::forget(tmp);
        RegistryConfig {
            workspace_root,
            mcp_socket_path: None,
            control_socket: ControlSocketEnv::None,
            terminal: TerminalConfig {
                idle_timeout_secs: idle,
                session_cap: cap,
                ring_bytes,
                ..TerminalConfig::default()
            },
        }
    }

    /// `test_config` with program status set on, for the tests of that
    /// feature, so they hold whatever the default is.
    fn status_test_config(ring_bytes: usize, cap: usize, idle: u64) -> RegistryConfig {
        let mut config = test_config(ring_bytes, cap, idle);
        config.terminal.program_status = true;
        config
    }

    fn test_size() -> PtySize {
        PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        }
    }

    #[cfg(unix)]
    fn process_exists(pid: u32) -> bool {
        let Some(pid) = i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        else {
            return false;
        };
        rustix::process::test_kill_process(pid).is_ok()
    }

    #[cfg(windows)]
    fn process_exists(pid: u32) -> bool {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .expect("run tasklist");
        String::from_utf8_lossy(&output.stdout).contains(&pid.to_string())
    }

    #[cfg(any(unix, windows))]
    fn wait_for_process_to_disappear(pid: u32) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while process_exists(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "child pid {pid} still exists after termination"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    fn wait_for_output(handle: &mut AttachHandle, needle: &[u8]) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        // Accumulate rather than testing each event on its own. A PTY may split
        // the marker across two reads, and `try_recv` CONSUMES the event it
        // returns: a per-event check discards both halves and can then never
        // match, failing on the deadline with the marker already delivered.
        // Short reads are exactly what a loaded full-suite run produces, which
        // is why this only ever failed under the whole gate and never alone.
        //
        // Start from `replay`, the other half of the attach contract that
        // `collect_until` also reads. `Session::attach` subscribes `rx` and
        // then, unless the session is on the alternate screen, snapshots the
        // ring into `replay`, so output broadcast before that subscribe can
        // reach this handle only through `replay`. A one-shot command can print
        // its marker while `Registry::create` is still between spawning the
        // child and attaching; if the reader broadcasts it in that gap, reading
        // `rx` alone would wait out the deadline for a marker already in
        // `replay`.
        let mut seen: Vec<u8> = Vec::new();
        for chunk in handle.replay.drain(..) {
            seen.extend_from_slice(&chunk);
        }
        loop {
            while let Ok(event) = handle.rx.try_recv() {
                if let SessionEvent::Output(data) = event {
                    seen.extend_from_slice(&data);
                }
            }
            if contains_subslice(&seen, needle) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "terminal never emitted {:?}",
                String::from_utf8_lossy(needle)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub(super) fn test_session_with_ring(ring_bytes: usize) -> Arc<Session> {
        test_session_with_commands(ring_bytes).0
    }

    pub(super) fn test_session_with_commands(
        ring_bytes: usize,
    ) -> (Arc<Session>, std::sync::mpsc::Receiver<PtyCommand>) {
        test_agent_session(ring_bytes, "test-session", None, None, None, &[])
    }

    /// A fake session with explicit identity and spawn command/env, so the
    /// server-side chord-authority tests can register mixed-agent sessions in
    /// a Registry and observe delivered PTY bytes via the recorded commands.
    fn test_agent_session(
        ring_bytes: usize,
        id: &str,
        tab_name: Option<&str>,
        tab_group: Option<&str>,
        command: Option<&str>,
        env: &[(&str, &str)],
    ) -> (Arc<Session>, std::sync::mpsc::Receiver<PtyCommand>) {
        let (command_tx, command_rx) = std::sync::mpsc::channel();
        let (output_tx, _) = broadcast::channel(BROADCAST_CAP);
        let (write_queue, last_deliver_at, awaiting_gen) = fresh_queue_state();
        let live_metadata = LiveTerminalMetadata {
            name: tab_name.map(str::to_string),
            group: tab_group.unwrap_or(DEFAULT_TERMINAL_GROUP).to_string(),
        };
        let session = Arc::new(Session {
            id: id.to_string(),
            live_metadata: Mutex::new(live_metadata),
            spawn_name: tab_name.map(str::to_string),
            spawn_group: Some(tab_group.unwrap_or(DEFAULT_TERMINAL_GROUP).to_string()),
            window_id: Mutex::new(None),
            pane_id: Mutex::new(None),
            side: Mutex::new(None),
            tab_id: Mutex::new(None),
            generation: 0,
            workspace_root: PathBuf::from("/"),
            spawn_opts: CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: true,
                cwd: None,
                command: command.map(str::to_string),
                profile: None,
                env: env
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            },
            exec_argv: None,
            tmux_pane: None,
            tmux_name: Mutex::new(None),
            tmux_control_window: Mutex::new(None),
            child_pid: None,
            #[cfg(target_os = "linux")]
            child_start_time: None,
            #[cfg(unix)]
            master_fd: None,
            command_tx: CommandSink::Pty(command_tx),
            output_tx,
            lifecycle_tx: watch::channel(None).0,
            pacing: Pacing::new(ring_bytes, 0),
            output: Mutex::new(SessionOutput::new(RingBuffer::new(ring_bytes), true)),
            program_refresh: OnceLock::new(),
            last_activity: AtomicI64::new(now_unix_secs() as i64),
            last_output_at: AtomicI64::new(now_unix_millis()),
            visible_scan: Mutex::new(VisibleScan::default()),
            // Test sessions honor the marker, as a user who turned the switch on;
            // the default itself is pinned by the config tests.
            tmux: Mutex::new(tmux_gate::TmuxGate::new(
                TerminalTmuxConfig {
                    enabled: true,
                    trust: Vec::new(),
                },
                10,
            )),
            #[cfg(unix)]
            tmux_foreground_group: std::sync::atomic::AtomicU32::new(0),
            tmux_work: Mutex::new(VecDeque::new()),
            #[cfg(test)]
            tmux_foreground: Mutex::new(None),
            write_queue,
            last_deliver_at,
            awaiting_gen,
            attach_count: AtomicUsize::new(0),
            detached_at: AtomicI64::new(now_unix_secs() as i64),
            winsize: Mutex::new(test_size()),
            requested_size: Mutex::new(RequestedSize {
                size: test_size(),
                client_sized: false,
            }),
            focus_epoch: AtomicU64::new(0),
            bytes_since_focus: AtomicU64::new(0),
            in_alt_screen: AtomicBool::new(false),
            output_tail: Mutex::new(OpenSequence::None),
            private_modes: Mutex::new(BTreeSet::new()),
            dsr_query_at: AtomicI64::new(0),
            reply_forwarded_at: AtomicI64::new(0),
            dsr_tail: Mutex::new(Vec::new()),
            broadcast: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            #[cfg(target_os = "linux")]
            fdstore_parked: Mutex::new(None),
            #[cfg(target_os = "linux")]
            lossy_restore: None,
            reader_stop: ReaderStop::default(),
            #[cfg(target_os = "linux")]
            reader_wake: Arc::new(ReaderWake::new()),
            exit: Mutex::new(None),
            ended: ChildEnded::default(),
        });
        (session, command_rx)
    }

    /// Register a fake session the way `create` would, so
    /// `enqueue_write_matching` sees it. The write-authority tests need
    /// sessions whose spawn command names an agent WITHOUT spawning that
    /// agent for real.
    fn register_session(registry: &Registry, session: &Arc<Session>) {
        let mut sessions = registry
            .sessions
            .lock()
            .expect("terminal registry poisoned");
        sessions.insert(session.id.clone(), Arc::clone(session));
        registry.apply_program_status(session);
    }

    /// Deliver a session's queue head now: mark its output quiet, then tick
    /// the drainer past the idle threshold.
    fn drain_now(session: &Arc<Session>) {
        let base = now_unix_millis();
        session.last_output_at.store(base, Ordering::Relaxed);
        session.try_drain_batch(base + WRITE_QUEUE_QUIET_MS + 10);
    }

    fn delivered_input(rx: &std::sync::mpsc::Receiver<PtyCommand>) -> Vec<u8> {
        match rx.try_recv().expect("a delivered PTY command") {
            PtyCommand::Input(data) => data,
            PtyCommand::InputSequence { .. } => {
                panic!("expected a single input write, got an input sequence")
            }
            _ => panic!("expected a single input write, got a non-input command"),
        }
    }

    #[test]
    fn agent_submit_delivers_one_newline_ahead_of_the_chord() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let (codex, rx) =
            test_agent_session(1024, "s-codex", Some("@@Agent"), None, Some("codex"), &[]);
        register_session(&registry, &codex);

        let outcome = registry.enqueue_write_matching(
            Some("@@Agent"),
            None,
            "body\n\n",
            Some(SubmitAgent::Codex),
        );
        assert_eq!(outcome.queued, 1);

        drain_now(&codex);
        assert_eq!(delivered_input(&rx), b"\x1b[200~body\n\x1b[201~\r".to_vec());
    }

    #[test]
    fn shell_raw_write_delivers_the_logical_bytes_verbatim() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let (shell, rx) =
            test_agent_session(1024, "s-shell", Some("@@Shell"), None, Some("bash"), &[]);
        register_session(&registry, &shell);

        let outcome = registry.enqueue_write_matching(Some("@@Shell"), None, "body\n\n", None);
        assert_eq!(outcome.queued, 1);

        drain_now(&shell);
        assert_eq!(delivered_input(&rx), b"body\n\n".to_vec());
    }

    /// A message that would end its own bracket, colour the screen and
    /// interrupt, with a line feed between its lines; and the same message
    /// inside a bracketed template.
    const BRACKET_END: &str = "one\x1b[201~; echo injected\nprintf '\x1b[31mred'\x03 last";
    const BRACKET_END_CLEANED: &str = "one [201~; echo injected\nprintf ' [31mred'  last";

    fn closing_brackets(bytes: &[u8]) -> usize {
        bytes.windows(6).filter(|w| w == b"\x1b[201~").count()
    }

    #[test]
    fn a_written_message_cannot_end_a_built_in_bracket_early() {
        for agent in [
            SubmitAgent::Agy,
            SubmitAgent::Codex,
            SubmitAgent::Kimi,
            SubmitAgent::OpenCode,
        ] {
            let registry = Registry::new(test_config(1024, 4, 10));
            let (session, rx) = test_agent_session(
                1024,
                "s-agent",
                Some("@@Agent"),
                None,
                Some(agent.name()),
                &[],
            );
            register_session(&registry, &session);

            let outcome =
                registry.enqueue_write_matching(Some("@@Agent"), None, BRACKET_END, Some(agent));
            assert_eq!(outcome.queued, 1);

            drain_now(&session);
            let bytes = delivered_input(&rx);
            assert_eq!(
                String::from_utf8(bytes.clone()).unwrap(),
                format!("\x1b[200~{BRACKET_END_CLEANED}\n\x1b[201~\r"),
                "{}",
                agent.name()
            );
            assert_eq!(closing_brackets(&bytes), 1, "{}", agent.name());
        }
    }

    #[test]
    fn a_rich_prompt_cannot_end_an_overridden_bracket_early() {
        let (session, rx) =
            test_agent_session(1024, "s-codex", Some("@@Codex"), None, Some("codex"), &[]);
        let overridden = ResolvedSubmit {
            agent: SubmitAgent::Codex,
            template: "\x1b[200~{}\x1b[201~\n".to_string(),
            source: SubmitTemplateSource::Override,
        };
        assert_eq!(
            session.enqueue_prompt(BRACKET_END.to_string(), Some(overridden), Some("p1".into())),
            Some(1)
        );

        drain_now(&session);
        let bytes = delivered_input(&rx);
        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            format!("\x1b[200~{BRACKET_END_CLEANED}\n\x1b[201~\n")
        );
        assert_eq!(closing_brackets(&bytes), 1);
    }

    #[test]
    fn a_claude_message_and_a_raw_write_reach_the_pty_as_written() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let (claude, claude_rx) = test_agent_session(
            1024,
            "s-claude",
            Some("@@Claude"),
            None,
            Some("claude"),
            &[],
        );
        let (shell, shell_rx) =
            test_agent_session(1024, "s-shell", Some("@@Shell"), None, Some("bash"), &[]);
        register_session(&registry, &claude);
        register_session(&registry, &shell);

        let to_claude = registry.enqueue_write_matching(
            Some("@@Claude"),
            None,
            BRACKET_END,
            Some(SubmitAgent::Claude),
        );
        assert_eq!(to_claude.queued, 1);
        let raw = registry.enqueue_write_matching(Some("@@Shell"), None, BRACKET_END, None);
        assert_eq!(raw.queued, 1);

        drain_now(&claude);
        drain_now(&shell);
        assert_eq!(
            delivered_input(&claude_rx),
            format!("{BRACKET_END}\n\x1b[27;9;13~").into_bytes()
        );
        assert_eq!(delivered_input(&shell_rx), BRACKET_END.as_bytes().to_vec());
    }

    // The sender-side chord authority: the agent named in `--submit` picks the
    // delivery bytes for every matched session. Each session's own derivation
    // from spawn command + CHAN_AGENT is still computed, but only to report a
    // disagreement, never to override the request.

    #[test]
    fn the_senders_chord_wins_over_the_targets_own_derivation() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let (codex, rx) =
            test_agent_session(1024, "s-codex", Some("@@T"), None, Some("codex"), &[]);
        register_session(&registry, &codex);

        let outcome =
            registry.enqueue_write_matching(Some("@@T"), None, "poke\n", Some(SubmitAgent::Claude));
        assert_eq!(outcome.queued, 1);
        assert_eq!(outcome.position, Some(1));
        assert_eq!(
            outcome.diverged,
            vec![SubmitDivergence {
                tab: "@@T".into(),
                derived: Some(SubmitAgent::Codex),
            }],
            "the disagreement is reported, naming what the session derives"
        );

        drain_now(&codex);
        assert_eq!(
            delivered_input(&rx),
            b"poke\n\x1b[27;9;13~".to_vec(),
            "the sender's claude chord must win over the target's own codex"
        );
    }

    #[test]
    fn a_kimi_target_still_receives_the_chord_the_sender_named() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let (kimi, rx) = test_agent_session(
            1024,
            "s-kimi",
            Some("@@Kimi"),
            None,
            Some("/home/fiorix/.kimi-code/bin/kimi"),
            &[],
        );
        register_session(&registry, &kimi);
        assert_eq!(
            registry.session_summaries()[0].agent.map(SubmitAgent::name),
            Some("kimi"),
            "terminal list summaries expose the derived Kimi identity"
        );

        let outcome = registry.enqueue_write_matching(
            Some("@@Kimi"),
            None,
            "poke\n",
            Some(SubmitAgent::Claude),
        );
        assert_eq!(outcome.queued, 1);
        assert_eq!(outcome.diverged.len(), 1);
        assert_eq!(
            outcome.diverged[0].derived.map(SubmitAgent::name),
            Some("kimi"),
            "the ack still tells the sender the target was spawned as kimi"
        );

        drain_now(&kimi);
        assert_eq!(delivered_input(&rx), b"poke\n\x1b[27;9;13~".to_vec());
    }

    #[test]
    fn an_agy_target_receives_its_bracketed_chord_end_to_end() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let (agy, rx) = test_agent_session(
            1024,
            "s-agy",
            Some("@@Agy"),
            None,
            Some("/home/fiorix/.local/bin/agy"),
            &[],
        );
        register_session(&registry, &agy);
        assert_eq!(
            registry.session_summaries()[0].agent.map(SubmitAgent::name),
            Some("agy"),
            "terminal list summaries expose the derived Agy identity"
        );

        let outcome =
            registry.enqueue_write_matching(Some("@@Agy"), None, "poke\n", Some(SubmitAgent::Agy));
        assert_eq!(outcome.queued, 1);
        assert_eq!(
            outcome.diverged.len(),
            0,
            "a sender naming the derived agent has nothing to diverge from"
        );

        drain_now(&agy);
        assert_eq!(delivered_input(&rx), b"\x1b[200~poke\n\x1b[201~\r".to_vec());
    }

    // The motivating case for sender authority: a session spawned as a plain
    // shell whose operator then started an agent inside it derives nothing,
    // and nothing can correct that derivation while the session is live. The
    // sender's named chord is the only way to reach it.
    #[test]
    fn a_target_deriving_no_agent_still_gets_the_requested_chord() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let (shell, rx) =
            test_agent_session(1024, "s-shell", Some("@@Sh"), None, Some("bash"), &[]);
        register_session(&registry, &shell);

        let outcome = registry.enqueue_write_matching(
            Some("@@Sh"),
            None,
            "poke\n",
            Some(SubmitAgent::Claude),
        );
        assert_eq!(outcome.queued, 1);
        assert_eq!(
            outcome.diverged,
            vec![SubmitDivergence {
                tab: "@@Sh".into(),
                derived: None,
            }],
            "deriving nothing is reported, so the override stays visible"
        );

        drain_now(&shell);
        assert_eq!(
            delivered_input(&rx),
            b"poke\n\x1b[27;9;13~".to_vec(),
            "the requested claude chord is encoded even with no derived agent"
        );
    }

    #[test]
    fn omitting_submit_still_delivers_raw_text_to_every_target() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let (agent, rx) =
            test_agent_session(1024, "s-claude", Some("@@Raw"), None, Some("claude"), &[]);
        register_session(&registry, &agent);

        let outcome = registry.enqueue_write_matching(Some("@@Raw"), None, "draft: ", None);
        assert_eq!(outcome.queued, 1);
        assert!(
            outcome.diverged.is_empty(),
            "no submit request means nothing to disagree about"
        );

        drain_now(&agent);
        assert_eq!(
            delivered_input(&rx),
            b"draft: ".to_vec(),
            "without --submit the bytes stay raw and park in the compose box"
        );
    }

    #[test]
    fn a_mixed_agent_group_broadcast_encodes_one_chord_for_everyone() {
        let registry = Registry::new(test_config(1024, 8, 10));
        let (claude, rx_claude) = test_agent_session(
            1024,
            "s-claude",
            Some("@@A"),
            Some("alpha"),
            Some("claude"),
            &[],
        );
        let (codex, rx_codex) = test_agent_session(
            1024,
            "s-codex",
            Some("@@B"),
            Some("alpha"),
            Some("codex"),
            &[],
        );
        let (shell, rx_shell) = test_agent_session(
            1024,
            "s-shell",
            Some("@@C"),
            Some("alpha"),
            Some("bash"),
            &[],
        );
        for session in [&claude, &codex, &shell] {
            register_session(&registry, session);
        }

        let outcome =
            registry.enqueue_write_matching(None, Some("alpha"), "poke", Some(SubmitAgent::Claude));
        assert_eq!(outcome.queued, 3);
        assert_eq!(outcome.position, None, "a broadcast reports no position");
        let mut diverged = outcome.diverged;
        diverged.sort_by(|a, b| a.tab.cmp(&b.tab));
        assert_eq!(
            diverged,
            vec![
                SubmitDivergence {
                    tab: "@@B".into(),
                    derived: Some(SubmitAgent::Codex),
                },
                SubmitDivergence {
                    tab: "@@C".into(),
                    derived: None,
                },
            ],
            "both mismatched members are named so the cost of one chord is visible"
        );

        for session in [&claude, &codex, &shell] {
            drain_now(session);
        }
        let delivered = [
            delivered_input(&rx_claude),
            delivered_input(&rx_codex),
            delivered_input(&rx_shell),
        ];
        let claude_bytes = b"poke\n\x1b[27;9;13~".to_vec();
        assert_eq!(delivered[0], claude_bytes);
        assert_eq!(delivered[1], claude_bytes);
        assert_eq!(delivered[2], claude_bytes);
        assert!(
            delivered[0] == delivered[1] && delivered[1] == delivered[2],
            "one chord per command: a mixed group is targeted per session instead"
        );
    }

    #[test]
    fn chan_agent_spawn_env_wins_over_the_spawn_command() {
        let registry = Registry::new(test_config(1024, 8, 10));
        // bash + CHAN_AGENT=codex: the env override names the agent.
        let (env_codex, rx_codex) = test_agent_session(
            1024,
            "s-env-codex",
            Some("@@E1"),
            None,
            Some("bash"),
            &[("CHAN_AGENT", "codex")],
        );
        // codex + CHAN_AGENT=claude: the env override beats the command sniff.
        let (env_claude, rx_claude) = test_agent_session(
            1024,
            "s-env-claude",
            Some("@@E2"),
            None,
            Some("codex"),
            &[("CHAN_AGENT", "claude")],
        );
        register_session(&registry, &env_codex);
        register_session(&registry, &env_claude);

        let outcome =
            registry.enqueue_write_matching(Some("@@E1"), None, "poke", Some(SubmitAgent::Codex));
        assert_eq!(outcome.queued, 1);
        assert!(outcome.diverged.is_empty(), "requested matches derived");
        let outcome =
            registry.enqueue_write_matching(Some("@@E2"), None, "poke", Some(SubmitAgent::Claude));
        assert_eq!(outcome.queued, 1);
        assert!(outcome.diverged.is_empty(), "requested matches derived");

        drain_now(&env_codex);
        drain_now(&env_claude);
        assert_eq!(
            delivered_input(&rx_codex),
            b"\x1b[200~poke\n\x1b[201~\r".to_vec()
        );
        assert_eq!(delivered_input(&rx_claude), b"poke\n\x1b[27;9;13~".to_vec());
    }

    /// Collect a session's output until `needle` appears or `timeout` elapses.
    ///
    /// Reads BOTH halves of the attach contract. [`Session::attach`] subscribes
    /// `rx` and snapshots whatever the ring already holds into `replay`, so
    /// output produced before the subscribe exists only in `replay`. A session
    /// created with a one-shot `command` can run to completion before
    /// `Registry::create` reaches its `attach`, which puts the whole of that
    /// command's output on the replay side; draining `rx` alone then reads back
    /// empty rather than wrong. The serving path honours both halves the same
    /// way (`chan-server`'s terminal attach replays before streaming).
    // Gated with every caller: each drives the session through a POSIX shell.
    #[cfg(unix)]
    async fn collect_until(session: &mut AttachHandle, needle: &str, timeout: Duration) -> String {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut out = String::new();
        for chunk in session.replay.drain(..) {
            out.push_str(&String::from_utf8_lossy(&chunk));
        }
        loop {
            if out.contains(needle) || tokio::time::Instant::now() >= deadline {
                return out;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, session.rx.recv()).await {
                Ok(Ok(SessionEvent::Output(data))) => out.push_str(&String::from_utf8_lossy(&data)),
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => return out,
            }
        }
    }

    /// Pins the half of the attach contract that is easy to drop: output the
    /// ring already holds reaches a fresh attach through `replay`, never
    /// through `rx`.
    ///
    /// Ordering is deterministic rather than raced. The first handle drives its
    /// output with `send_input`, which necessarily follows its own attach, so
    /// the bytes are provably in the ring before the second handle subscribes.
    /// The second collect can therefore only succeed by reading `replay`, which
    /// is exactly what a create whose one-shot command outran its attach
    /// depends on.
    // The harness types POSIX printf into the session; the Windows default
    // shell is PowerShell, so on that runner this tests the shell mismatch
    // rather than the ring replay.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fresh_attach_reads_output_the_ring_already_holds() {
        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        let mut first = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let id = first.id().to_string();

        first.send_input(b"printf 'RINGED=<%s>\\n' ok\n");
        let live = collect_until(&mut first, "RINGED=<ok>", Duration::from_secs(5)).await;
        assert!(
            live.contains("RINGED=<ok>"),
            "the shell never produced the marker: {live:?}"
        );

        let mut second = registry.attach(&id, Some(0)).unwrap();
        let replayed = collect_until(&mut second, "RINGED=<ok>", Duration::from_secs(2)).await;
        assert!(
            replayed.contains("RINGED=<ok>"),
            "a fresh attach dropped the replay half of the contract: {replayed:?}"
        );

        registry.close(&id, CloseReason::Explicit);
    }

    // LC_ALL is the highest-precedence locale category, so when it is present
    // in the requested map the helper never consults the (test-host-dependent)
    // process environment; these cases stay deterministic.
    // On Windows a caller's locale keys are matched as the child matches
    // them, so a lowercase `lc_all` is the child's LC_ALL. The requested
    // value is found before the process environment, which keeps this
    // deterministic.
    #[test]
    fn a_caller_s_locale_key_is_found_as_the_windows_child_finds_it() {
        let utf8 = |key: &str, value: &str, ignore_case: bool| {
            let env = BTreeMap::from([(key.to_string(), value.to_string())]);
            platform::locale_selects_utf8_on(&env, ignore_case)
        };
        assert!(utf8("lc_all", "C.UTF-8", true));
        assert!(!utf8("lc_all", "C", true));
        assert!(utf8("LC_ALL", "C.UTF-8", false));
    }

    #[test]
    fn locale_selects_utf8_honors_lc_all_codeset() {
        let utf8 = |v: &str| {
            let mut env = BTreeMap::new();
            env.insert("LC_ALL".to_string(), v.to_string());
            locale_selects_utf8(&env)
        };
        assert!(utf8("en_US.UTF-8"));
        assert!(utf8("C.UTF-8"));
        assert!(utf8("en_GB.utf8"));
        assert!(!utf8("C"));
        assert!(!utf8("POSIX"));
        assert!(!utf8("en_US.ISO8859-1"));
    }

    #[test]
    fn activity_counter_tracks_output_since_focus() {
        let session = test_session_with_ring(1024);

        session.record_output(b"background");
        assert_eq!(session.bytes_since_focus(), 10);

        session.set_focused(true);
        assert_eq!(session.bytes_since_focus(), 0);

        session.record_output(b"visible");
        assert_eq!(session.bytes_since_focus(), 0);

        session.set_focused(false);
        session.record_output(b"hidden");
        assert_eq!(session.bytes_since_focus(), 6);
    }

    #[test]
    fn activity_counter_ignores_ansi_and_control_only_writes() {
        let session = test_session_with_ring(1024);

        session.record_output(b"\x1b[?25l\x1b[?25h\x1b[31m\x1b[0m\r\n\t \x07");
        session.record_output(b"\x1b]0;chan\x07");
        session.record_output(b"\x1b]2;title\x1b\\");

        assert_eq!(session.bytes_since_focus(), 0);
    }

    #[test]
    fn activity_counter_counts_plain_visible_text() {
        let session = test_session_with_ring(1024);

        session.record_output(b"echo hello\n");

        assert_eq!(session.bytes_since_focus(), 9);
    }

    #[test]
    fn activity_counter_counts_visible_text_inside_ansi_writes() {
        let session = test_session_with_ring(1024);

        session.record_output(b"\x1b[32mhello\x1b[0m\r\n");

        assert_eq!(session.bytes_since_focus(), 5);
    }

    #[tokio::test]
    async fn activity_event_fires_on_first_unfocused_output_and_clears_on_focus() {
        let session = test_session_with_ring(1024);
        let mut attached = session.clone().attach(Some(0));

        session.record_output(b"one");
        let event = tokio::time::timeout(Duration::from_secs(1), attached.rx.recv())
            .await
            .expect("activity event")
            .expect("activity frame");
        assert!(matches!(
            event,
            SessionEvent::Activity {
                bytes_since_focus: 3
            }
        ));

        session.record_output(b"two");
        let event = tokio::time::timeout(Duration::from_secs(1), attached.rx.recv())
            .await
            .expect("output event")
            .expect("output frame");
        assert!(matches!(event, SessionEvent::Output(_)));

        session.set_focused(true);
        loop {
            let event = tokio::time::timeout(Duration::from_secs(1), attached.rx.recv())
                .await
                .expect("focus clear event")
                .expect("focus clear frame");
            if matches!(
                event,
                SessionEvent::Activity {
                    bytes_since_focus: 0
                }
            ) {
                break;
            }
        }
    }

    #[test]
    fn ring_overflow_reports_missed_bytes() {
        let mut ring = RingBuffer::new(5);
        ring.push(b"abc", ScreenMark::default());
        ring.push(b"def", ScreenMark::default());
        let (replay, missed) = ring.snapshot_since(Some(0));
        assert_eq!(missed, 3);
        assert_eq!(replay.concat(), b"def");
    }

    fn start_alt_screen(ring: &RingBuffer) -> Option<Option<bool>> {
        ring.start_screen().map(|mark| mark.alt_screen)
    }

    #[test]
    fn an_oversized_write_marks_the_screen_where_the_ring_cuts_it() {
        let mut ring = RingBuffer::new(16);
        let on = |alt_screen| ScreenMark {
            alt_screen: Some(alt_screen),
            partial: OpenSequence::None,
        };
        ring.push(
            &[b"\x1b[?1049h".as_slice(), &[b'x'; 20]].concat(),
            on(false),
        );
        assert_eq!(
            start_alt_screen(&ring),
            Some(Some(true)),
            "the bytes the ring drops switch to the alternate screen"
        );
        // A cut inside a switch leaves it begun at the ring's first byte.
        ring.push(
            &[[b'x'; 10].as_slice(), b"\x1b[?1049l", &[b'y'; 10]].concat(),
            on(true),
        );
        let mark = ring.start_screen().expect("a held chunk").clone();
        assert_eq!(
            (mark.alt_screen, mark.partial),
            (Some(true), OpenSequence::Csi),
            "the mark holds the switch the cut began"
        );
        let (replay, _) = ring.snapshot_since(None);
        assert_eq!(
            replay_start_screen(&mark, &replay),
            Some(false),
            "a switch the cut began counts as made at the ring's first byte"
        );
    }

    #[test]
    fn a_switch_the_replay_holds_whole_after_the_cut_one_aborts_is_the_views_own() {
        let normal = ScreenMark {
            alt_screen: Some(false),
            partial: OpenSequence::None,
        };
        // The ring cuts inside a private-mode CSI, and an ESC aborts it and
        // begins a switch the replay holds whole: at the ring's first byte,
        // after another parameter digit, or after a C0 control the core
        // passes over there. The view parses that switch itself, so the
        // screen at the ring's first byte is the mark's.
        for before_escape in [b"".as_slice(), b"0", b"\r"] {
            let kept = [
                before_escape,
                b"\x1b[?1049h",
                &[b'y'; 8][before_escape.len()..],
            ]
            .concat();
            let mut ring = RingBuffer::new(16);
            ring.push(&[b"xx\x1b[?10".as_slice(), &kept].concat(), normal.clone());
            let (replay, _) = ring.snapshot_since(None);
            assert_eq!(
                replay.concat(),
                kept,
                "fixture: the ring cuts after `ESC[?10`"
            );
            let mark = ring.start_screen().expect("a held chunk");
            assert_eq!(
                (mark.alt_screen, mark.partial),
                (
                    Some(false),
                    OpenSequence::Params(Params {
                        value: 10,
                        digits: true,
                        ..Params::default()
                    })
                ),
                "fixture: the mark holds the switch the cut began"
            );
            assert_eq!(
                replay_start_screen(mark, &replay),
                Some(false),
                "a switch the replay holds whole after {:?} is the view's own, not one made at \
                 the ring's first byte",
                String::from_utf8_lossy(before_escape)
            );
        }
    }

    #[test]
    fn an_oversized_write_marks_a_full_reset_where_the_ring_cuts_it() {
        let alt = ScreenMark {
            alt_screen: Some(true),
            partial: OpenSequence::None,
        };
        // The bytes the ring drops hold the program's RIS whole.
        let mut ring = RingBuffer::new(16);
        ring.push(&[b"xx\x1bc".as_slice(), &[b'y'; 16]].concat(), alt.clone());
        assert_eq!(
            start_alt_screen(&ring),
            Some(Some(false)),
            "the bytes the ring drops reset the terminal to the normal screen"
        );
        // A cut between RIS's ESC and its `c`, also with a C0 control the
        // core passes over between them, leaves the reset begun at the
        // ring's first byte.
        for start in [b"\x1b".as_slice(), b"\x1b\r"] {
            let mut ring = RingBuffer::new(16);
            ring.push(
                &[b"xx".as_slice(), start, b"c", &[b'y'; 15]].concat(),
                alt.clone(),
            );
            let mark = ring.start_screen().expect("a held chunk").clone();
            assert_eq!(
                (mark.alt_screen, mark.partial),
                (Some(true), OpenSequence::Escape),
                "the mark holds the reset the cut began"
            );
            let (replay, _) = ring.snapshot_since(None);
            assert_eq!(
                replay_start_screen(&mark, &replay),
                Some(false),
                "a reset the cut began after {start:?} counts as made at the ring's first byte"
            );
        }
    }

    // Every ring chunk keeps the tracker's mark at its first byte, so what
    // the mark carries for an open sequence is bounded by its type: no
    // allocation, whatever the sequence's length, and a fixed size.
    #[test]
    fn a_chunk_mark_carries_no_allocation_and_a_fixed_size() {
        assert!(
            !std::mem::needs_drop::<ScreenMark>(),
            "a chunk's mark owns no allocation"
        );
        assert!(
            std::mem::size_of::<ScreenMark>() <= 64,
            "a chunk's mark is {} bytes",
            std::mem::size_of::<ScreenMark>()
        );
        assert_eq!(
            std::mem::size_of::<OpenSequence>(),
            52,
            "the open sequence's size, which its doc and the crate's design notes state"
        );
    }

    /// The start of a switch to the normal screen of 24 parameters,
    /// `?1000;1007;...;1049l`, cut before its last `49l` and 120 bytes long.
    fn a_long_switch_begun() -> Vec<u8> {
        format!("\x1b[?1000;{}10", "1007;".repeat(22)).into_bytes()
    }

    #[test]
    fn an_oversized_write_marks_a_switch_with_a_control_where_the_ring_cuts_it() {
        let alt = ScreenMark {
            alt_screen: Some(true),
            ..ScreenMark::default()
        };
        // A cut after a C0 control or a DEL the core passes over inside a
        // switch, or 120 bytes into a switch of 24 parameters, leaves the
        // switch begun at the ring's first byte.
        let long = a_long_switch_begun();
        let cuts: [&[u8]; 5] = [
            b"\x1b\r[?10",
            b"\x1b[\r?10",
            b"\x1b[?10\r",
            b"\x1b[?10\x7f",
            &long,
        ];
        for begun in cuts {
            let mut ring = RingBuffer::new(16);
            ring.push(
                &[b"xx".as_slice(), begun, b"49l", &[b'y'; 13]].concat(),
                alt.clone(),
            );
            let (replay, _) = ring.snapshot_since(None);
            assert_eq!(
                replay.concat(),
                [b"49l".as_slice(), &[b'y'; 13]].concat(),
                "fixture: the ring cuts after {:?}",
                String::from_utf8_lossy(begun)
            );
            let mark = ring.start_screen().expect("a held chunk");
            assert_eq!(
                replay_start_screen(mark, &replay),
                Some(false),
                "a switch the cut began with {:?} counts as made at the ring's first byte",
                String::from_utf8_lossy(begun)
            );
        }
    }

    #[test]
    fn a_restored_ring_whose_capacity_cut_a_switch_with_a_control_counts_it_as_made() {
        for begun in [b"\x1b[?10\r".to_vec(), a_long_switch_begun()] {
            let cut = [b"\x1b[?1049h".as_slice(), &[b'a'; 90], &begun].concat();
            let mut kept = b"49lBETWEEN_TUIS\r\n".to_vec();
            kept.resize(64, b't');
            let ring = RingBuffer::new_with_replay(64, 1000, &[cut, kept.clone()].concat(), false);
            let (replay, _) = ring.snapshot_since(None);
            assert_eq!(
                replay.concat(),
                kept,
                "fixture: the ring starts inside the switch"
            );
            let mark = ring.start_screen().expect("the ring holds bytes");
            assert_eq!(
                replay_start_screen(mark, &replay),
                Some(false),
                "a switch the capacity cut began with {:?} counts as made at the ring's first byte",
                String::from_utf8_lossy(&begun)
            );
        }
    }

    #[test]
    fn a_restored_ring_that_switches_no_screen_starts_on_the_screen_it_leaves() {
        for alt_screen in [false, true] {
            let ring = RingBuffer::new_with_replay(1024, 40, b"$ ls\r\nfile\r\n", alt_screen);
            assert_eq!(start_alt_screen(&ring), Some(Some(alt_screen)));
        }
    }

    #[test]
    fn a_restored_ring_knows_no_screen_before_its_first_switch() {
        let read = PTY_READ_BYTES;
        let replay = [
            vec![b'a'; read],
            b"\x1b[?1049h".to_vec(),
            vec![b'b'; read - 8],
            vec![b'c'; read],
        ]
        .concat();
        let mut ring = RingBuffer::new_with_replay(3 * read, replay.len() as u64, &replay, true);
        assert_eq!(
            start_alt_screen(&ring),
            Some(None),
            "nothing says which screen the bytes before the first switch were on"
        );
        let alt = ScreenMark {
            alt_screen: Some(true),
            partial: OpenSequence::None,
        };
        ring.push(&vec![b'd'; read], alt.clone());
        assert_eq!(
            start_alt_screen(&ring),
            Some(None),
            "the read that holds the switch starts before it"
        );
        ring.push(&vec![b'e'; read], alt);
        assert_eq!(
            start_alt_screen(&ring),
            Some(Some(true)),
            "past the first switch, the switches tell"
        );
    }

    #[test]
    fn a_restored_ring_reads_the_switches_its_capacity_cut() {
        // The bytes cut to fit the ring leave the alternate screen, and the
        // bytes kept enter it again.
        let cut = [b"\x1b[?1049l".as_slice(), &[b'a'; 92]].concat();
        let kept = [b"BETWEEN_TUIS\r\n\x1b[?1049h".as_slice(), &[b't'; 42]].concat();
        let ring = RingBuffer::new_with_replay(64, 500, &[cut, kept.clone()].concat(), true);
        assert_eq!(
            ring.snapshot_since(None).0.concat(),
            kept,
            "fixture: the ring keeps the last 64 bytes"
        );
        assert_eq!(
            start_alt_screen(&ring),
            Some(Some(false)),
            "the switch the cut took says which screen the kept bytes start on"
        );
    }

    #[test]
    fn a_restored_ring_whose_capacity_cut_a_switch_counts_it_as_made() {
        let cut = [&[b'a'; 95][..], b"\x1b[?10"].concat();
        let kept = [b"49lBETWEEN_TUIS\r\n\x1b[?1049h".as_slice(), &[b't'; 39]].concat();
        let ring = RingBuffer::new_with_replay(64, 500, &[cut, kept.clone()].concat(), true);
        let (replay, _) = ring.snapshot_since(None);
        assert_eq!(
            replay.concat(),
            kept,
            "fixture: the ring starts inside the switch"
        );
        let mark = ring.start_screen().expect("the ring holds bytes");
        assert_eq!(
            replay_start_screen(mark, &replay),
            Some(false),
            "a switch the capacity cut began counts as made at the ring's first byte, as one \
             the live ring's start cut does"
        );
    }

    #[test]
    fn a_restored_ring_reads_a_full_reset_its_capacity_cut() {
        // The bytes cut to fit the ring enter the alternate screen and then
        // reset the terminal, and the bytes kept are drawn after the reset.
        let cut = [b"\x1b[?1049h".as_slice(), &[b'a'; 90], b"\x1bc"].concat();
        let kept = [b"BETWEEN_TUIS\r\n".as_slice(), &[b't'; 50]].concat();
        let ring = RingBuffer::new_with_replay(64, 500, &[cut, kept.clone()].concat(), false);
        assert_eq!(
            ring.snapshot_since(None).0.concat(),
            kept,
            "fixture: the ring keeps the last 64 bytes"
        );
        assert_eq!(
            start_alt_screen(&ring),
            Some(Some(false)),
            "the reset the cut took says the kept bytes start on the normal screen"
        );
    }

    #[test]
    fn a_restored_ring_whose_capacity_cut_a_full_reset_counts_it_as_made() {
        let cut = [b"\x1b[?1049h".as_slice(), &[b'a'; 91], b"\x1b"].concat();
        let kept = [b"cBETWEEN_TUIS\r\n".as_slice(), &[b't'; 49]].concat();
        let ring = RingBuffer::new_with_replay(64, 500, &[cut, kept.clone()].concat(), false);
        let (replay, _) = ring.snapshot_since(None);
        assert_eq!(
            replay.concat(),
            kept,
            "fixture: the ring starts inside the reset"
        );
        let mark = ring.start_screen().expect("the ring holds bytes");
        assert_eq!(
            replay_start_screen(mark, &replay),
            Some(false),
            "a reset the capacity cut began counts as made at the ring's first byte, as a \
             switch does"
        );
    }

    #[test]
    fn a_restored_ring_knows_no_screen_before_its_first_full_reset() {
        // The restored bytes switch no screen, but a full reset ends them on
        // the normal screen whichever screen they began on.
        let read = PTY_READ_BYTES;
        let replay = [
            vec![b'a'; read],
            b"\x1bc".to_vec(),
            vec![b'b'; read - 2],
            vec![b'c'; read],
        ]
        .concat();
        let mut ring = RingBuffer::new_with_replay(3 * read, replay.len() as u64, &replay, false);
        assert_eq!(
            start_alt_screen(&ring),
            Some(None),
            "nothing says which screen the bytes before the reset were on"
        );
        let normal = ScreenMark {
            alt_screen: Some(false),
            partial: OpenSequence::None,
        };
        ring.push(&vec![b'd'; read], normal.clone());
        assert_eq!(
            start_alt_screen(&ring),
            Some(None),
            "the read that holds the reset starts before it"
        );
        ring.push(&vec![b'e'; read], normal);
        assert_eq!(
            start_alt_screen(&ring),
            Some(Some(false)),
            "past the reset, the reset tells"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_lossy_generation_passes_the_previous_one_and_the_clock_and_never_repeats() {
        let clock = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros() as u64;
        let first = mint_lossy_generation(5);
        let second = mint_lossy_generation(5);
        assert!(first >= clock, "{first} is behind the clock's {clock}");
        assert!(second > first, "{second} repeats or precedes {first}");
        let ahead = clock + 3_600_000_000;
        assert!(mint_lossy_generation(ahead) > ahead);
        assert!(clock < 1 << 53, "the SPA cannot hold {clock} exactly");
    }

    #[test]
    fn restored_ring_replays_preserved_history_without_false_missed_bytes() {
        let ring = RingBuffer::new_with_replay(1024, 6, b"abcdef", false);

        let (replay, missed) = ring.snapshot_since(Some(0));

        assert_eq!(missed, 0);
        assert_eq!(replay.concat(), b"abcdef");
        assert_eq!(ring.end_seq(), 6);
    }

    #[test]
    fn restored_ring_keeps_sequence_coordinates_when_replay_is_truncated() {
        let ring = RingBuffer::new_with_replay(4, 10, b"abcdef", false);

        let (replay, missed) = ring.snapshot_since(Some(0));

        assert_eq!(missed, 6);
        assert_eq!(replay.concat(), b"cdef");
        assert_eq!(ring.end_seq(), 10);
    }

    #[test]
    fn restored_ring_keeps_a_position_inside_the_window_past_its_first_eviction() {
        let cap = 4 * PTY_READ_BYTES;
        let replay: Vec<u8> = (0..cap).map(|i| (i % 251) as u8).collect();
        let end = replay.len() as u64;
        let mut ring = RingBuffer::new_with_replay(cap, end, &replay, false);
        let inside_window = end - cap as u64 / 2;

        ring.push(b"x", ScreenMark::default());

        let (tail, missed) = ring.snapshot_since(Some(inside_window));
        assert_eq!(missed, 0, "one push past capacity evicts one read's worth");
        let mut expected = replay[inside_window as usize..].to_vec();
        expected.push(b'x');
        assert_eq!(tail.concat(), expected);
    }

    #[test]
    fn restored_ring_keeps_its_whole_capacity_from_a_longer_tail() {
        let cap = PTY_READ_BYTES + 10;
        let replay: Vec<u8> = (0..2 * PTY_READ_BYTES).map(|i| (i % 251) as u8).collect();
        let end = replay.len() as u64;

        let ring = RingBuffer::new_with_replay(cap, end, &replay, false);

        let (tail, missed) = ring.snapshot_since(Some(0));
        assert_eq!(missed, end - cap as u64);
        assert_eq!(tail.concat(), replay[replay.len() - cap..]);
    }

    #[test]
    fn restored_ring_without_replay_reports_pre_import_bytes_as_missed() {
        let ring = RingBuffer::new_with_replay(1024, 552, b"", false);

        let (replay, missed) = ring.snapshot_since(Some(0));

        assert_eq!(missed, 552);
        assert!(replay.is_empty());
        assert_eq!(ring.end_seq(), 552);
    }

    // Which source a restored ring comes from: the parked ring file when it
    // reads back intact and ends at or past the manifest's `seq`, else the
    // manifest's `seq` and tail, with a usable file reset to mirror that ring.
    // The terminal state comes from the same source as the bytes, and the
    // restore may end behind the session when the file marks a stop or when
    // the manifest wins without being the seal's final write. Such a restore
    // leaves the file marked stopped until its generation is committed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_restored_ring_takes_the_ring_file_only_when_sound_and_current() {
        use std::os::unix::fs::FileExt;
        let stream: Vec<u8> = (0..200u32).map(|i| b'a' + (i % 26) as u8).collect();
        let parked = |bytes: &[u8]| {
            let mut file = RingFile::create(64).unwrap();
            file.append(0, bytes).unwrap();
            let fd = file.shared_file().as_fd().try_clone_to_owned().unwrap();
            (file, fd)
        };
        let reopen = |file: &RingFile| {
            let fd = file.shared_file().as_fd().try_clone_to_owned().unwrap();
            let mut file = RingFile::adopt(fd).unwrap();
            let read = file.read().unwrap();
            (read, file)
        };
        let reread = |file: &RingFile| reopen(file).0;
        let held = |ring: &RingBuffer| ring.snapshot_since(Some(0)).0.concat();
        // The manifest: `seq` 180, a 30-byte tail and the state vim left.
        let (seq, tail) = (180, &stream[150..180]);
        let vim = TerminalState {
            alt_screen: true,
            private_modes: [1000, 1006].into(),
        };
        let restore = |fd: Option<OwnedFd>, sealed: bool| {
            let source = RestoreSource {
                seq,
                tail,
                state: vim.clone(),
                sealed,
            };
            restored_ring(1024, "s", source, fd)
        };

        // The file ends past the manifest, as after a crash: the file wins,
        // with the state published beside its bytes, and ends where the
        // session did.
        let (mut file, fd) = parked(&stream);
        file.publish_state(&TerminalState::default(), false)
            .unwrap();
        let restored = restore(Some(fd), false);
        assert_eq!(restored.ring.end_seq(), 200);
        assert_eq!(held(&restored.ring), &stream[136..]);
        assert!(restored.ring.is_mirrored());
        assert_eq!(restored.state, TerminalState::default());
        assert!(!restored.behind);

        // The file ends at the manifest, as after a graceful restart.
        let (_file, fd) = parked(&stream[..180]);
        let restored = restore(Some(fd), true);
        assert_eq!(restored.ring.end_seq(), 180);
        assert_eq!(held(&restored.ring), &stream[116..180]);
        assert!(!restored.behind);

        // The file's writer stopped mirroring after a failed write: the file
        // wins, the restore may end behind the session, and the file keeps
        // the mark while this process mirrors into it.
        let (mut file, fd) = parked(&stream);
        file.publish_state(&TerminalState::default(), true).unwrap();
        let restored = restore(Some(fd), true);
        assert_eq!(restored.ring.end_seq(), 200);
        assert!(restored.behind);
        assert!(reopen(&file).1.stopped());

        // A header in the stateless format: the bytes from the file, the
        // state from the manifest, and the header brought to the format that
        // carries it.
        let (file, fd) = parked(&stream);
        file.shared_file()
            .write_all_at(&1u32.to_le_bytes(), 8)
            .unwrap();
        let restored = restore(Some(fd), false);
        assert_eq!(restored.ring.end_seq(), 200);
        assert_eq!(restored.state, vim);
        assert!(!restored.behind);
        assert_eq!(reopen(&file).1.terminal_state(), Some(vim.clone()));

        // The file ends behind the manifest (a write to it failed): the
        // manifest wins, and the file mirrors the manifest's ring from here.
        let (file, fd) = parked(&stream[..170]);
        let restored = restore(Some(fd), false);
        let ring = &restored.ring;
        assert_eq!((ring.end_seq(), held(ring)), (180, tail.to_vec()));
        assert!(ring.is_mirrored());
        assert_eq!(reread(&file), (180, tail.to_vec()));
        assert_eq!(restored.state, vim);
        assert!(restored.behind, "a manifest that is not the final write");
        assert!(
            reopen(&file).1.stopped(),
            "the reset keeps the restore marked"
        );

        // The file's header cannot be trusted: the manifest wins the same way.
        let (file, fd) = parked(&stream);
        file.shared_file().write_all_at(b"NOTARING", 0).unwrap();
        let restored = restore(Some(fd), true);
        let ring = &restored.ring;
        assert_eq!((ring.end_seq(), held(ring)), (180, tail.to_vec()));
        assert_eq!(reread(&file), (180, tail.to_vec()));
        assert!(!restored.behind, "the seal's final write");
        assert!(!reopen(&file).1.stopped());

        // No file beside the PTY (a partial store, an older manifest).
        let restored = restore(None, false);
        let ring = &restored.ring;
        assert_eq!((ring.end_seq(), held(ring)), (180, tail.to_vec()));
        assert!(!ring.is_mirrored());
        assert!(restored.behind);
    }

    // Windows keys ignore ASCII case, so the validator refuses a caller's
    // `chan_mcp_socket` there and the PATH layering finds a caller's `Path`.
    #[test]
    fn env_keys_match_ignoring_ascii_case_where_the_child_does() {
        assert!(is_chan_spawn_env_key_on("chan_mcp_socket", true));
        assert!(!is_chan_spawn_env_key_on("chan_mcp_socket", false));
        assert!(chan_overrides_spawn_env_on(
            "Chan_Tab_Name",
            "@@Worker",
            Some("@@Lead"),
            true
        ));
        assert!(!chan_overrides_spawn_env_on(
            "Chan_Tab_Name",
            "@@Lead",
            Some("@@Lead"),
            true
        ));
        let env = BTreeMap::from([("Path".to_string(), r"C:\tools".to_string())]);
        assert_eq!(
            env_value(&env, "PATH", true).map(String::as_str),
            Some(r"C:\tools")
        );
        assert_eq!(env_value(&env, "PATH", false), None);
    }

    // On Windows portable-pty folds keys with Unicode lowercasing, so a key
    // spelled with a KELVIN SIGN is the variable chan's own key names there.
    #[test]
    fn a_key_the_windows_child_folds_onto_chan_s_is_chan_s() {
        assert!(
            is_chan_spawn_env_key_on("CHAN_MCP_SOC\u{212A}ET", true),
            "a key the child folds onto CHAN_MCP_SOCKET passes the validator"
        );
        assert!(!is_chan_spawn_env_key_on("CHAN_MCP_SOC\u{212A}ET", false));
    }

    // portable-pty keeps the later of two keys that fold alike, and the spawn
    // applies a caller's entries in the map's order, so the child gets the
    // value of the later spelling.
    #[test]
    fn the_later_of_two_spellings_is_the_windows_child_s_value() {
        let env = BTreeMap::from([
            ("PATH".to_string(), r"C:\first".to_string()),
            ("Path".to_string(), r"C:\later".to_string()),
        ]);
        assert_eq!(
            env_value(&env, "PATH", true).map(String::as_str),
            Some(r"C:\later"),
            "the child keeps the later of PATH and Path"
        );
        assert_eq!(
            env_value(&env, "PATH", false).map(String::as_str),
            Some(r"C:\first")
        );
    }

    #[test]
    fn scrollback_flattens_the_whole_ring() {
        let session = test_session_with_ring(1024);
        session.record_output(b"hello\n");
        session.record_output(b"world\n");
        // The full ring, in order, raw bytes and all.
        assert_eq!(session.scrollback(), b"hello\nworld\n");
    }

    #[test]
    fn scrollback_matching_selects_exactly_the_named_tab() {
        let registry = Registry::new(test_config(4096, 4, 60));
        let handle = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: Some("@@Alice".into()),
                tab_group: None,
                window_id: None,
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        // One session owns the tab name; a different name matches none. The
        // count is what the control socket's single-match policy gates on.
        assert_eq!(registry.scrollback_matching("@@Alice").len(), 1);
        assert!(registry.scrollback_matching("@@Nope").is_empty());
        registry.close(handle.id(), CloseReason::Explicit);
    }

    #[test]
    fn write_queue_enqueue_bounds_at_cap() {
        let session = test_session_with_ring(1024);
        for i in 1..=WRITE_QUEUE_CAP {
            assert_eq!(
                session.enqueue_cs_write("x".into(), None),
                Some(i),
                "position grows"
            );
        }
        assert_eq!(
            session.enqueue_cs_write("x".into(), None),
            None,
            "rejected at cap"
        );
    }

    #[test]
    fn notification_batch_format_preserves_order_utf8_newlines_and_empty_messages() {
        let submit = built_in_submit(SubmitAgent::Codex);
        let messages = [
            queued_message(
                "first\ninside\n\n",
                Some(submit.clone()),
                QueueSource::CsWrite,
            ),
            queued_message("snowman ☃", Some(submit.clone()), QueueSource::CsWrite),
            queued_message("", Some(submit), QueueSource::CsWrite),
        ];
        let refs: Vec<&QueuedMessage> = messages.iter().collect();

        assert_eq!(
            format_notification_batch(&refs),
            "# Queued terminal notifications\n\n3 messages, oldest first. Read the entire batch before acting. Later\nmessages may update or supersede earlier messages.\n\n--- notification 1/3 ---\nfirst\ninside\n--- end notification 1/3 ---\n\n--- notification 2/3 ---\nsnowman ☃\n--- end notification 2/3 ---\n\n--- notification 3/3 ---\n\n--- end notification 3/3 ---\n"
        );
    }

    #[test]
    fn batch_prefix_stops_at_every_semantic_boundary_without_skipping() {
        let codex = built_in_submit(SubmitAgent::Codex);
        let head = || queued_message("head", Some(codex.clone()), QueueSource::CsWrite);
        let mut cases = vec![
            (
                queued_message("rich", Some(codex.clone()), QueueSource::RichPrompt),
                BatchStopReason::RichPrompt,
            ),
            (
                queued_message("raw", None, QueueSource::CsWrite),
                BatchStopReason::NoSubmit,
            ),
            (
                queued_message(
                    "gemini",
                    Some(built_in_submit(SubmitAgent::Gemini)),
                    QueueSource::CsWrite,
                ),
                BatchStopReason::UnbatchableAgent,
            ),
            (
                queued_message(
                    "opencode",
                    Some(built_in_submit(SubmitAgent::OpenCode)),
                    QueueSource::CsWrite,
                ),
                BatchStopReason::DifferentSubmit,
            ),
            (
                queued_message(
                    "claude",
                    Some(built_in_submit(SubmitAgent::Claude)),
                    QueueSource::CsWrite,
                ),
                BatchStopReason::DifferentSubmit,
            ),
        ];
        let gemini = built_in_submit(SubmitAgent::Gemini);
        for part in [MessagePart::Body, MessagePart::Chord] {
            cases.push((
                QueuedMessage {
                    data: "gemini".to_string(),
                    submit: Some(gemini.clone()),
                    source: QueueSource::CsWrite,
                    prompt_id: None,
                    part,
                },
                BatchStopReason::SplitWrite,
            ));
        }
        let mut override_submit = codex.clone();
        override_submit.source = SubmitTemplateSource::Override;
        cases.push((
            queued_message("override", Some(override_submit), QueueSource::CsWrite),
            BatchStopReason::Override,
        ));
        let mut different_template = codex.clone();
        different_template.template.push('x');
        cases.push((
            queued_message(
                "different template",
                Some(different_template),
                QueueSource::CsWrite,
            ),
            BatchStopReason::DifferentSubmit,
        ));

        for (boundary, expected) in cases {
            let queue = VecDeque::from([head(), boundary, head()]);
            assert_eq!(
                select_batch_prefix(&queue, WRITE_QUEUE_BATCH_MAX_BYTES),
                BatchSelection {
                    count: 1,
                    stop: expected,
                }
            );
        }
    }

    #[test]
    fn batch_prefix_honors_framed_byte_ceiling_and_oversized_head_progresses() {
        let submit = built_in_submit(SubmitAgent::Codex);
        let first = queued_message("first", Some(submit.clone()), QueueSource::CsWrite);
        let second = queued_message("second", Some(submit.clone()), QueueSource::CsWrite);
        let refs = [&first, &second];
        let two_bytes = format_notification_batch(&refs).len();
        let queue = VecDeque::from([first, second]);
        assert_eq!(
            select_batch_prefix(&queue, two_bytes - 1),
            BatchSelection {
                count: 1,
                stop: BatchStopReason::ByteCeiling,
            }
        );

        let oversized = VecDeque::from([queued_message(
            &"x".repeat(1024),
            Some(submit),
            QueueSource::CsWrite,
        )]);
        assert_eq!(select_batch_prefix(&oversized, 1).count, 1);
    }

    #[test]
    fn five_codex_notifications_drain_as_one_framed_input_and_one_depth_event() {
        let (session, command_rx) = test_session_with_commands(1024);
        let submit = built_in_submit(SubmitAgent::Codex);
        for index in 1..=5 {
            session.enqueue_cs_write(format!("message {index}"), Some(submit.clone()));
        }
        let mut events = session.output_tx.subscribe();
        let base = now_unix_millis();
        session.last_output_at.store(base, Ordering::Relaxed);

        session.try_drain_batch(base);
        assert_eq!(session.queue_depth(), 5, "busy output holds the batch");
        assert!(command_rx.try_recv().is_err(), "busy output writes nothing");

        session.try_drain_batch(base + WRITE_QUEUE_QUIET_MS + 10);

        let PtyCommand::Input(data) = command_rx.try_recv().expect("one controller command") else {
            panic!("codex batch must be one input command");
        };
        let text = String::from_utf8(data).unwrap();
        assert!(text.starts_with("\x1b[200~# Queued terminal notifications\n"));
        for index in 1..=5 {
            assert!(text.contains(&format!("message {index}")));
        }
        assert!(text.ends_with("\n\x1b[201~\r"));
        assert!(command_rx.try_recv().is_err(), "one controller command");
        assert_eq!(session.queue_depth(), 0);
        assert!(session.awaiting_gen.load(Ordering::Relaxed));
        assert!(matches!(events.try_recv(), Ok(SessionEvent::QueueDepth(0))));
        assert!(events.try_recv().is_err(), "no intermediate badge churn");
    }

    #[test]
    fn five_opencode_notifications_drain_as_one_framed_input_and_one_depth_event() {
        let (session, command_rx) = test_session_with_commands(1024);
        let submit = built_in_submit(SubmitAgent::OpenCode);
        for index in 1..=5 {
            session.enqueue_cs_write(format!("message {index}"), Some(submit.clone()));
        }
        let mut events = session.output_tx.subscribe();
        let base = now_unix_millis();
        session.last_output_at.store(base, Ordering::Relaxed);

        session.try_drain_batch(base + WRITE_QUEUE_QUIET_MS + 10);

        let PtyCommand::Input(data) = command_rx.try_recv().expect("one controller command") else {
            panic!("opencode batch must be one input command");
        };
        let text = String::from_utf8(data).unwrap();
        assert!(text.starts_with("\x1b[200~# Queued terminal notifications\n"));
        for index in 1..=5 {
            assert!(text.contains(&format!("message {index}")));
        }
        assert!(text.ends_with("\n\x1b[201~\r"));
        assert!(command_rx.try_recv().is_err(), "one controller command");
        assert_eq!(session.queue_depth(), 0);
        assert!(session.awaiting_gen.load(Ordering::Relaxed));
        assert!(matches!(events.try_recv(), Ok(SessionEvent::QueueDepth(0))));
        assert!(events.try_recv().is_err(), "no intermediate badge churn");
    }

    /// Five submitted Muse messages queue as five whole entries and select as
    /// one batch, which pops whole and leaves nothing behind.
    #[test]
    fn a_muse_run_of_submitted_messages_selects_as_one_batch() {
        let session = test_session_with_ring(1024);
        let muse = built_in_submit(SubmitAgent::Muse);
        for index in 1..=5 {
            session.enqueue_cs_write(format!("message {index}"), Some(muse.clone()));
        }
        let mut queue = session.write_queue.lock().expect("queue");
        assert_eq!(
            queue.iter().map(|entry| entry.part).collect::<Vec<_>>(),
            vec![MessagePart::Whole; 5],
            "a muse message is one whole entry"
        );
        assert_eq!(msg_depth(&queue), 5);
        assert_eq!(
            select_batch_prefix(&queue, WRITE_QUEUE_BATCH_MAX_BYTES),
            BatchSelection {
                count: 5,
                stop: BatchStopReason::End,
            }
        );
        let (popped, stop) = pop_batch(&mut queue, WRITE_QUEUE_BATCH_MAX_BYTES);
        assert_eq!(stop, BatchStopReason::End);
        assert_eq!(
            popped
                .iter()
                .map(|entry| entry.data.as_str())
                .collect::<Vec<_>>(),
            [
                "message 1",
                "message 2",
                "message 3",
                "message 4",
                "message 5"
            ]
        );
        assert!(queue.is_empty());
    }

    /// A Muse run ends where the other batchable agents' runs end: at a raw
    /// write, a Rich Prompt turn, a runtime override and a different agent.
    #[test]
    fn a_muse_run_ends_at_raw_rich_prompt_override_and_another_agent() {
        let muse = built_in_submit(SubmitAgent::Muse);
        let submitted = || queued_message("muse", Some(muse.clone()), QueueSource::CsWrite);
        let mut overridden = muse.clone();
        overridden.source = SubmitTemplateSource::Override;
        let cases = [
            (
                queued_message("raw", None, QueueSource::CsWrite),
                BatchStopReason::NoSubmit,
            ),
            (
                queued_message("rich", Some(muse.clone()), QueueSource::RichPrompt),
                BatchStopReason::RichPrompt,
            ),
            (
                queued_message("override", Some(overridden), QueueSource::CsWrite),
                BatchStopReason::Override,
            ),
            (
                queued_message(
                    "opencode",
                    Some(built_in_submit(SubmitAgent::OpenCode)),
                    QueueSource::CsWrite,
                ),
                BatchStopReason::DifferentSubmit,
            ),
            (
                queued_message(
                    "gemini",
                    Some(built_in_submit(SubmitAgent::Gemini)),
                    QueueSource::CsWrite,
                ),
                BatchStopReason::UnbatchableAgent,
            ),
        ];
        for (boundary, expected) in cases {
            let queue = VecDeque::from([submitted(), submitted(), boundary, submitted()]);
            assert_eq!(
                select_batch_prefix(&queue, WRITE_QUEUE_BATCH_MAX_BYTES),
                BatchSelection {
                    count: 2,
                    stop: expected,
                }
            );
        }
    }

    /// The drained Muse batch is one input holding the framed batch inside
    /// one bracketed paste and the CR after it, and one depth event.
    #[test]
    fn five_muse_notifications_drain_as_one_bracketed_input_and_one_depth_event() {
        let (session, command_rx) = test_session_with_commands(1024);
        let muse = built_in_submit(SubmitAgent::Muse);
        for index in 1..=5 {
            session.enqueue_cs_write(format!("message {index}"), Some(muse.clone()));
        }
        let framed = {
            let messages: Vec<QueuedMessage> = (1..=5)
                .map(|index| {
                    queued_message(
                        &format!("message {index}"),
                        Some(muse.clone()),
                        QueueSource::CsWrite,
                    )
                })
                .collect();
            let refs: Vec<&QueuedMessage> = messages.iter().collect();
            format_notification_batch(&refs)
        };
        let mut events = session.output_tx.subscribe();
        let base = now_unix_millis();
        session.last_output_at.store(base, Ordering::Relaxed);

        session.try_drain_batch(base + WRITE_QUEUE_QUIET_MS + 10);

        let PtyCommand::Input(data) = command_rx.try_recv().expect("one controller command") else {
            panic!("a muse batch must be one input command");
        };
        assert_eq!(
            String::from_utf8(data).unwrap(),
            format!("\x1b[200~{framed}\x1b[201~\r")
        );
        assert!(command_rx.try_recv().is_err(), "one controller command");
        assert_eq!(session.queue_depth(), 0);
        assert!(matches!(events.try_recv(), Ok(SessionEvent::QueueDepth(0))));
        assert!(events.try_recv().is_err(), "no intermediate badge churn");
    }

    #[test]
    fn five_claude_notifications_drain_as_one_two_part_sequence() {
        let (session, command_rx) = test_session_with_commands(1024);
        let submit = built_in_submit(SubmitAgent::Claude);
        for index in 1..=5 {
            session.enqueue_cs_write(format!("message {index}"), Some(submit.clone()));
        }
        let base = now_unix_millis();
        session.last_output_at.store(base, Ordering::Relaxed);

        session.try_drain_batch(base + WRITE_QUEUE_QUIET_MS + 10);

        let PtyCommand::InputSequence { parts, gap } =
            command_rx.try_recv().expect("one controller sequence")
        else {
            panic!("claude batch must be an input sequence");
        };
        assert_eq!(parts.len(), 2);
        assert!(String::from_utf8_lossy(&parts[0]).contains("message 5"));
        assert!(parts[0].ends_with(b"\n"));
        assert_eq!(parts[1], b"\x1b[27;9;13~");
        assert_eq!(gap, WRITE_QUEUE_INPUT_GAP);
    }

    #[test]
    fn submitted_singleton_keeps_exact_bytes_without_batch_envelope() {
        let (session, command_rx) = test_session_with_commands(1024);
        session.enqueue_cs_write(
            "singleton\n".into(),
            Some(built_in_submit(SubmitAgent::Codex)),
        );
        let base = now_unix_millis();
        session.last_output_at.store(base, Ordering::Relaxed);

        session.try_drain_batch(base + WRITE_QUEUE_QUIET_MS + 10);

        let PtyCommand::Input(data) = command_rx.try_recv().expect("singleton input") else {
            panic!("codex singleton must be one input");
        };
        assert_eq!(data, b"\x1b[200~singleton\n\x1b[201~\r");
    }

    #[test]
    fn enqueue_after_atomic_batch_selection_stays_for_the_next_turn() {
        let session = test_session_with_ring(1024);
        let submit = built_in_submit(SubmitAgent::Codex);
        for index in 1..=5 {
            session.enqueue_cs_write(format!("message {index}"), Some(submit.clone()));
        }
        let selected = {
            let mut queue = session.write_queue.lock().expect("queue");
            pop_batch(&mut queue, WRITE_QUEUE_BATCH_MAX_BYTES).0
        };
        session.enqueue_cs_write("late sixth".into(), Some(submit));

        assert_eq!(selected.len(), 5);
        assert_eq!(session.queue_depth(), 1);
        assert_eq!(
            session
                .write_queue
                .lock()
                .expect("queue")
                .front()
                .map(|message| message.data.as_str()),
            Some("late sixth")
        );
    }

    #[test]
    fn write_queue_drains_only_when_idle_and_awaits_generation() {
        let session = test_session_with_ring(1024);
        session.enqueue_cs_write("one".into(), None);
        session.enqueue_cs_write("two".into(), None);
        let qlen = |s: &Session| s.write_queue.lock().expect("queue").len();
        let base = now_unix_millis();

        // Agent busy (output just now): nothing delivered.
        session.last_output_at.store(base, Ordering::Relaxed);
        session.try_drain_batch(base);
        assert_eq!(qlen(&session), 2, "busy -> hold");

        // Agent idle (output quiet > QUIET_MS): deliver one, then await the
        // next generation-start.
        let idle_now = base + WRITE_QUEUE_QUIET_MS + 10;
        session.try_drain_batch(idle_now);
        assert_eq!(qlen(&session), 1, "idle -> delivered one");
        assert!(session.awaiting_gen.load(Ordering::Relaxed), "awaiting gen");

        // Still awaiting generation-start (no new output, under the cap): hold.
        session.try_drain_batch(idle_now + 10);
        assert_eq!(qlen(&session), 1, "awaiting gen -> hold the second");

        // Generation started (output advanced past the deliver) then finished
        // (idle again): the second delivers.
        let gen_at = idle_now + 20;
        session.last_output_at.store(gen_at, Ordering::Relaxed);
        session.try_drain_batch(gen_at + WRITE_QUEUE_QUIET_MS + 10);
        assert_eq!(qlen(&session), 0, "turn done -> second delivered");
    }

    #[test]
    fn write_queue_gen_start_cap_unwedges_a_non_generating_message() {
        // A delivered message that never triggers generation (no output
        // advance) must not wedge the queue forever: after the gen-start cap,
        // the next message delivers.
        let session = test_session_with_ring(1024);
        session.enqueue_cs_write("one".into(), None);
        session.enqueue_cs_write("two".into(), None);
        let base = now_unix_millis();
        // last output well in the past -> always "idle".
        session.last_output_at.store(base, Ordering::Relaxed);
        let t1 = base + WRITE_QUEUE_QUIET_MS + 10;
        session.try_drain_batch(t1);
        assert!(session.awaiting_gen.load(Ordering::Relaxed));
        // No output ever arrives; past the cap the await clears + the second
        // delivers (idle the whole time).
        session.try_drain_batch(t1 + WRITE_QUEUE_GEN_START_CAP_MS + 10);
        assert_eq!(session.write_queue.lock().expect("queue").len(), 0);
    }

    /// One idle frame of a ratatui TUI drawing an unchanged buffer through the
    /// crossterm backend, as Muse Code 1.3.0 writes it: three colour resets,
    /// an attribute reset and a cursor placement, with no text.
    const IDLE_REDRAW_FRAME: &[u8] = b"\x1b[39m\x1b[49m\x1b[59m\x1b[0m\x1b[38;3H";

    #[test]
    fn a_redraw_with_no_visible_text_does_not_hold_the_write_queue() {
        let (session, command_rx) = test_session_with_commands(1024);
        session.enqueue_cs_write("poke".into(), None);
        let base = now_unix_millis() - 60_000;
        session.last_output_at.store(base, Ordering::Relaxed);

        for _ in 0..120 {
            session.record_output(IDLE_REDRAW_FRAME);
        }
        assert_eq!(session.last_output_at.load(Ordering::Relaxed), base);

        session.try_drain_batch(now_unix_millis());
        assert!(command_rx.try_recv().is_ok(), "an idle repaint drains");
        assert_eq!(session.queue_depth(), 0);
    }

    #[test]
    fn a_redraw_that_prints_text_still_holds_the_write_queue() {
        let (session, command_rx) = test_session_with_commands(1024);
        session.enqueue_cs_write("poke".into(), None);
        let base = now_unix_millis() - 60_000;
        session.last_output_at.store(base, Ordering::Relaxed);

        // The same frame with a spinner glyph drawn into it.
        session.record_output(IDLE_REDRAW_FRAME);
        session.record_output("\x1b[3G\u{273d}".as_bytes());
        let printed_at = session.last_output_at.load(Ordering::Relaxed);
        assert!(printed_at > base, "visible text moves the idle signal");

        session.try_drain_batch(printed_at + WRITE_QUEUE_QUIET_MS - 1);
        assert!(command_rx.try_recv().is_err(), "a printing agent holds");
        assert_eq!(session.queue_depth(), 1);
    }

    #[test]
    fn a_redraw_cut_across_reads_never_counts_as_visible() {
        for cut in 1..IDLE_REDRAW_FRAME.len() {
            let session = test_session_with_ring(1024);
            let base = now_unix_millis() - 60_000;
            session.last_output_at.store(base, Ordering::Relaxed);

            session.record_output(&IDLE_REDRAW_FRAME[..cut]);
            session.record_output(&IDLE_REDRAW_FRAME[cut..]);

            assert_eq!(
                session.last_output_at.load(Ordering::Relaxed),
                base,
                "cut at {cut}"
            );
            assert_eq!(session.bytes_since_focus(), 0, "cut at {cut}");
        }
    }

    #[test]
    fn a_redraw_does_not_pass_for_generation_start() {
        let session = test_session_with_ring(1024);
        session.enqueue_cs_write("one".into(), None);
        session.enqueue_cs_write("two".into(), None);
        let base = now_unix_millis() - 60_000;
        session.last_output_at.store(base, Ordering::Relaxed);
        let delivered_at = base + WRITE_QUEUE_QUIET_MS + 10;
        session.try_drain_batch(delivered_at);
        assert!(session.awaiting_gen.load(Ordering::Relaxed));

        // A repaint after the delivery is not the agent starting to generate.
        session.record_output(IDLE_REDRAW_FRAME);
        session.try_drain_batch(delivered_at + 10);
        assert!(session.awaiting_gen.load(Ordering::Relaxed));
        assert_eq!(session.queue_depth(), 1);

        // Text is, and the second message then waits for that turn to end.
        session.record_output(b"Thinking");
        session.try_drain_batch(delivered_at + 10);
        assert!(!session.awaiting_gen.load(Ordering::Relaxed));
        assert_eq!(session.queue_depth(), 1);
    }

    #[test]
    fn enqueue_prompt_is_all_or_nothing_at_cap() {
        // A Gemini message has separate body and submit-chord entries. Near the
        // cap it must not split: queuing only the body would type the prompt
        // without submitting it. Rejection leaves the queue untouched.
        let session = test_session_with_ring(1024);
        for _ in 1..WRITE_QUEUE_CAP {
            session.enqueue_cs_write("x".into(), None);
        }
        assert_eq!(
            session.enqueue_prompt(
                "hi there".into(),
                Some(built_in_submit(SubmitAgent::Gemini)),
                Some("msg-1".into())
            ),
            None,
            "2-write message must not split into the last slot"
        );
        assert_eq!(
            session.write_queue.lock().expect("queue").len(),
            WRITE_QUEUE_CAP - 1,
            "rejected message leaves the queue unchanged"
        );
        // A single-write message still fits the remaining slot.
        assert_eq!(
            session.enqueue_prompt(
                "poke".into(),
                Some(built_in_submit(SubmitAgent::Claude)),
                Some("msg-2".into())
            ),
            Some(WRITE_QUEUE_CAP),
            "1-write message fits; return is the message depth"
        );
    }

    #[test]
    fn write_queue_refuses_over_4096_bytes_on_raw_and_prompt_paths() {
        let session = test_session_with_ring(1024);
        let oversized = "x".repeat(MAX_TERMINAL_WRITE_BYTES + 1);

        assert_eq!(
            session.enqueue_cs_write(oversized.clone(), None),
            None,
            "raw cs write is refused"
        );
        assert_eq!(
            session.enqueue_prompt(
                oversized,
                Some(built_in_submit(SubmitAgent::Codex)),
                Some("too-large".into())
            ),
            None,
            "Rich Prompt submit is refused"
        );
        assert!(
            session.write_queue.lock().expect("queue").is_empty(),
            "a refusal leaves the queue untouched"
        );

        assert_eq!(
            session.enqueue_cs_write("x".repeat(MAX_TERMINAL_WRITE_BYTES), None),
            Some(1),
            "the exact byte limit is accepted"
        );
    }

    #[test]
    fn queue_depth_counts_messages_not_writes() {
        let session = test_session_with_ring(1024);
        assert_eq!(
            session.enqueue_prompt(
                "hi there".into(),
                Some(built_in_submit(SubmitAgent::Gemini)),
                Some("gem-1".into())
            ),
            Some(1),
            "first message -> depth/position 1"
        );
        assert_eq!(
            session.write_queue.lock().expect("queue").len(),
            2,
            "a gemini message occupies two idle-gated entries"
        );
        assert_eq!(session.queue_depth(), 1, "but ONE message");
        // A CLI poke behind it reports position 2: the number the SPA badge
        // shows, not the raw entry count (3).
        assert_eq!(session.enqueue_cs_write("poke".into(), None), Some(2));
        assert_eq!(session.write_queue.lock().expect("queue").len(), 3);
        assert_eq!(session.queue_depth(), 2);
    }

    #[test]
    fn a_gemini_cs_write_is_one_position_even_though_it_takes_two_entries() {
        // The position `cs terminal write` prints counts MESSAGES: a lone
        // gemini poke on an empty queue is at position 1, not at the position
        // its bare-CR entry would give it.
        let session = test_session_with_ring(1024);
        assert_eq!(
            session.enqueue_cs_write("poke".into(), Some(built_in_submit(SubmitAgent::Gemini))),
            Some(1),
            "one message ahead of nothing is at position 1"
        );
        assert_eq!(
            session.write_queue.lock().expect("queue").len(),
            2,
            "body + bare CR"
        );
        assert_eq!(
            session.enqueue_cs_write("next".into(), Some(built_in_submit(SubmitAgent::Gemini))),
            Some(2),
            "the second message is at position 2, not 3"
        );
    }

    #[test]
    fn cancel_prompt_removes_logical_message_atomically_and_reemits_depth() {
        let session = test_session_with_ring(1024);
        // m1 has one write-cost unit; m2 is a Gemini logical message with two;
        // a CLI poke (no id) follows them.
        session.enqueue_prompt("first".into(), None, Some("m1".into()));
        session.enqueue_prompt(
            "second".into(),
            Some(built_in_submit(SubmitAgent::Gemini)),
            Some("m2".into()),
        );
        session.enqueue_cs_write("poke".into(), None);
        assert_eq!(session.queue_depth(), 3, "two prompts + one poke");

        let mut rx = session.output_tx.subscribe();
        // Cancel the Gemini logical message and both of its write-cost units.
        assert!(session.cancel_prompt("m2"), "m2 was still queued");
        match rx.try_recv() {
            Ok(SessionEvent::QueueDepth(depth)) => assert_eq!(depth, 2, "depth re-emitted"),
            other => panic!("expected QueueDepth, got {other:?}"),
        }
        assert_eq!(session.queue_depth(), 2);
        // m2 is gone; m1 + the poke remain, ordering preserved.
        let q = session.write_queue.lock().expect("queue");
        assert_eq!(q.len(), 2, "m1 + poke remain, Gemini's two entries gone");
        assert_eq!(q[0].prompt_id.as_deref(), Some("m1"));
        assert_eq!(q[1].prompt_id, None, "the CLI poke stays, in order");
    }

    #[test]
    fn cancel_cannot_recall_a_message_already_popped_for_delivery() {
        // The drainer pops before it hands bytes to the controller, so a recall
        // that arrives after the pop is honestly refused: delivery has begun.
        let session = test_session_with_ring(1024);
        session.enqueue_prompt(
            "first".into(),
            Some(built_in_submit(SubmitAgent::Claude)),
            Some("m1".into()),
        );
        session.enqueue_prompt(
            "second".into(),
            Some(built_in_submit(SubmitAgent::Claude)),
            Some("m2".into()),
        );
        let base = now_unix_millis();
        session.last_output_at.store(base, Ordering::Relaxed);
        session.try_drain_batch(base + WRITE_QUEUE_QUIET_MS + 10);
        assert_eq!(session.queued_prompt_ids(), vec!["m2".to_string()]);

        let mut rx = session.output_tx.subscribe();
        assert!(
            !session.cancel_prompt("m1"),
            "m1 was popped for delivery, so it cannot be recalled"
        );
        assert!(
            matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty)),
            "a refused recall must not perturb the badge"
        );
        assert_eq!(session.queue_depth(), 1, "m2 is untouched");
        assert!(
            session.cancel_prompt("m2"),
            "the queued message still recalls"
        );
    }

    #[test]
    fn fresh_queue_state_is_empty_with_no_delivery_and_no_pending_generation() {
        // This checks the helper and a fresh session only. The fresh and
        // fdstore-restored PTY constructors both destructure `fresh_queue_state`
        // for these three fields, so a restored session cannot come up
        // awaiting a generation its previous process already finished, but
        // that guarantee is structural: no restored session is built here.
        let (queue, last_deliver_at, awaiting_gen) = fresh_queue_state();
        assert!(queue.lock().expect("queue").is_empty());
        assert_eq!(last_deliver_at.load(Ordering::Relaxed), 0);
        assert!(!awaiting_gen.load(Ordering::Relaxed));

        let session = test_session_with_ring(1024);
        assert_eq!(session.queue_depth(), 0);
        assert!(session.queued_prompt_ids().is_empty());
        assert_eq!(session.last_deliver_at.load(Ordering::Relaxed), 0);
        assert!(!session.awaiting_gen.load(Ordering::Relaxed));
    }

    #[test]
    fn input_gap_override_rejects_values_at_or_above_the_idle_threshold() {
        // The split gap must stay inside one idle window: at or above it the
        // drainer would read the pause as a finished turn.
        assert_eq!(parse_input_gap("200"), Some(Duration::from_millis(200)));
        assert_eq!(parse_input_gap(" 50 "), Some(Duration::from_millis(50)));
        assert_eq!(parse_input_gap("0"), None);
        assert_eq!(parse_input_gap(&WRITE_QUEUE_QUIET_MS.to_string()), None);
        assert_eq!(parse_input_gap("400ms"), None);
        assert_eq!(parse_input_gap(""), None);
    }

    #[test]
    fn batch_framing_overhead_matches_the_formatter() {
        // Prefix selection sizes a candidate batch from a running content total
        // plus this overhead instead of re-framing the payload under the queue
        // lock, so the two must agree exactly, including delimiter digit width.
        let submit = built_in_submit(SubmitAgent::Codex);
        for count in [1usize, 2, 5, 9, 10, 11, 99, 100] {
            let messages: Vec<QueuedMessage> = (0..count)
                .map(|index| {
                    queued_message(
                        &format!("body {index}\n"),
                        Some(submit.clone()),
                        QueueSource::CsWrite,
                    )
                })
                .collect();
            let refs: Vec<&QueuedMessage> = messages.iter().collect();
            let content: usize = refs.iter().copied().map(framed_content_len).sum();
            assert_eq!(
                format_notification_batch(&refs).len(),
                batch_framing_overhead(count) + content,
                "count {count}"
            );
        }
    }

    #[test]
    fn cancel_prompt_on_an_absent_id_reports_not_removed_and_is_silent() {
        let session = test_session_with_ring(1024);
        session.enqueue_prompt("x".into(), None, Some("m1".into()));
        let mut rx = session.output_tx.subscribe();
        // The id already drained (or never existed): nothing to remove, and a
        // no-op cancel must not perturb depth (the cancel-vs-drain race: the
        // caller acks removed=false so the UI does not recall a drained msg).
        assert!(!session.cancel_prompt("gone"));
        assert!(
            matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty)),
            "a no-op cancel must not re-emit depth"
        );
        assert_eq!(session.queue_depth(), 1, "m1 untouched");
    }

    #[test]
    fn queued_prompt_ids_lists_rich_messages_in_fifo_order_skipping_pokes() {
        let session = test_session_with_ring(1024);
        session.enqueue_prompt("a".into(), None, Some("m1".into()));
        session.enqueue_cs_write("poke".into(), None); // no prompt_id -> not listed
        session.enqueue_prompt(
            "b".into(),
            Some(built_in_submit(SubmitAgent::Gemini)),
            Some("m2".into()),
        );
        assert_eq!(
            session.queued_prompt_ids(),
            vec!["m1".to_string(), "m2".to_string()],
            "one id per rich message, FIFO, CLI poke skipped"
        );
        // Membership tracks cancellation: after recalling m1, only m2 remains.
        assert!(session.cancel_prompt("m1"));
        assert_eq!(session.queued_prompt_ids(), vec!["m2".to_string()]);
    }

    #[test]
    fn logical_prompt_drain_emits_delivered_before_depth() {
        let session = test_session_with_ring(1024);
        session.enqueue_prompt(
            "hi there".into(),
            Some(built_in_submit(SubmitAgent::Claude)),
            Some("msg-1".into()),
        );
        // Subscribe AFTER the enqueue so its QueueDepth stays out of frame.
        let mut rx = session.output_tx.subscribe();
        let base = now_unix_millis();
        session.last_output_at.store(base, Ordering::Relaxed);

        let t1 = base + WRITE_QUEUE_QUIET_MS + 10;
        session.try_drain_batch(t1);
        assert_eq!(session.queue_depth(), 0);
        match rx.try_recv() {
            Ok(SessionEvent::PromptDelivered { id, depth }) => {
                assert_eq!(id, "msg-1");
                assert_eq!(depth, 0);
            }
            other => panic!("expected PromptDelivered first, got {other:?}"),
        }
        match rx.try_recv() {
            Ok(SessionEvent::QueueDepth(depth)) => assert_eq!(depth, 0),
            other => panic!("expected QueueDepth after PromptDelivered, got {other:?}"),
        }
    }

    #[test]
    fn gemini_drains_as_two_separately_gated_entries() {
        // No tested fixed gap below the idle threshold preserved a 64 KiB
        // Gemini batch, so body and CR stay two queue entries separated by the
        // normal idle gate. Only the chord completes the logical message.
        let (session, commands) = test_session_with_commands(1024);
        session.enqueue_prompt(
            "hi there".into(),
            Some(built_in_submit(SubmitAgent::Gemini)),
            Some("msg-1".into()),
        );
        assert_eq!(session.queue_depth(), 1, "two entries, ONE message");
        assert_eq!(
            session.write_queue.lock().expect("queue").len(),
            2,
            "body and chord occupy separate entries"
        );

        let mut rx = session.output_tx.subscribe();
        let base = now_unix_millis();
        session.last_output_at.store(base, Ordering::Relaxed);

        // First idle opportunity: the body alone, no events (the message is
        // still pending) and no multi-part sequence.
        let t1 = base + WRITE_QUEUE_QUIET_MS + 10;
        session.try_drain_batch(t1);
        let PtyCommand::Input(data) = commands.try_recv().expect("the body write") else {
            panic!("a split body must be one input, not a sequence");
        };
        assert_eq!(data, b"hi there\n");
        assert!(
            matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty)),
            "a body drain completes no message"
        );
        assert_eq!(session.queue_depth(), 1, "the message is still pending");

        // The CR waits for the next idle opportunity, a full generation-start
        // wait and quiet window later, not a fixed inter-part gap.
        session.try_drain_batch(t1 + 10);
        assert!(
            matches!(
                commands.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "the chord holds until the next idle opportunity"
        );
        let echo_at = t1 + 20;
        session.last_output_at.store(echo_at, Ordering::Relaxed);
        session.try_drain_batch(echo_at + WRITE_QUEUE_QUIET_MS + 10);
        let PtyCommand::Input(data) = commands.try_recv().expect("the chord write") else {
            panic!("a split chord must be one input, not a sequence");
        };
        assert_eq!(data, b"\r");
        assert_eq!(session.queue_depth(), 0);
        match rx.try_recv() {
            Ok(SessionEvent::PromptDelivered { id, depth }) => {
                assert_eq!(id, "msg-1");
                assert_eq!(depth, 0);
            }
            other => panic!("expected PromptDelivered on the chord drain, got {other:?}"),
        }
        match rx.try_recv() {
            Ok(SessionEvent::QueueDepth(depth)) => assert_eq!(depth, 0),
            other => panic!("expected QueueDepth after PromptDelivered, got {other:?}"),
        }
    }

    #[test]
    fn gemini_cs_writes_never_batch_and_keep_fifo_order() {
        // Two consecutive Gemini pokes are four entries drained one at a time:
        // the batcher must not fold a body, a chord, or a following poke into
        // one framed prompt.
        let (session, commands) = test_session_with_commands(1024);
        let gemini = built_in_submit(SubmitAgent::Gemini);
        session.enqueue_cs_write("first".into(), Some(gemini.clone()));
        session.enqueue_cs_write("second".into(), Some(gemini));
        assert_eq!(session.queue_depth(), 2);

        let mut now = now_unix_millis();
        let mut writes = Vec::new();
        for _ in 0..4 {
            // The agent echoes the previous entry, which clears the
            // generation-start wait, then goes quiet again.
            now += 1;
            session.last_output_at.store(now, Ordering::Relaxed);
            now += WRITE_QUEUE_QUIET_MS + 10;
            session.try_drain_batch(now);
            let PtyCommand::Input(data) = commands.try_recv().expect("one write per drain") else {
                panic!("gemini entries must never batch into a sequence");
            };
            writes.push(data);
        }
        assert_eq!(
            writes,
            vec![
                b"first\n".to_vec(),
                b"\r".to_vec(),
                b"second\n".to_vec(),
                b"\r".to_vec()
            ]
        );
        assert_eq!(session.queue_depth(), 0);
    }

    /// The entries `bodies` occupy as `cs terminal write` messages under
    /// `submit`, their message depth, and the PTY writes they drain to, one
    /// per idle opportunity.
    fn queued_entries_depth_and_writes(
        submit: ResolvedSubmit,
        bodies: &[&str],
    ) -> (usize, usize, Vec<Vec<u8>>) {
        let (session, commands) = test_session_with_commands(1024);
        for body in bodies {
            session.enqueue_cs_write((*body).into(), Some(submit.clone()));
        }
        let entries = session.write_queue.lock().expect("queue").len();
        let depth = session.queue_depth();
        let mut now = now_unix_millis();
        let mut writes = Vec::new();
        for _ in 0..entries {
            // The agent echoes the previous entry, which clears the
            // generation-start wait, then goes quiet again.
            now += 1;
            session.last_output_at.store(now, Ordering::Relaxed);
            now += WRITE_QUEUE_QUIET_MS + 10;
            session.try_drain_batch(now);
            let PtyCommand::Input(data) = commands.try_recv().expect("one write per drain") else {
                panic!("an entry of its own never drains as a sequence");
            };
            writes.push(data);
        }
        assert_eq!(session.queue_depth(), 0, "every entry drained");
        (entries, depth, writes)
    }

    /// A Muse message alone is one queue entry, drained as one write: the
    /// cleaned body framed in bracketed paste, then the CR, the bytes an
    /// opencode message takes, at every body shape up to the message cap.
    #[test]
    fn a_muse_message_is_one_entry_and_one_bracketed_write() {
        assert_eq!(
            SubmitAgent::from_agent_name("muse").map(SubmitAgent::name),
            Some("muse")
        );
        let muse = SubmitAgent::from_agent_name("muse").expect("muse is a submit agent");
        let at_the_cap = "x".repeat(MAX_TERMINAL_WRITE_BYTES);
        for body in [
            "poke",
            "one\ntwo\n\nthree",
            "one\x1b[201~\x03\x7f\nline\tlast",
            at_the_cap.as_str(),
        ] {
            let as_muse = queued_entries_depth_and_writes(built_in_submit(muse), &[body]);
            let cleaned = body.replace(['\x1b', '\x03', '\x7f'], " ");
            assert_eq!(
                as_muse,
                (
                    1,
                    1,
                    vec![format!("\x1b[200~{cleaned}\n\x1b[201~\r").into_bytes()]
                ),
                "a muse message of {} bytes",
                body.len()
            );
            assert_eq!(
                as_muse,
                queued_entries_depth_and_writes(built_in_submit(SubmitAgent::OpenCode), &[body])
            );
        }
    }

    #[test]
    fn bracketing_split_queue_delivers_framed_body_then_bare_chord() {
        let hostile = "one\x1b[201~\x03\x7f\nline\tlast";
        let override_for = |agent| ResolvedSubmit {
            agent,
            template: "\x1b[200~{}\x1b[201~\r".into(),
            source: chan_shell::SubmitTemplateSource::Override,
        };
        let (entries, depth, writes) =
            queued_entries_depth_and_writes(override_for(SubmitAgent::Gemini), &[hostile]);
        assert_eq!((entries, depth), (2, 1));
        assert_eq!(
            writes,
            vec![
                b"\x1b[200~one [201~  \nline\tlast\n\x1b[201~".to_vec(),
                b"\r".to_vec(),
            ],
            "gemini's queued body and chord use the resolved framing"
        );
        // Muse does not split: its bracketing override is one entry and one
        // cleaned, framed write with the CR.
        let (entries, depth, writes) =
            queued_entries_depth_and_writes(override_for(SubmitAgent::Muse), &[hostile]);
        assert_eq!((entries, depth), (1, 1));
        assert_eq!(
            writes,
            vec![b"\x1b[200~one [201~  \nline\tlast\n\x1b[201~\r".to_vec()]
        );
    }

    #[test]
    fn bracketing_split_queue_keeps_builtin_body_and_chord_bytes() {
        let hostile = "one\x1b[201~\x03\x7f\nline\tlast";
        let (entries, depth, writes) =
            queued_entries_depth_and_writes(built_in_submit(SubmitAgent::Gemini), &[hostile]);
        assert_eq!((entries, depth), (2, 1));
        assert_eq!(
            writes,
            vec![format!("{hostile}\n").into_bytes(), b"\r".to_vec()]
        );
    }

    #[test]
    fn a_muse_session_is_listed_as_muse() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let (by_command, _rx) = test_agent_session(
            1024,
            "s-muse",
            Some("@@Muse"),
            None,
            Some("/usr/local/bin/muse --resume"),
            &[],
        );
        register_session(&registry, &by_command);
        let (by_env, _rx) = test_agent_session(
            1024,
            "s-wrapped",
            Some("@@Wrapped"),
            None,
            Some("./run-my-agent.sh"),
            &[("CHAN_AGENT", "muse")],
        );
        register_session(&registry, &by_env);
        let mut listed: Vec<_> = registry
            .session_summaries()
            .into_iter()
            .map(|summary| (summary.session_id, summary.agent.map(SubmitAgent::name)))
            .collect();
        listed.sort();
        assert_eq!(
            listed,
            vec![
                ("s-muse".to_string(), Some("muse")),
                ("s-wrapped".to_string(), Some("muse")),
            ]
        );
    }

    #[test]
    fn enqueue_broadcasts_queue_depth_on_both_paths() {
        let session = test_session_with_ring(1024);
        let mut rx = session.output_tx.subscribe();

        // CLI path: returns the raw position, broadcasts the message depth.
        assert_eq!(session.enqueue_cs_write("poke".into(), None), Some(1));
        match rx.try_recv() {
            Ok(SessionEvent::QueueDepth(depth)) => assert_eq!(depth, 1),
            other => panic!("expected QueueDepth, got {other:?}"),
        }

        // Prompt path: return == ack position == message depth.
        assert_eq!(
            session.enqueue_prompt(
                "hi".into(),
                Some(built_in_submit(SubmitAgent::Gemini)),
                Some("m".into())
            ),
            Some(2)
        );
        match rx.try_recv() {
            Ok(SessionEvent::QueueDepth(depth)) => assert_eq!(depth, 2),
            other => panic!("expected QueueDepth, got {other:?}"),
        }
    }

    #[test]
    fn enqueue_write_matching_reports_position_for_a_single_target() {
        let registry = Registry::new(test_config(4096, 4, 60));
        let handle = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: Some("@@A".into()),
                tab_group: None,
                window_id: None,
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        // No drainer runs in this test, so positions are stable.
        let first = registry.enqueue_write_matching(Some("@@A"), None, "x", None);
        assert_eq!(first.queued, 1);
        assert_eq!(first.position, Some(1));
        let second = registry.enqueue_write_matching(Some("@@A"), None, "y", None);
        assert_eq!(second.position, Some(2), "FIFO position grows");
        // No match -> nothing queued, no position.
        let none = registry.enqueue_write_matching(Some("@@Nope"), None, "z", None);
        assert_eq!(none.queued, 0);
        assert_eq!(none.position, None);
        registry.close(handle.id(), CloseReason::Explicit);
    }

    #[test]
    fn session_ids_are_hex_and_distinct() {
        let a = random_session_id();
        let b = random_session_id();
        assert_ne!(a, b);
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn alt_screen_active_skips_replay_until_exit() {
        let session = test_session_with_ring(1024);
        session.record_output(b"before alt\n");
        let attached = session.clone().attach(Some(0));
        assert_eq!(attached.replay.concat(), b"before alt\n");
        drop(attached);

        session.record_output(b"\x1b[?1049hdraw tui frame");
        let attached = session.clone().attach(Some(0));
        assert!(attached.replay.is_empty());
        assert_eq!(attached.missed_bytes, 0);
        drop(attached);

        session.record_output(b"\x1b[?1049lback to shell\n");
        let attached = session.attach(Some(0));
        assert!(!attached.replay.is_empty());
        assert!(String::from_utf8_lossy(&attached.replay.concat()).contains("back to shell"));
    }

    /// Everything an attach hands its client, in the order the route sends
    /// it: the replay prelude, then each live output chunk already queued on
    /// `rx`. Non-output events are not terminal bytes and are skipped.
    fn delivered_bytes(attached: &mut AttachHandle) -> (Vec<u8>, Vec<u8>) {
        let replay = attached.replay.concat();
        let mut live = Vec::new();
        while let Ok(event) = attached.rx.try_recv() {
            if let SessionEvent::Output(data) = event {
                live.extend_from_slice(&data);
            }
        }
        (replay, live)
    }

    fn ring_end(session: &Session) -> u64 {
        session
            .output
            .lock()
            .expect("terminal ring poisoned")
            .ring
            .end_seq()
    }

    // A PTY read that has pushed its chunk into the ring but not yet broadcast
    // it, while a client attaches: the chunk must reach that client once,
    // through the replay or through `rx`, never both.
    #[test]
    fn attach_between_an_outputs_push_and_broadcast_delivers_it_once() {
        let id = "seam-output-after-ring-lock";
        let (session, _commands) = test_agent_session(1024, id, None, None, None, &[]);
        session.record_output(b"before\n");
        let slot: Arc<Mutex<Option<AttachHandle>>> = Arc::default();
        {
            let session = session.clone();
            let slot = slot.clone();
            arm_attach_seam(id, AttachSeam::OutputAfterRingLock, move || {
                *slot.lock().unwrap() = Some(session.attach(Some(0)));
            });
        }
        session.record_output(b"raced\n");
        let mut attached = slot.lock().unwrap().take().expect("the seam attached");
        session.record_output(b"after\n");

        let (replay, live) = delivered_bytes(&mut attached);
        assert_eq!(
            String::from_utf8_lossy(&[replay, live.clone()].concat()),
            "before\nraced\nafter\n",
            "each chunk reaches the attaching client exactly once"
        );
        assert_eq!(
            attached.seq + live.len() as u64,
            ring_end(&session),
            "the client's resume cursor ends where the ring ends"
        );
    }

    // A whole PTY read landing after the attach subscribed but before it
    // snapshotted the ring: the chunk must not be both replayed and streamed.
    #[test]
    fn output_between_an_attachs_subscribe_and_snapshot_is_delivered_once() {
        let id = "seam-attach-before-ring-lock";
        let (session, _commands) = test_agent_session(1024, id, None, None, None, &[]);
        session.record_output(b"before\n");
        {
            let session = session.clone();
            arm_attach_seam(id, AttachSeam::AttachBeforeRingLock, move || {
                session.record_output(b"raced\n");
            });
        }
        let mut attached = session.clone().attach(Some(0));
        session.record_output(b"after\n");

        let (replay, live) = delivered_bytes(&mut attached);
        assert_eq!(
            String::from_utf8_lossy(&[replay, live.clone()].concat()),
            "before\nraced\nafter\n",
            "each chunk reaches the attaching client exactly once"
        );
        assert_eq!(attached.seq + live.len() as u64, ring_end(&session));
    }

    // Output landing after the attach's snapshot is streamed live, so the
    // prelude `seq` must be the end of the snapshot, not a later ring end read
    // outside the lock; otherwise the client counts that chunk twice in its
    // resume cursor and a reconnect skips that many bytes.
    #[test]
    fn attach_reads_seq_under_the_snapshot_lock() {
        let id = "seam-attach-after-ring-lock";
        let (session, _commands) = test_agent_session(1024, id, None, None, None, &[]);
        session.record_output(b"before\n");
        {
            let session = session.clone();
            arm_attach_seam(id, AttachSeam::AttachAfterRingLock, move || {
                session.record_output(b"raced\n");
            });
        }
        let mut attached = session.clone().attach(Some(0));

        let (replay, live) = delivered_bytes(&mut attached);
        assert_eq!(replay, b"before\n");
        assert_eq!(live, b"raced\n");
        assert_eq!(
            attached.seq,
            replay.len() as u64,
            "seq is the end of the snapshot the replay came from"
        );
        assert_eq!(attached.seq + live.len() as u64, ring_end(&session));
    }

    #[cfg(target_os = "linux")]
    struct NoopPark;

    #[cfg(target_os = "linux")]
    impl FdStorePark for NoopPark {
        fn park(&self, _fds: &[(&str, std::os::fd::BorrowedFd<'_>)]) -> bool {
            true
        }
        fn unpark(&self, _fd_names: &[&str]) {}
        fn adopt(&self, _fd_name: &str) -> bool {
            true
        }
        fn changed(&self) {}
    }

    // A PTY read landing while the restart manifest is built: the manifest's
    // `seq` and replay tail must describe the same ring, because the next
    // process rebuilds its ring as that tail ending at that `seq`. A `seq`
    // read before the read and a tail taken after it leave the restored ring
    // numbering the raced bytes as history the client already has.
    #[cfg(target_os = "linux")]
    #[test]
    fn fdstore_manifest_takes_seq_and_tail_from_one_ring_snapshot() {
        let id = "seam-manifest-before-replay-tail";
        let (session, _commands) = test_agent_session(1024, id, None, None, None, &[]);
        *session.fdstore_parked.lock().unwrap() = Some(ParkedFd {
            name: "chan-pty-seam".to_string(),
            ring_name: None,
            parker: FdStoreParker::new(NoopPark),
        });
        session.record_output(b"before\n");
        let client_cursor = ring_end(&session);
        {
            let session = session.clone();
            arm_attach_seam(id, AttachSeam::ManifestBeforeReplayTail, move || {
                session.record_output(b"raced\n");
            });
        }
        let entry = session
            .fdstore_manifest_entry("t")
            .expect("a parked session has a manifest entry");

        assert_eq!(
            entry.replay, b"before\nraced\n",
            "the tail holds the raced read"
        );
        let restored =
            RingBuffer::new_with_replay(1024, entry.meta.seq, &entry.replay, entry.meta.alt_screen);
        let (resumed, missed) = restored.snapshot_since(Some(client_cursor));
        assert_eq!(missed, 0);
        assert_eq!(
            String::from_utf8_lossy(&resumed.concat()),
            "raced\n",
            "a client that saw everything before the race resumes the restored ring at the raced read"
        );
        assert_eq!(
            entry.meta.seq,
            ring_end(&session),
            "the manifest's seq is the end of the tail it carries"
        );
    }

    // An alternate-screen attach takes no replay (the program repaints on the
    // redraw nudge), and its cursor is still the ring end at the snapshot, so
    // output racing the attach streams live and is counted once.
    #[test]
    fn alt_screen_attach_takes_no_replay_and_resumes_from_the_snapshot_end() {
        let id = "seam-alt-screen-attach";
        let (session, _commands) = test_agent_session(1024, id, None, None, None, &[]);
        session.record_output(b"before\n");
        session.record_output(b"\x1b[?1049hframe one");
        let end_at_attach = ring_end(&session);
        {
            let session = session.clone();
            arm_attach_seam(id, AttachSeam::AttachAfterRingLock, move || {
                session.record_output(b"frame two");
            });
        }
        let mut attached = session.clone().attach(Some(0));

        assert!(attached.alt_screen);
        assert_eq!(attached.missed_bytes, 0);
        let (replay, live) = delivered_bytes(&mut attached);
        assert!(replay.is_empty(), "an alt-screen attach takes no replay");
        assert_eq!(live, b"frame two");
        assert_eq!(attached.seq, end_at_attach);
        assert_eq!(attached.seq + live.len() as u64, ring_end(&session));
    }

    #[test]
    fn alt_screen_sniffer_matches_sequences_across_chunks() {
        let session = test_session_with_ring(1024);

        session.record_output(b"\x1b");
        assert!(!session.in_alt_screen.load(Ordering::Relaxed));
        session.record_output(b"[?1049h");
        assert!(session.in_alt_screen.load(Ordering::Relaxed));

        session.record_output(b"\x1b[?");
        assert!(session.in_alt_screen.load(Ordering::Relaxed));
        session.record_output(b"1049l");
        assert!(!session.in_alt_screen.load(Ordering::Relaxed));
    }

    fn modes_on(session: &Arc<Session>) -> Vec<u16> {
        session
            .private_modes
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect()
    }

    /// A live PTY running htop enables DECCKM(1), mouse(1000;1006), and
    /// alt-screen(1049). A fresh client reattaching in alt-screen replays no
    /// scrollback, so the prelude is its only source for the live input modes.
    /// Reattach must re-assert DECCKM and mouse; alt-screen is handled separately.
    #[test]
    fn reattach_reasserts_htop_input_modes() {
        let session = test_session_with_ring(4096);
        // The exact private-mode set real htop 3.4.1 emits at startup (captured).
        session.record_output(b"\x1b[?1049h\x1b[?7h\x1b[?1h\x1b[?25l\x1b[?1006;1000h");
        assert_eq!(modes_on(&session), vec![1, 1000, 1006]);

        let attached = session.clone().attach(Some(0));
        // BTreeSet order → 1, 1000, 1006. Alt-screen (1049) is NOT here; autowrap
        // (7) and cursor-hide (25) are untracked screen state, also absent.
        assert_eq!(attached.mode_reassert, b"\x1b[?1h\x1b[?1000h\x1b[?1006h");
        assert!(attached.alt_screen, "alt-screen still tracked separately");
    }

    #[test]
    fn private_modes_track_set_and_reset() {
        let session = test_session_with_ring(1024);
        session.record_output(b"\x1b[?1h");
        assert_eq!(modes_on(&session), vec![1]);
        session.record_output(b"\x1b[?1000h");
        assert_eq!(modes_on(&session), vec![1, 1000]);
        // Reset DECCKM (rmkx): 1 leaves the set, 1000 stays.
        session.record_output(b"\x1b[?1l");
        assert_eq!(modes_on(&session), vec![1000]);
    }

    #[test]
    fn private_modes_parse_grouped_and_split_across_reads() {
        let session = test_session_with_ring(1024);
        // Grouped params in one CSI (htop's `\e[?1006;1000h`).
        session.record_output(b"\x1b[?1006;1000h");
        assert_eq!(modes_on(&session), vec![1000, 1006]);
        // A single CSI split across two reads must still resolve.
        session.record_output(b"\x1b[?2");
        assert_eq!(modes_on(&session), vec![1000, 1006]);
        session.record_output(b"004h");
        assert_eq!(modes_on(&session), vec![1000, 1006, 2004]);
    }

    #[tokio::test]
    async fn bracketed_paste_readiness_waits_for_a_complete_split_decset() {
        let session = test_session_with_ring(1024);
        let mut handle = session.clone().attach(Some(0));
        let completed = Arc::new(AtomicBool::new(false));
        let waiter_completed = completed.clone();

        let wait = async {
            let ready = handle.wait_for_bracketed_paste().await;
            waiter_completed.store(true, Ordering::Relaxed);
            ready
        };
        let emit = async {
            tokio::task::yield_now().await;
            session.record_output(b"\x1b[?2");
            tokio::task::yield_now().await;
            assert!(
                !completed.load(Ordering::Relaxed),
                "a partial DECSET must not signal readiness"
            );
            session.record_output(b"004h");
        };

        let (ready, ()) = tokio::join!(wait, emit);
        assert!(ready, "DECSET 2004 signals bracketed-paste readiness");
    }

    #[tokio::test]
    async fn bracketed_paste_readiness_stops_when_the_session_closes() {
        let session = test_session_with_ring(1024);
        let mut handle = session.clone().attach(Some(0));
        let wait = handle.wait_for_bracketed_paste();
        let close = async {
            tokio::task::yield_now().await;
            session.close(CloseReason::Explicit);
        };

        let (ready, ()) =
            tokio::time::timeout(Duration::from_secs(1), async { tokio::join!(wait, close) })
                .await
                .expect("closed readiness wait returns");
        assert!(!ready, "a closed PTY cannot become ready");
    }

    #[test]
    fn private_modes_ignore_untracked_and_queries() {
        let session = test_session_with_ring(1024);
        // Untracked screen modes (autowrap, cursor visibility) never enter the set.
        session.record_output(b"\x1b[?7h\x1b[?25l\x1b[?12l");
        assert!(modes_on(&session).is_empty());
        // A DECRQM query (`$p` final) must not toggle anything.
        session.record_output(b"\x1b[?1006;1000$p");
        assert!(modes_on(&session).is_empty());
        // Alt-screen is tracked separately, not in the re-assert set.
        session.record_output(b"\x1b[?1049h");
        assert!(modes_on(&session).is_empty());
        assert!(session.clone().attach(Some(0)).mode_reassert.is_empty());
    }

    #[test]
    fn plain_shell_has_empty_mode_reassert() {
        // A session that never set a tracked mode re-asserts nothing -- a plain
        // shell must not bloat the prelude.
        let session = test_session_with_ring(1024);
        session.record_output(b"$ echo hi\r\nhi\r\n");
        assert!(session.attach(Some(0)).mode_reassert.is_empty());
    }

    #[test]
    fn first_size_candidate_applies_once_then_visible_fit_can_replace_it() {
        let (session, commands) = test_session_with_commands(1024);
        let session = session.attach(None);
        let candidate = PtySize {
            cols: 132,
            rows: 41,
            ..test_size()
        };
        assert!(
            session.fit_if_unsized(candidate),
            "an unsized PTY accepts the hidden candidate"
        );
        assert!(matches!(commands.try_recv(), Ok(PtyCommand::Resize(size)) if size == candidate));
        assert!(
            !session.fit_if_unsized(test_size()),
            "a second hidden candidate must not replace the first"
        );
        assert!(
            commands.try_recv().is_err(),
            "a rejected candidate queues no resize"
        );
        assert!(
            session.fit(test_size()),
            "a visible fit can replace the initial candidate"
        );
        assert!(matches!(commands.try_recv(), Ok(PtyCommand::Resize(size)) if size == test_size()));
    }

    #[test]
    fn first_size_candidate_claims_the_spawn_grid_without_a_resize() {
        let (session, commands) = test_session_with_commands(1024);
        let session = session.attach(None);
        assert!(!session.fit_if_unsized(test_size()));
        assert!(
            !session.fit_if_unsized(PtySize {
                cols: 132,
                ..test_size()
            }),
            "an unchanged hidden candidate still claims the initial size"
        );
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn first_size_candidate_respects_an_unchanged_visible_fit() {
        let (session, commands) = test_session_with_commands(1024);
        let session = session.attach(None);
        assert!(!session.fit(test_size()));
        assert!(
            !session.fit_if_unsized(PtySize {
                cols: 132,
                ..test_size()
            }),
            "an unchanged visible fit still claims the initial size"
        );
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn first_size_candidate_respects_an_unchanged_resize() {
        let (session, commands) = test_session_with_commands(1024);
        let session = session.attach(None);
        session.resize(test_size());
        assert!(matches!(commands.try_recv(), Ok(PtyCommand::Resize(size)) if size == test_size()));
        assert!(
            !session.fit_if_unsized(PtySize {
                cols: 132,
                ..test_size()
            }),
            "an explicit resize still claims the initial size"
        );
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn redraw_wobble_pattern_resizes_then_restores() {
        let original = PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 640,
            pixel_height: 480,
        };
        let mut calls = Vec::new();
        force_redraw_with_wobble(original, Duration::ZERO, |size| {
            calls.push(size);
            Ok::<(), ()>(())
        })
        .unwrap();

        assert_eq!(
            calls,
            vec![
                PtySize {
                    rows: 23,
                    ..original
                },
                original,
            ]
        );
    }

    #[test]
    fn redraw_wobble_keeps_single_row_sessions_moving() {
        let original = PtySize {
            rows: 1,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        };

        assert_eq!(redraw_wobble_size(original).rows, 2);
    }

    #[test]
    fn prune_idle_removes_detached_sessions() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let handle = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let id = handle.id().to_string();
        drop(handle);
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.prune_idle_at(now_unix_secs() as i64 + 11), 1);
        assert_eq!(registry.len(), 0);
        assert!(registry.attach(&id, None).is_none());
    }

    fn opts_with_window(window_id: &str) -> CreateOptions {
        CreateOptions {
            size: test_size(),
            tab_name: None,
            tab_group: None,
            window_id: Some(window_id.to_string()),
            mcp_env: true,
            cwd: None,
            command: None,
            env: Default::default(),
            profile: None,
        }
    }

    pub(super) fn opts_with_command(command: &str) -> CreateOptions {
        CreateOptions {
            size: test_size(),
            tab_name: None,
            tab_group: None,
            window_id: Some("win-exit".to_string()),
            mcp_env: false,
            cwd: None,
            command: Some(command.to_string()),
            env: Default::default(),
            profile: None,
        }
    }

    async fn wait_for_last_exit(registry: &Registry) -> TerminalExit {
        // A generous ceiling so a loaded host does not flake; the exit
        // lands in well under a second when the child is not wedged.
        for _ in 0..1200 {
            if let Some(exit) = registry.last_exit() {
                return exit;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        // The scrollback is the diagnosis when this ever fails: empty means
        // the child never produced output, a shell banner or prompt means it
        // started and never ran the command, an error names itself.
        let output = String::from_utf8_lossy(&registry.all_scrollback()).into_owned();
        panic!("terminal exit was not recorded; scrollback: {output:?}");
    }

    // Runs on Windows too since the library answers the startup DSR itself
    // (see `take_due_dsr_answer`). Before that, ConPTY's own cursor-position
    // query went unanswered in a headless run and the child never started, so
    // these three were gated to unix.
    #[tokio::test]
    async fn last_exit_zero_is_sticky_after_session_removal() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let handle = registry.create(opts_with_command("exit 0")).unwrap();
        let id = handle.id().to_string();

        assert_eq!(
            wait_for_last_exit(&registry).await,
            TerminalExit::Code { code: 0 }
        );
        assert!(registry.remove(&id));
        assert_eq!(registry.last_exit(), Some(TerminalExit::Code { code: 0 }));
    }

    #[tokio::test]
    async fn last_exit_nonzero_is_sticky_after_session_removal() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let handle = registry.create(opts_with_command("exit 7")).unwrap();
        let id = handle.id().to_string();

        assert_eq!(
            wait_for_last_exit(&registry).await,
            TerminalExit::Code { code: 7 }
        );
        assert!(registry.remove(&id));
        assert_eq!(registry.last_exit(), Some(TerminalExit::Code { code: 7 }));
    }

    // The two tests above find the exit, remove the session and read again
    // from a polling thread, which reaches the first moment the session's
    // exit can be found only when the scheduler runs it ahead of the exit
    // owner. This one runs the same three steps at that moment.
    #[test]
    fn last_exit_is_in_the_registry_once_a_reader_can_find_the_session_exit() {
        let id = "seam-exit-readable";
        let registry = Arc::new(Registry::new(test_config(1024, 4, 10)));
        let (session, _commands) = test_agent_session(1024, id, None, None, None, &[]);
        register_session(&registry, &session);
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        {
            let registry = registry.clone();
            arm_attach_seam(id, AttachSeam::ExitReadable, move || {
                let found = registry.last_exit();
                let removed = registry.remove(id);
                seen_tx
                    .send((found, removed, registry.last_exit()))
                    .unwrap();
            });
        }

        session.record_terminal_exit(TerminalExit::Code { code: 7 }, &registry.last_exit);

        let exit = Some(TerminalExit::Code { code: 7 });
        assert_eq!(
            seen_rx.try_recv().expect("the seam fired"),
            (exit.clone(), true, exit),
            "the exit a reader found outlives the session's removal"
        );
    }

    // An exit owner keeps its session's exit lock for the whole reader drain,
    // so a registry call that reads that exit waits for the drain's end. It
    // waits with the registry's own lock released, or every other call on the
    // registry would wait behind it.
    #[test]
    fn reading_a_draining_sessions_exit_leaves_the_registry_unlocked() {
        type Reader = fn(&Registry) -> bool;
        let readers: [(&str, Reader); 2] = [
            ("seam-draining-last-exit", |registry| {
                registry.last_exit() == Some(TerminalExit::Code { code: 7 })
            }),
            ("seam-draining-reap", |registry| registry.reap_exited() == 1),
        ];
        let mut seen = Vec::new();
        for (id, answers) in readers {
            let registry = Arc::new(Registry::new(test_config(1024, 4, 10)));
            let (session, _commands) = test_agent_session(1024, id, None, None, None, &[]);
            register_session(&registry, &session);
            let running = ReaderRunning::start(&session);
            // The owner stays in its drain, holding the exit lock, until the
            // reader is about to wait for it.
            let (draining_tx, draining_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            arm_attach_seam(id, AttachSeam::ExitWaitingForReader, move || {
                draining_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            });
            let unlocked = Arc::new(Mutex::new(None));
            {
                let registry = registry.clone();
                let unlocked = unlocked.clone();
                let release_tx = release_tx.clone();
                arm_attach_seam(id, AttachSeam::RegistryBeforeSessionExit, move || {
                    *unlocked.lock().unwrap() = Some(registry.sessions.try_lock().is_ok());
                    release_tx.send(()).unwrap();
                    drop(running);
                });
            }
            let owner = {
                let session = session.clone();
                let last_exit = registry.last_exit.clone();
                std::thread::spawn(move || {
                    session.record_terminal_exit(TerminalExit::Code { code: 7 }, &last_exit)
                })
            };
            draining_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the exit owner reached its drain");

            let answered = answers(&registry);

            // A reader that never reached its seam leaves the owner held.
            let _ = release_tx.send(());
            owner.join().unwrap();
            let unlocked = *unlocked.lock().unwrap();
            seen.push((id, answered, unlocked));
        }
        assert_eq!(
            seen,
            [
                ("seam-draining-last-exit", true, Some(true)),
                ("seam-draining-reap", true, Some(true)),
            ],
            "each reader answers after the drain and waits with the registry unlocked"
        );
    }

    // A real child exits and its exit owner holds the exit lock, before its
    // reader drain and the status finalize, while a client attaches. The
    // attach waits for the record and gets the exit with the finalized
    // status. An attach holding the ring lock while it waited would hold the
    // lock the owner finalizes under, and neither would move on. The child
    // waits on the POSIX shell's `read`.
    #[cfg(unix)]
    #[test]
    fn an_attach_during_the_exit_owners_drain_gets_the_exit_and_final_status() {
        let registry = Arc::new(Registry::new(status_test_config(1024, 4, 10)));
        let handle = registry.create(opts_with_command("read -r line")).unwrap();
        let id = handle.id().to_string();
        assert!(registry.inject_output(&id, b"\x1b]7501;state=working\x07"));
        assert_eq!(handle.program_status().borrow().records.len(), 1);
        let (draining_tx, draining_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        arm_attach_seam(&id, AttachSeam::ExitBeforeReaderDrain, move || {
            draining_tx.send(()).unwrap();
            release_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the attach reached the exit lock");
        });
        arm_attach_seam(&id, AttachSeam::RegistryBeforeSessionExit, move || {
            release_tx.send(()).unwrap();
        });
        handle.send_input(b"\n");
        draining_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the exit owner holds the exit lock");

        let (attached_tx, attached_rx) = std::sync::mpsc::channel();
        {
            let registry = registry.clone();
            let id = id.clone();
            std::thread::spawn(move || {
                let attached = registry
                    .attach(&id, None)
                    .expect("the exited session is kept");
                let _ = attached_tx.send((
                    attached.exit.clone(),
                    attached.initial_program_status.clone(),
                ));
            });
        }
        let (exit, status) = attached_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the attach ends once the exit is recorded");
        assert_eq!(exit, Some(TerminalExit::Code { code: 0 }));
        assert!(
            status.records.is_empty(),
            "the exit comes with the finalized status: {status:?}"
        );
    }

    // `reap_exited` chooses its sessions, unlocks the registry to read their
    // exits and locks it again to close them, so what an id names can change
    // in between.
    #[test]
    fn reap_exited_closes_only_the_ghost_it_chose() {
        let exited = |id: &str| {
            let (session, commands) = test_agent_session(1024, id, None, None, None, &[]);
            *session.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
            (session, commands)
        };

        let id = "seam-reap-attached";
        let registry = Arc::new(Registry::new(test_config(1024, 4, 10)));
        let (session, _commands) = exited(id);
        register_session(&registry, &session);
        let attached: Arc<Mutex<Option<AttachHandle>>> = Arc::default();
        {
            let registry = registry.clone();
            let attached = attached.clone();
            arm_attach_seam(id, AttachSeam::RegistryBeforeSessionExit, move || {
                *attached.lock().unwrap() = registry.attach(id, None);
            });
        }
        assert_eq!(registry.reap_exited(), 0, "a client attached meanwhile");
        assert!(attached.lock().unwrap().is_some(), "the seam attached");
        assert_eq!(registry.len(), 1);
        assert!(!session.closed.load(Ordering::Relaxed));

        let id = "seam-reap-replaced";
        let registry = Arc::new(Registry::new(test_config(1024, 4, 10)));
        let (ghost, _ghost_commands) = exited(id);
        register_session(&registry, &ghost);
        let (live, _live_commands) = test_agent_session(1024, id, None, None, None, &[]);
        {
            let registry = registry.clone();
            let live = live.clone();
            arm_attach_seam(id, AttachSeam::RegistryBeforeSessionExit, move || {
                register_session(&registry, &live);
            });
        }
        assert_eq!(
            registry.reap_exited(),
            0,
            "a live session took the id meanwhile"
        );
        assert_eq!(registry.len(), 1);
        assert!(!live.closed.load(Ordering::Relaxed));
    }

    // Still unix-only, but for its own reason rather than the DSR one its
    // siblings above carried: `kill -TERM $$` is a POSIX shell command, and
    // signal deaths have no Windows analog.
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_signal_exit_is_recorded_as_exit_state() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let _handle = registry.create(opts_with_command("kill -TERM $$")).unwrap();

        match wait_for_last_exit(&registry).await {
            TerminalExit::Signal { signal } => assert!(!signal.is_empty()),
            other => panic!("expected a signal exit, got {other:?}"),
        }
    }

    #[test]
    fn cursor_position_reports_are_recognized_in_client_input() {
        assert!(contains_cursor_position_report(b"\x1b[1;1R"));
        assert!(contains_cursor_position_report(b"\x1b[24;80R"));
        // Real frontends batch the reply with other input.
        assert!(contains_cursor_position_report(b"ls\r\x1b[7;3R"));
        // A DSR query is not a report, and neither is other CSI traffic.
        assert!(!contains_cursor_position_report(b"\x1b[6n"));
        assert!(!contains_cursor_position_report(b"\x1b[A"));
        assert!(!contains_cursor_position_report(b"\x1b[R"));
        assert!(!contains_cursor_position_report(b"plain text"));
        assert!(!contains_cursor_position_report(b""));
    }

    /// Shift a session's DSR bookkeeping back past the answer grace instead of
    /// sleeping through it. Both timestamps move together: what
    /// [`Session::take_due_dsr_answer`] decides on is the ORDER of query and
    /// reply, so aging one alone would rewrite the very thing under test.
    fn age_dsr_past_the_grace(session: &Session) {
        let shift = DSR_ANSWER_GRACE_MS + 1;
        session.dsr_query_at.fetch_sub(shift, Ordering::Relaxed);
        session
            .reply_forwarded_at
            .fetch_sub(shift, Ordering::Relaxed);
    }

    #[test]
    fn an_unanswered_cursor_query_is_answered_after_the_grace() {
        let (session, _rx) = test_session_with_commands(1024);
        assert_eq!(session.take_due_dsr_answer(), None, "nothing armed yet");

        session.record_output(DSR_CURSOR_QUERY);
        assert_eq!(
            session.take_due_dsr_answer(),
            None,
            "the grace has not elapsed, so the frontend still owns the answer"
        );

        age_dsr_past_the_grace(&session);
        assert_eq!(session.take_due_dsr_answer(), Some(DSR_CURSOR_REPORT));
        assert_eq!(
            session.take_due_dsr_answer(),
            None,
            "the query is consumed, so it is answered exactly once"
        );
    }

    #[test]
    fn a_frontend_answer_stands_the_library_fallback_down() {
        let (session, _rx) = test_session_with_commands(1024);
        session.record_output(DSR_CURSOR_QUERY);
        session.send_input(b"\x1b[12;34R");
        age_dsr_past_the_grace(&session);

        assert_eq!(
            session.take_due_dsr_answer(),
            None,
            "the attached frontend reported the real cursor position"
        );
    }

    #[test]
    fn a_reply_older_than_the_query_does_not_suppress_the_fallback() {
        let (session, _rx) = test_session_with_commands(1024);
        // A CPR answering some earlier query must not cover a later one.
        session.send_input(b"\x1b[1;1R");
        std::thread::sleep(Duration::from_millis(2));
        session.record_output(DSR_CURSOR_QUERY);
        age_dsr_past_the_grace(&session);

        assert_eq!(session.take_due_dsr_answer(), Some(DSR_CURSOR_REPORT));
    }

    #[test]
    fn a_cursor_query_split_across_reads_is_still_seen() {
        let (session, _rx) = test_session_with_commands(1024);
        session.record_output(b"prompt\x1b[");
        assert_eq!(session.dsr_query_at.load(Ordering::Relaxed), 0);

        session.record_output(b"6n");
        assert_ne!(
            session.dsr_query_at.load(Ordering::Relaxed),
            0,
            "the query straddled the read boundary and must still arm"
        );
    }

    #[test]
    fn ordinary_output_never_arms_the_cursor_fallback() {
        let (session, _rx) = test_session_with_commands(1024);
        session.record_output(b"\x1b[31mred\x1b[0m\r\n");
        session.record_output(b"\x1b[?1049h");
        session.record_output(b"6n plain text");
        assert_eq!(session.dsr_query_at.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn wire_code_reports_no_code_for_an_unknown_exit() {
        // The `/ws` exit frame: a real code passes through, a signal death
        // keeps the generic failure code, and Unknown stays codeless (the
        // restored-session case where the true status is unobtainable).
        assert_eq!(TerminalExit::Code { code: 0 }.wire_code(), Some(0));
        assert_eq!(TerminalExit::Code { code: 7 }.wire_code(), Some(7));
        assert_eq!(
            TerminalExit::Signal {
                signal: "SIGTERM".into()
            }
            .wire_code(),
            Some(1)
        );
        assert_eq!(TerminalExit::Unknown.wire_code(), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_pty_with_no_foreground_group_reads_as_none() {
        // No child and no session ever claims this pair's slave, so no
        // group holds the terminal and tcgetpgrp(3) on the master returns
        // 0, as it does for a shell that has not taken its PTY yet. Both
        // readers of the group answer "none" and neither panics.
        let pair = native_pty_system().openpty(test_size()).unwrap();
        let master_fd = clone_master_fd(pair.master.as_raw_fd().unwrap()).unwrap();
        let template =
            Arc::try_unwrap(test_agent_session(1024, "no-foreground", None, None, None, &[]).0)
                .expect("a fresh test session has one owner");
        let session = Session {
            master_fd: Some(master_fd),
            ..template
        };
        assert_eq!(session.raw_foreground_group(), None);
        assert_eq!(
            session.foreground_for_tmux(),
            tmux_gate::Foreground::default()
        );
        drop(pair);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn imported_session_slave_close_is_a_clean_exit_not_an_error() {
        // A devserver-restart-restored PTY reads its master through
        // `ImportedPtyFd`. When the restored shell exits, the kernel reports
        // EIO on the master (not EOF); that must surface as an Exit event
        // with no fabricated code, and never as a "terminal read failed"
        // Error broadcast.
        let pair = native_pty_system().openpty(test_size()).unwrap();
        let master_fd = pair
            .master
            .as_raw_fd()
            .and_then(|fd| clone_master_fd(fd).ok())
            .expect("dup master fd");
        let meta = FdStoreSessionMeta {
            tenant_prefix: "/w".to_string(),
            session_id: "restored-1".to_string(),
            tab_name: None,
            tab_group: None,
            spawn_name: None,
            spawn_group: None,
            window_id: Some("win-1".to_string()),
            pane_id: None,
            side: None,
            tab_id: None,
            cwd: None,
            command: None,
            env: BTreeMap::new(),
            profile: None,
            mcp_env: false,
            child_pid: None,
            size: test_size().into(),
            seq: 0,
            generation: 1,
            alt_screen: false,
            private_modes: Vec::new(),
            program_status: None,
        };
        let registry_last_exit = Arc::new(Mutex::new(None));
        let session = Session::from_imported(
            test_config(1024, 4, 10),
            FdStoreSessionImport {
                meta,
                child_identity: RecordedChildIdentity::default(),
                master_fd,
                ring_fd: None,
                replay: Vec::new(),
                sealed_manifest: true,
            },
            registry_last_exit.clone(),
            Arc::new(ReaderWake::new()),
            || 2,
        )
        .expect("import session");
        let mut rx = session.output_tx.subscribe();

        // The restored shell exits: the last slave fd closes, so the
        // reader's next master read fails EIO.
        drop(pair);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(SessionEvent::Exit(exit))) => {
                    assert_eq!(exit, TerminalExit::Unknown);
                    assert_eq!(exit.wire_code(), None);
                    break;
                }
                Ok(Ok(SessionEvent::Error(message))) => {
                    panic!("slave close must not broadcast an error: {message}")
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => panic!("event channel closed before the exit event: {e}"),
                Err(_) => panic!("no exit event within 10s of slave close"),
            }
        }
        assert_eq!(
            *registry_last_exit.lock().unwrap(),
            Some(TerminalExit::Unknown)
        );
    }

    #[test]
    fn persisted_window_session_survives_prune_and_reattaches() {
        // persist ⇒ keep: a detached session whose window has a durable blob is
        // kept indefinitely (browser-tab / devserver semantics), reattachable.
        let registry = Registry::new(test_config(1024, 4, 10));
        let handle = registry.create(opts_with_window("win-keep")).unwrap();
        let id = handle.id().to_string();
        drop(handle); // every client detached
        registry.mark_window_persisted("win-keep");
        let now = now_unix_secs() as i64;
        // Far past the idle grace -- a persisted window is never idle-reaped.
        assert_eq!(registry.prune_idle_at(now + 100_000), 0);
        assert_eq!(registry.len(), 1);
        assert!(registry.attach(&id, None).is_some());
    }

    #[test]
    fn busy_orphan_window_session_is_reaped_from_detach_time() {
        // The FD-leak fix: a BUSY detached session (fresh `last_activity`) whose
        // window was never persisted is still reaped, because the grace is timed
        // off the detach instant, not the last output byte.
        let registry = Registry::new(test_config(1024, 4, 10));
        let handle = registry.create(opts_with_window("win-orphan")).unwrap();
        drop(handle); // detached; window never persisted
        let now = now_unix_secs() as i64;
        {
            let sessions = registry.sessions.lock().unwrap();
            let session = sessions.values().next().unwrap();
            // Simulate a busy session: output kept arriving "just now"...
            session
                .last_activity
                .store(now + 100_000, Ordering::Relaxed);
            // ...but it has been detached since `now`.
            session.detached_at.store(now, Ordering::Relaxed);
        }
        // 11s past detach > the 10s grace ⇒ reaped despite the fresh activity.
        assert_eq!(
            registry.prune_idle_at(now + 11),
            1,
            "detach time reaps a busy orphan"
        );
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn forget_window_reaps_its_sessions_and_unpersists() {
        // discard ⇒ reap: a window-blob DELETE kills exactly that window's
        // sessions and drops it from the persisted set.
        let registry = Registry::new(test_config(1024, 4, 10));
        let a1 = registry.create(opts_with_window("win-a")).unwrap();
        let a2 = registry.create(opts_with_window("win-a")).unwrap();
        let b = registry.create(opts_with_window("win-b")).unwrap();
        registry.mark_window_persisted("win-a");
        drop(a1);
        drop(a2);
        drop(b);
        assert_eq!(registry.forget_window("win-a"), 2);
        assert_eq!(registry.len(), 1); // win-b untouched
        assert!(!registry.persisted_windows.lock().unwrap().contains("win-a"));
    }

    #[test]
    fn unpersist_window_drops_persistence_without_reaping() {
        // Move-out invariant: the source's `?w=W&moved=1` DELETE unpersists
        // the window but must NOT reap; attach rebinds the moved PTY to the
        // target window.
        let registry = Registry::new(test_config(1024, 4, 10));
        let a = registry.create(opts_with_window("win-a")).unwrap();
        registry.mark_window_persisted("win-a");

        registry.unpersist_window("win-a", Some(a.id()));
        assert_eq!(registry.len(), 1, "move-out keeps the PTY alive (no reap)");
        assert!(
            !registry.persisted_windows.lock().unwrap().contains("win-a"),
            "the source window is no longer persisted"
        );
    }

    #[test]
    fn close_for_window_only_closes_the_matching_window() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let _a = registry.create(opts_with_window("win-a")).unwrap();
        let _b = registry.create(opts_with_window("win-b")).unwrap();
        assert_eq!(registry.close_for_window("win-a", CloseReason::Explicit), 1);
        assert_eq!(registry.len(), 1);
        assert_eq!(
            registry.close_for_window("win-missing", CloseReason::Explicit),
            0
        );
    }

    #[test]
    fn count_for_window_counts_only_live_matching_sessions() {
        // The read-only basis for the `cs window rm` --force guard.
        let registry = Registry::new(test_config(1024, 4, 10));
        let _a1 = registry.create(opts_with_window("win-a")).unwrap();
        let _a2 = registry.create(opts_with_window("win-a")).unwrap();
        let _b = registry.create(opts_with_window("win-b")).unwrap();
        assert_eq!(registry.count_for_window("win-a"), 2);
        assert_eq!(registry.count_for_window("win-b"), 1);
        assert_eq!(registry.count_for_window("win-missing"), 0);
        // Closing a window's sessions drops it to zero.
        registry.close_for_window("win-a", CloseReason::Explicit);
        assert_eq!(registry.count_for_window("win-a"), 0);
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn reap_exited_removes_a_dead_detached_session() {
        // A killed agent: its controller thread records `exit` on process
        // exit but keeps the entry, which holds the tab name. Once detached
        // (frontend gone) it is a pure ghost ⇒ reaped, freeing the name.
        let registry = Registry::new(test_config(1024, 4, 10));
        let handle = registry.create(opts_with_window("win-dead")).unwrap();
        drop(handle); // frontend gone (detached)
        {
            let sessions = registry.sessions.lock().unwrap();
            let session = sessions.values().next().unwrap();
            *session.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
        }
        assert_eq!(registry.reap_exited(), 1);
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn reap_exited_keeps_an_attached_dead_session() {
        // A natural `exit` while a client still views the final output: the
        // process is dead but a viewer is attached, so the pane survives until
        // the client detaches, so the final output stays readable.
        let registry = Registry::new(test_config(1024, 4, 10));
        let _handle = registry.create(opts_with_window("win-viewed")).unwrap(); // attached
        {
            let sessions = registry.sessions.lock().unwrap();
            let session = sessions.values().next().unwrap();
            *session.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
        }
        assert_eq!(registry.reap_exited(), 0);
        assert_eq!(registry.len(), 1);
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn reap_exited_keeps_a_live_detached_session() {
        // Detached but the process is still running (a busy background agent):
        // NOT a ghost -- kept. Process-death is the reap axis, not detach.
        let registry = Registry::new(test_config(1024, 4, 10));
        let handle = registry.create(opts_with_window("win-live")).unwrap();
        drop(handle); // detached, but exit stays None (still running)
        assert_eq!(registry.reap_exited(), 0);
        assert_eq!(registry.len(), 1);
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn native_terminal_first_claim_adopts_existing_session_before_same_window_attach() {
        use crate::windows::{WindowKind, WindowRegistry};
        let dir = tempfile::tempdir().unwrap();
        let windows = Arc::new(WindowRegistry::open(dir.path().join("windows.json")));
        let row = windows.create(WindowKind::Terminal, None);
        let registry = Registry::new(test_config(64, 16, 600));
        let session = dummy_session("already-running", Some(&row.window_id), None, false);
        insert_session(&registry, session.clone());
        let exited = windows.clone();
        let active = windows.clone();
        registry.install_window_reaper(WindowReaper::with_lifecycle(
            move |window, session, generation, _| {
                exited.defer_terminal_exit(
                    window,
                    crate::windows::NativeTerminalExit {
                        session: session.into(),
                        generation,
                    },
                );
            },
            move |window, session| active.set_native_terminal_session(window, session),
        ));
        let first = registry
            .claim_native_terminal(&windows, &row.window_id, "new-desktop")
            .unwrap();
        assert_eq!(first.active.as_ref().unwrap().session, session.id);
        assert!(registry.rebind_session_window(&session.id, Some(row.window_id.clone())));
        *session.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
        registry.window_session_exited(&session, WindowExit::Attached);
        let pending = windows.snapshot()[0].native_terminal.clone().unwrap();
        assert_eq!(pending.pending, first.active);
        assert!(windows.answer_terminal_exit(&row.window_id, &pending, true));
        let kept = registry
            .claim_native_terminal(&windows, &row.window_id, "new-desktop")
            .unwrap();
        assert!(kept.kept);
        assert_eq!(kept.pending, pending.pending);
    }

    #[test]
    fn native_terminal_attached_removal_observes_exit_without_legacy_reaping() {
        let registry = Registry::new(test_config(64, 16, 600));
        let calls = Arc::new(AtomicUsize::new(0));
        let called = calls.clone();
        registry.install_window_reaper(WindowReaper::new(move |_| {
            called.fetch_add(1, Ordering::Relaxed);
        }));
        let first = dummy_session("legacy", Some("window"), None, false);
        *first.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
        insert_session(&registry, first);
        assert!(registry.remove("legacy"));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let sources = Arc::new(Mutex::new(Vec::new()));
        let observed = sources.clone();
        registry.install_window_reaper(WindowReaper::with_lifecycle(
            move |_, _, _, source| observed.lock().unwrap().push(source),
            |_, _| {},
        ));
        let second = dummy_session("claimed", Some("window"), None, false);
        *second.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
        insert_session(&registry, second);
        assert!(registry.remove("claimed"));
        assert_eq!(*sources.lock().unwrap(), [WindowExit::Attached]);
    }

    #[test]
    fn native_terminal_explicit_tab_close_preserves_the_surviving_exit_owner() {
        use crate::windows::{NativeTerminalExit, WindowKind, WindowRegistry};
        let dir = tempfile::tempdir().unwrap();
        let windows = Arc::new(WindowRegistry::open(dir.path().join("windows.json")));
        let row = windows.create(WindowKind::Terminal, None);
        windows
            .claim_native_terminal(&row.window_id, "native")
            .unwrap();
        let registry = Registry::new(test_config(64, 16, 600));
        let exited = windows.clone();
        let active = windows.clone();
        registry.install_window_reaper(WindowReaper::with_lifecycle(
            move |window, session, generation, _| {
                exited.defer_terminal_exit(
                    window,
                    NativeTerminalExit {
                        session: session.into(),
                        generation,
                    },
                );
            },
            move |window, session| active.set_native_terminal_session(window, session),
        ));
        let first = dummy_session("s1", Some(&row.window_id), None, false);
        let second = dummy_session("s2", Some(&row.window_id), None, false);
        for session in [&first, &second] {
            insert_session(&registry, session.clone());
            let lifecycle = registry.window_lifecycle.lock().unwrap();
            registry.window_became_active(&lifecycle, session);
        }
        assert_eq!(
            windows.snapshot()[0]
                .native_terminal
                .as_ref()
                .unwrap()
                .active
                .as_ref()
                .unwrap()
                .session,
            "s2"
        );
        assert!(registry.close("s2", CloseReason::Explicit));
        assert_eq!(
            windows.snapshot()[0]
                .native_terminal
                .as_ref()
                .unwrap()
                .active
                .as_ref()
                .unwrap()
                .session,
            "s1"
        );
        *first.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
        assert!(registry.remove("s1"));
        let pending = windows.snapshot()[0].native_terminal.clone().unwrap();
        assert_eq!(pending.pending.unwrap().session, "s1");
    }

    #[test]
    fn native_terminal_claim_and_rebind_skip_recorded_exits() {
        use crate::windows::{WindowKind, WindowRegistry};
        let dir = tempfile::tempdir().unwrap();
        let windows = Arc::new(WindowRegistry::open(dir.path().join("windows.json")));
        let row = windows.create(WindowKind::Terminal, None);
        let registry = Registry::new(test_config(64, 16, 600));
        let ended = dummy_session("ended", Some(&row.window_id), None, false);
        *ended.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
        insert_session(&registry, ended);
        assert!(registry
            .claim_native_terminal(&windows, &row.window_id, "native")
            .unwrap()
            .active
            .is_none());
        let active = windows.clone();
        registry.install_window_reaper(WindowReaper::with_lifecycle(
            |_, _, _, _| {},
            move |window, session| active.set_native_terminal_session(window, session),
        ));
        let live = dummy_session("live", Some(&row.window_id), None, false);
        insert_session(&registry, live.clone());
        {
            let lifecycle = registry.window_lifecycle.lock().unwrap();
            registry.window_became_active(&lifecycle, &live);
        }
        assert!(registry.rebind_session_window("live", Some("elsewhere".into())));
        assert!(windows.snapshot()[0]
            .native_terminal
            .as_ref()
            .unwrap()
            .active
            .is_none());
    }

    #[test]
    fn native_terminal_cleanup_selection_spares_rebound_and_replaced_sessions() {
        for replacement in [false, true] {
            let registry = Arc::new(Registry::new(test_config(64, 16, 600)));
            let old = dummy_session("shell", Some("closing"), None, false);
            insert_session(&registry, old.clone());
            let selected = vec![old.clone()];
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let cleanup_registry = registry.clone();
            let cleanup_barrier = barrier.clone();
            let cleanup = std::thread::spawn(move || {
                cleanup_barrier.wait();
                cleanup_registry.close_selected_window_sessions(
                    "closing",
                    selected,
                    CloseReason::Explicit,
                )
            });
            let current = if replacement {
                let next = dummy_session("shell", Some("surviving"), None, false);
                insert_session(&registry, next.clone());
                next
            } else {
                assert!(registry.rebind_session_window("shell", Some("surviving".into())));
                old
            };
            barrier.wait();
            assert_eq!(cleanup.join().unwrap(), 0);
            assert!(!current.closed.load(Ordering::Relaxed));
            assert!(Arc::ptr_eq(
                registry.sessions.lock().unwrap().get("shell").unwrap(),
                &current
            ));
            assert_eq!(registry.count_for_window("surviving"), 1);
        }
    }

    #[test]
    fn native_terminal_live_counts_exclude_retained_output_and_closed_sessions() {
        let registry = Registry::new(test_config(64, 16, 600));
        let live = dummy_session("live", Some("shown"), None, false);
        let exited = dummy_session("exited", Some("shown"), None, false);
        *exited.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
        let closed = dummy_session("closed", Some("shown"), None, false);
        closed.closed.store(true, Ordering::Relaxed);
        let hidden = dummy_session("hidden", Some("hidden"), None, false);
        for session in [live, exited, closed, hidden] {
            insert_session(&registry, session);
        }
        assert_eq!(registry.live_count(), 2);
        assert_eq!(registry.count_for_window("shown"), 1);
        assert_eq!(registry.count_for_window("hidden"), 1);
        assert_eq!(registry.count_for_window("absent"), 0);
    }

    #[test]
    fn native_terminal_exit_handoff_precedes_page_for_attached_and_detached_sessions() {
        use crate::windows::{NativeTerminalExit, WindowKind, WindowRegistry};
        for attached in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let windows = Arc::new(WindowRegistry::open(dir.path().join("windows.json")));
            let row = windows.create(WindowKind::Terminal, None);
            windows
                .claim_native_terminal(&row.window_id, "native-before-page")
                .unwrap();
            let registry = Registry::new(test_config(1024, 4, 10));
            let exited = windows.clone();
            let active = windows.clone();
            registry.install_window_reaper(WindowReaper::with_lifecycle(
                move |window, session, generation, _| {
                    assert!(exited.defer_terminal_exit(
                        window,
                        NativeTerminalExit {
                            session: session.into(),
                            generation
                        }
                    ));
                    assert!(!exited.remove_terminal(window));
                },
                move |window, session| active.set_native_terminal_session(window, session),
            ));
            let handle = registry.create(opts_with_window(&row.window_id)).unwrap();
            let id = handle.id().to_owned();
            let session = registry.sessions.lock().unwrap().get(&id).unwrap().clone();
            let generation = session.generation;
            *session.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
            if attached {
                assert!(registry.remove_incarnation(&handle));
                session.close(CloseReason::Shutdown);
                drop(handle);
            } else {
                drop(handle);
                assert_eq!(registry.reap_exited(), 1);
            }
            let claim = windows.snapshot()[0].native_terminal.clone().unwrap();
            assert_eq!(
                claim.pending,
                Some(NativeTerminalExit {
                    session: id,
                    generation
                })
            );
            assert!(windows.answer_terminal_exit(&row.window_id, &claim, true));
            assert!(windows.snapshot()[0].native_terminal.as_ref().unwrap().kept);
        }
    }

    fn native_claim_fixture() -> (
        tempfile::TempDir,
        Arc<crate::windows::WindowRegistry>,
        String,
        crate::windows::NativeTerminalClaim,
    ) {
        use crate::windows::{NativeTerminalExit, WindowKind, WindowRegistry};
        let dir = tempfile::tempdir().unwrap();
        let windows = Arc::new(WindowRegistry::open(dir.path().join("windows.json")));
        let row = windows.create(WindowKind::Terminal, None);
        windows
            .claim_native_terminal(&row.window_id, "native")
            .unwrap();
        windows.set_native_terminal_session(
            &row.window_id,
            Some(NativeTerminalExit {
                session: "exited".into(),
                generation: 1,
            }),
        );
        assert!(windows.defer_terminal_exit(
            &row.window_id,
            NativeTerminalExit {
                session: "exited".into(),
                generation: 1
            }
        ));
        let claim = windows.snapshot()[0].native_terminal.clone().unwrap();
        (dir, windows, row.window_id, claim)
    }

    #[test]
    fn native_terminal_rebind_holds_admission_through_claim_invalidation() {
        use std::sync::Barrier;
        for keep in [false, true] {
            let (_dir, windows, window, old) = native_claim_fixture();
            let registry = Arc::new(Registry::new(test_config(1024, 4, 10)));
            insert_session(
                &registry,
                dummy_session("new-work", Some("source"), None, false),
            );
            let entered = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let active_windows = windows.clone();
            let (entered_hook, release_hook) = (entered.clone(), release.clone());
            let target = window.clone();
            registry.install_window_reaper(WindowReaper::with_lifecycle(
                |_, _, _, _| {},
                move |window, active| {
                    if window == target {
                        entered_hook.wait();
                        release_hook.wait();
                    }
                    active_windows.set_native_terminal_session(window, active);
                },
            ));
            let worker = registry.clone();
            let target = window.clone();
            let rebind =
                std::thread::spawn(move || worker.rebind_session_window("new-work", Some(target)));
            entered.wait();
            // The old claim still matches here. It cannot be answered while
            // the admitted rebind is between its map update and row update,
            // while `sessions` stays unlocked for shutdown.
            let locked = registry.window_lifecycle.try_lock().is_err();
            let sessions_unlocked = registry.sessions.try_lock().is_ok();
            assert_eq!(windows.snapshot()[0].native_terminal.as_ref(), Some(&old));
            release.wait();
            assert!(rebind.join().unwrap());
            assert!(locked, "native answer could enter the rebind/claim gap");
            assert!(
                sessions_unlocked,
                "reaper callback held sessions lock and would block shutdown"
            );
            assert!(registry.native_window_idle(&window).is_none());
            assert!(!windows.answer_terminal_exit(&window, &old, keep));
            assert_eq!(
                registry.sessions.lock().unwrap()["new-work"]
                    .window_id()
                    .as_deref(),
                Some(window.as_str())
            );
            registry.close_all(CloseReason::Shutdown);
        }
    }

    #[test]
    fn native_terminal_answer_before_rebind_keeps_new_work_at_its_source() {
        use std::sync::Barrier;
        for keep in [false, true] {
            let (_dir, windows, window, old) = native_claim_fixture();
            let registry = Arc::new(Registry::new(test_config(1024, 4, 10)));
            insert_session(
                &registry,
                dummy_session("new-work", Some("source"), None, false),
            );
            let active = windows.clone();
            registry.install_window_reaper(WindowReaper::with_lifecycle(
                |_, _, _, _| {},
                move |window, session| active.set_native_terminal_session(window, session),
            ));
            let mut idle = registry.native_window_idle(&window).unwrap();
            let ready = Arc::new(Barrier::new(2));
            let worker_ready = ready.clone();
            let worker = registry.clone();
            let target = window.clone();
            let rebind = std::thread::spawn(move || {
                worker_ready.wait();
                worker.rebind_session_window("new-work", Some(target))
            });
            ready.wait();
            assert!(windows.answer_terminal_exit(&window, &old, keep));
            if !keep {
                idle.mark_closed();
            }
            drop(idle);
            assert_eq!(rebind.join().unwrap(), keep);
            let session = registry.sessions.lock().unwrap()["new-work"].clone();
            assert!(!session.closed.load(Ordering::Relaxed));
            if keep {
                let claim = windows.snapshot()[0].native_terminal.clone().unwrap();
                assert!(claim.pending.is_none());
                assert!(!claim.kept);
                assert_eq!(claim.active.unwrap().session, "new-work");
            } else {
                assert_eq!(session.window_id().as_deref(), Some("source"));
                assert_eq!(registry.forget_window(&window), 0);
            }
            registry.close_all(CloseReason::Shutdown);
        }
    }

    #[test]
    fn native_terminal_old_exit_cannot_overwrite_concurrent_new_work() {
        use crate::windows::NativeTerminalExit;
        use std::sync::Barrier;
        let (_dir, windows, window, _) = native_claim_fixture();
        let registry = Arc::new(Registry::new(test_config(1024, 4, 10)));
        let old = dummy_session("exited", Some(&window), None, false);
        *old.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
        windows.set_native_terminal_session(
            &window,
            Some(NativeTerminalExit {
                session: old.id.clone(),
                generation: old.generation,
            }),
        );
        insert_session(
            &registry,
            dummy_session("new-work", Some("source"), None, false),
        );
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (entered_hook, release_hook) = (entered.clone(), release.clone());
        let exited_windows = windows.clone();
        let active_windows = windows.clone();
        registry.install_window_reaper(WindowReaper::with_lifecycle(
            move |window, session, generation, _| {
                entered_hook.wait();
                release_hook.wait();
                exited_windows.defer_terminal_exit(
                    window,
                    NativeTerminalExit {
                        session: session.into(),
                        generation,
                    },
                );
            },
            move |window, session| active_windows.set_native_terminal_session(window, session),
        ));
        let worker = registry.clone();
        let exiting =
            std::thread::spawn(move || worker.window_session_exited(&old, WindowExit::Attached));
        entered.wait();
        let locked = registry.window_lifecycle.try_lock().is_err();
        let sessions_unlocked = registry.sessions.try_lock().is_ok();
        let worker = registry.clone();
        let target = window.clone();
        let rebind =
            std::thread::spawn(move || worker.rebind_session_window("new-work", Some(target)));
        release.wait();
        exiting.join().unwrap();
        assert!(rebind.join().unwrap());
        assert!(
            locked,
            "new work could publish between exit eligibility and its row update"
        );
        assert!(
            sessions_unlocked,
            "reaper callback held sessions lock and would block shutdown"
        );
        let claim = windows.snapshot()[0].native_terminal.clone().unwrap();
        assert!(claim.pending.is_none());
        assert_eq!(claim.active.as_ref().unwrap().session, "new-work");
        // Even a delayed old-generation callback cannot replace that active
        // identity after the admission lock is released.
        assert!(windows.defer_terminal_exit(
            &window,
            NativeTerminalExit {
                session: "exited".into(),
                generation: 1
            }
        ));
        assert_eq!(windows.snapshot()[0].native_terminal.as_ref(), Some(&claim));
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn reap_exited_fires_the_window_reaper_for_a_dead_detached_session() {
        // A standalone terminal's PTY exits while detached -> reap_exited
        // closes the session AND fires the window-reaper hook with its
        // window_id, so the host can drop the window-feed row with it.
        let registry = Registry::new(test_config(1024, 4, 10));
        let reaped: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&reaped);
        registry.install_window_reaper(WindowReaper::new(move |window_id: &str| {
            sink.lock().unwrap().push(window_id.to_string());
        }));
        let handle = registry.create(opts_with_window("win-term")).unwrap();
        drop(handle); // detached
        {
            let sessions = registry.sessions.lock().unwrap();
            let session = sessions.values().next().unwrap();
            *session.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
        }
        assert_eq!(registry.reap_exited(), 1);
        assert_eq!(*reaped.lock().unwrap(), vec!["win-term".to_string()]);
    }

    #[test]
    fn pruner_shutdown_closes_live_sessions_while_reaper_is_held() {
        struct ReleaseReaper(Option<std::sync::mpsc::Sender<()>>);

        impl Drop for ReleaseReaper {
            fn drop(&mut self) {
                if let Some(release) = self.0.take() {
                    let _ = release.send(());
                }
            }
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let registry = Arc::new(Registry::new(test_config(1024, 4, 10)));
        let held = Arc::new(AtomicBool::new(false));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release = ReleaseReaper(Some(release_tx));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let held_in_reaper = Arc::clone(&held);
        // The host's window reaper saves synchronously. Holding its callback
        // models a save that has entered a filesystem call and cannot yield.
        registry.install_window_reaper(WindowReaper::new(move |_| {
            held_in_reaper.store(true, Ordering::SeqCst);
            let _ = entered_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
            held_in_reaper.store(false, Ordering::SeqCst);
        }));

        let live = registry.create(opts_with_window("win-live")).unwrap();
        let dead = registry.create(opts_with_window("win-dead")).unwrap();
        drop(dead);
        {
            let sessions = registry.sessions.lock().unwrap();
            let session = sessions
                .values()
                .find(|session| session.window_id().as_deref() == Some("win-dead"))
                .unwrap();
            *session.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
        }

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let pruner = {
            let _enter = runtime.enter();
            Arc::clone(&registry).spawn_pruner(shutdown_rx)
        };
        let mut owner = crate::tenant::TenantTaskOwner::new(Arc::new(shutdown_tx), vec![pruner]);
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("pruner entered the held reaper");

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let closing_registry = Arc::clone(&registry);
        let closing_held = Arc::clone(&held);
        runtime.spawn(async move {
            owner.shutdown().await;
            let _ = done_tx.send((closing_held.load(Ordering::SeqCst), closing_registry.len()));
        });
        let stopped = done_rx.recv_timeout(Duration::from_secs(7));
        drop(release);
        let (held_at_return, remaining_at_return) =
            stopped.expect("shutdown waits for the held reaper");
        assert!(held_at_return, "reaper still held at return");
        assert_eq!(
            remaining_at_return, 0,
            "the stop arm closed the live session"
        );
        drop(live);
        runtime.shutdown_timeout(Duration::from_secs(2));
    }

    #[test]
    fn reap_exited_does_not_fire_the_window_reaper_for_an_attached_session() {
        // The guard: an attached dead terminal is KEPT (a viewer sees the final
        // output), so the window-reaper must NOT fire and the window stays.
        let registry = Registry::new(test_config(1024, 4, 10));
        let reaped: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&reaped);
        registry.install_window_reaper(WindowReaper::new(move |window_id: &str| {
            sink.lock().unwrap().push(window_id.to_string());
        }));
        let _handle = registry.create(opts_with_window("win-viewed")).unwrap(); // attached
        {
            let sessions = registry.sessions.lock().unwrap();
            let session = sessions.values().next().unwrap();
            *session.exit.lock().unwrap() = Some(TerminalExit::Code { code: 0 });
        }
        assert_eq!(registry.reap_exited(), 0);
        assert!(reaped.lock().unwrap().is_empty());
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn reap_window_layout_fires_the_blob_reaper() {
        // The explicit-discard hook: the host calls reap_window_layout so a
        // discarded terminal window's durable layout blob is dropped too.
        let registry = Registry::new(test_config(1024, 4, 10));
        let reaped: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&reaped);
        registry.install_blob_reaper(BlobReaper::new(move |window_id: &str| {
            sink.lock().unwrap().push(window_id.to_string());
        }));
        registry.reap_window_layout("win-blob");
        assert_eq!(*reaped.lock().unwrap(), vec!["win-blob".to_string()]);
    }

    #[test]
    fn reap_window_layout_is_a_noop_without_a_blob_reaper() {
        // Workspace / ephemeral / control tenants install no hook; the call must
        // be a harmless no-op, never a panic.
        let registry = Registry::new(test_config(1024, 4, 10));
        registry.reap_window_layout("win-none");
    }

    #[test]
    fn session_summaries_carry_the_owning_window_id() {
        // cs term list resolves each session's owning window from this field.
        let registry = Registry::new(test_config(4096, 4, 60));
        let _h = registry.create(opts_with_window("win-sum")).unwrap();
        let summaries = registry.session_summaries();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].window_id.as_deref(), Some("win-sum"));
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn session_summaries_carry_the_attached_pane_side_and_tab() {
        // cs term list traces window -> pane -> side -> tab; the coordinates
        // ride the WS attach query and are recorded best-effort.
        let registry = Registry::new(test_config(4096, 4, 60));
        let handle = registry
            .get_or_create_for_ws(
                None,
                None,
                opts_with_window("win-pt"),
                TerminalPlacement {
                    pane_id: Some("pane-7".to_string()),
                    side: Some(PaneSide::B),
                    tab_id: Some("tab-3".to_string()),
                },
                None,
                None,
            )
            .unwrap();
        let id = handle.id().to_string();
        let summaries = registry.session_summaries();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].pane_id.as_deref(), Some("pane-7"));
        assert_eq!(summaries[0].side, Some(PaneSide::B));
        assert_eq!(summaries[0].tab_id.as_deref(), Some("tab-3"));

        // A reattach (split/move into another pane) re-binds the pane id; a
        // `None` on either axis leaves the prior value untouched.
        drop(handle);
        let _re = registry
            .get_or_create_for_ws(
                Some(&id),
                Some(0),
                opts_with_window("win-pt"),
                TerminalPlacement {
                    pane_id: Some("pane-9".to_string()),
                    ..TerminalPlacement::default()
                },
                None,
                None,
            )
            .unwrap();
        let summaries = registry.session_summaries();
        assert_eq!(summaries[0].pane_id.as_deref(), Some("pane-9"));
        assert_eq!(summaries[0].side, Some(PaneSide::B));
        assert_eq!(summaries[0].tab_id.as_deref(), Some("tab-3"));

        // A side-only move keeps the terminal socket mounted and refreshes
        // placement through its client frame.
        assert!(registry.update_session_layout(&id, None, Some(PaneSide::A), None));
        assert_eq!(registry.session_summaries()[0].side, Some(PaneSide::A));
        registry.close_all(CloseReason::Shutdown);
    }

    // A close whose child is never confirmed ended (a wedged controller, or a
    // restored child that would not die) is reported as still running with
    // its pid, so `cs terminal close` cannot acknowledge it as closed.
    #[test]
    fn close_and_wait_reports_a_child_that_did_not_end() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let (session, commands) =
            test_agent_session(1024, "s-wedged", Some("@@Wedged"), None, None, &[]);
        register_session(&registry, &session);

        let closed =
            registry.close_matching_and_wait(Some("@@Wedged"), None, Duration::from_millis(50));

        assert!(matches!(commands.try_recv(), Ok(PtyCommand::Kill)));
        assert_eq!(
            closed,
            vec![ClosedSession {
                name: Some("@@Wedged".into()),
                pid: None,
                ended: false,
            }]
        );
        assert_eq!(registry.len(), 0);
    }

    // The child of a closed session is reaped before the close returns, even
    // one that ignores the hangup a terminal close sends.
    #[cfg(unix)]
    #[test]
    fn close_and_wait_reaps_a_child_that_ignores_sighup() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let _handle = registry
            .create(CreateOptions {
                tab_name: Some("@@Stubborn".into()),
                command: Some("trap '' HUP; exec sleep 600".into()),
                ..opts_with_window("win-stubborn")
            })
            .unwrap();
        let pid = registry.live_child_pids()[0];

        let closed = registry.close_matching_and_wait(Some("@@Stubborn"), None, CLOSE_EXIT_BOUND);

        assert_eq!(closed.len(), 1);
        assert!(
            closed[0].ended,
            "the close did not see the child end: {closed:?}"
        );
        let pid = rustix::process::Pid::from_raw(pid as i32).expect("a child pid");
        assert!(
            rustix::process::test_kill_process(pid).is_err(),
            "the child of a closed session is still in the process table"
        );
    }

    // An explicit close is remembered, so a window reattaching the closed tab
    // is refused instead of handed a fresh shell under the tab's name. Other
    // close reasons keep the reconnect-creates-a-shell behaviour.
    #[test]
    fn a_reattach_to_an_explicitly_closed_session_is_refused() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let closed = registry
            .create(CreateOptions {
                tab_name: Some("@@Gone".into()),
                ..opts_with_window("win-gone")
            })
            .unwrap();
        let closed_id = closed.id().to_owned();
        drop(closed);
        let idle = registry
            .create(CreateOptions {
                tab_name: Some("@@Idle".into()),
                ..opts_with_window("win-gone")
            })
            .unwrap();
        let idle_id = idle.id().to_owned();
        drop(idle);
        assert!(registry.close(&closed_id, CloseReason::Explicit));
        assert!(registry.close(&idle_id, CloseReason::Idle));

        let reattach = registry.get_or_create(
            Some(&closed_id),
            Some(0),
            CreateOptions {
                tab_name: Some("@@Gone".into()),
                ..opts_with_window("win-gone")
            },
        );
        assert!(matches!(reattach, Err(CreateError::Closed)), "{reattach:?}");
        assert_eq!(registry.len(), 0);

        let reconnect = registry
            .get_or_create(
                Some(&idle_id),
                Some(0),
                CreateOptions {
                    tab_name: Some("@@Idle".into()),
                    ..opts_with_window("win-gone")
                },
            )
            .expect("a session closed for idleness still reopens");
        assert_ne!(reconnect.id(), idle_id);
        drop(reconnect);
        registry.close_all(CloseReason::Shutdown);
    }

    // A session removed after its exit is remembered with that exit: a window
    // reattaching its tab is told of the exit and its code, instead of being
    // handed a fresh shell under the tab.
    #[test]
    fn a_reattach_to_a_removed_exited_session_is_refused_with_its_exit() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let mut handle = registry.create(opts_with_command("exit 7")).unwrap();
        let id = handle.id().to_owned();
        let (exit_tx, exit_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || loop {
            match handle.rx.blocking_recv() {
                Ok(SessionEvent::Exit(exit)) => {
                    let _ = exit_tx.send(exit);
                    return;
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        });
        assert_eq!(
            exit_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the child exits"),
            TerminalExit::Code { code: 7 }
        );
        assert!(registry.remove(&id));
        let reattach = registry.get_or_create(Some(&id), Some(0), opts_with_window("win-exit"));
        assert_eq!(
            reattach
                .as_ref()
                .map(|handle| handle.id().to_owned())
                .map_err(|error| format!("{error:?}")),
            Err("Exited(Code { code: 7 })".to_owned()),
            "a reattach naming the removed exited id"
        );
        assert_eq!(registry.len(), 0, "the reattach makes no session");
    }

    #[test]
    fn close_matching_closes_by_tab_name_and_leaves_others() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let _a = registry
            .create(CreateOptions {
                tab_name: Some("@@Alice".into()),
                ..opts_with_window("win-a")
            })
            .unwrap();
        let _b = registry
            .create(CreateOptions {
                tab_name: Some("@@Bob".into()),
                ..opts_with_window("win-b")
            })
            .unwrap();
        assert_eq!(registry.close_matching(Some("@@Alice"), None), 1);
        assert_eq!(registry.len(), 1);
        // A selector that matches nothing closes nothing.
        assert_eq!(registry.close_matching(Some("@@Nobody"), None), 0);
        assert_eq!(registry.len(), 1);
        registry.close_all(CloseReason::Shutdown);
    }

    #[cfg(any(unix, windows))]
    fn assert_close_reaps_child() {
        let registry = Registry::new(test_config(4096, 8, 60));
        let handle = registry.create(opts_with_window("win-close-reap")).unwrap();
        let id = handle.id().to_string();
        let pid = registry.live_child_pids()[0];

        assert!(registry.close(&id, CloseReason::Explicit));
        wait_for_process_to_disappear(pid);
    }

    #[cfg(any(unix, windows))]
    fn assert_restart_reaps_old_child() {
        let registry = Registry::new(test_config(4096, 8, 60));
        let handle = registry
            .create(opts_with_window("win-restart-reap"))
            .unwrap();
        let id = handle.id().to_string();
        let old_pid = registry.live_child_pids()[0];

        assert!(registry.restart(&id, RestartOverrides::default()).unwrap());
        wait_for_process_to_disappear(old_pid);
        registry.close_all(CloseReason::Shutdown);
    }

    #[cfg(unix)]
    #[test]
    fn close_reaps_child_pid_on_unix() {
        assert_close_reaps_child();
    }

    #[cfg(unix)]
    #[test]
    fn restart_reaps_old_child_pid_on_unix() {
        assert_restart_reaps_old_child();
    }

    #[cfg(unix)]
    #[test]
    fn close_forces_and_reaps_hup_immune_child() {
        let registry = Registry::new(test_config(4096, 8, 60));
        let mut opts = opts_with_window("win-hup-immune");
        // `%s` keeps the readiness marker out of the command text, so only the
        // shell can print it, after it has run the `trap`.
        opts.command = Some(
            "trap '' HUP TERM; printf 'CHAN_HUP_IMMUNE_<%s>' READY; while :; do sleep 1; done"
                .into(),
        );
        let mut handle = registry.create(opts).unwrap();
        let id = handle.id().to_string();
        let pid = registry.live_child_pids()[0];
        wait_for_output(&mut handle, b"CHAN_HUP_IMMUNE_<READY>");

        assert!(registry.close(&id, CloseReason::Explicit));
        wait_for_process_to_disappear(pid);
    }

    #[cfg(windows)]
    #[test]
    fn conpty_close_reaps_child_process() {
        assert_close_reaps_child();
    }

    #[cfg(windows)]
    #[test]
    fn conpty_restart_reaps_old_child_process() {
        assert_restart_reaps_old_child();
    }

    /// Measurement for OSC 7501 support: whether a report a child prints
    /// inside a ConPTY session reaches `record_output` intact and in order,
    /// through the two routes an emitter has on Windows, the console writer
    /// and a raw write on the standard output handle. A failure prints every
    /// byte the session recorded, escaped, so the run itself is the reading.
    #[cfg(windows)]
    #[test]
    fn conpty_delivers_child_osc_7501_reports_to_record_output() {
        fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
            haystack
                .windows(needle.len())
                .position(|window| window == needle)
        }
        fn escaped(bytes: &[u8]) -> String {
            bytes
                .iter()
                .map(|b| match b {
                    0x20..=0x7e => (*b as char).to_string(),
                    _ => format!("\\x{b:02x}"),
                })
                .collect()
        }
        let registry = Registry::new(test_config(65536, 8, 60));
        let mut opts = opts_with_window("win-osc7501-measure");
        opts.profile = Some("windows-powershell".into());
        opts.command = Some(
            concat!(
                "$e = [char]27; $b = [char]7; ",
                "[Console]::Out.Write($e + ']7501;state=working:app=probe' + $e + '\\'); ",
                "[Console]::Out.Write($e + ']7501;state=done:app=probe' + $b); ",
                "[Console]::Out.Flush(); ",
                "$s = [Console]::OpenStandardOutput(); ",
                "$raw = [Text.Encoding]::ASCII.GetBytes($e + ']7501;state=idle:app=raw' + $e + '\\'); ",
                "$s.Write($raw, 0, $raw.Length); $s.Flush(); ",
                "[Console]::Out.Write('OSC7501_MEASURE_END'); [Console]::Out.Flush()"
            )
            .into(),
        );
        let mut handle = registry.create(opts).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let mut seen: Vec<u8> = Vec::new();
        for chunk in handle.replay.drain(..) {
            seen.extend_from_slice(&chunk);
        }
        while find(&seen, b"OSC7501_MEASURE_END").is_none() {
            while let Ok(event) = handle.rx.try_recv() {
                if let SessionEvent::Output(data) = event {
                    seen.extend_from_slice(&data);
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the marker never arrived; recorded so far: {}",
                escaped(&seen)
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let recorded = escaped(&seen);
        let console_st = find(&seen, b"\x1b]7501;state=working:app=probe\x1b\\");
        let console_bel = find(&seen, b"\x1b]7501;state=done:app=probe\x07");
        let raw_st = find(&seen, b"\x1b]7501;state=idle:app=raw\x1b\\");
        let end = find(&seen, b"OSC7501_MEASURE_END");
        assert!(
            console_st.is_some(),
            "console-written ESC-backslash report not intact; recorded: {recorded}"
        );
        assert!(
            console_bel.is_some(),
            "console-written BEL report not intact; recorded: {recorded}"
        );
        assert!(
            raw_st.is_some(),
            "raw stdout-handle report not intact; recorded: {recorded}"
        );
        assert!(
            console_st < console_bel && console_bel < raw_st && raw_st < end,
            "reports arrived out of order; recorded: {recorded}"
        );
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn restart_signals_restarted_not_closed_on_the_old_channel() {
        // Restart-reconcile contract: a restart broadcasts
        // `Restarted` (never `Closed`/`Exit`) on the OLD channel, so the /ws
        // reader re-attaches to the relaunched session under the SAME id
        // instead of dropping the tab. The id stays live afterwards.
        let registry = Registry::new(test_config(4096, 8, 60));
        let mut handle = registry.create(opts_with_window("win-restart")).unwrap();
        let id = handle.id().to_string();
        assert!(registry.restart(&id, RestartOverrides::default()).unwrap());
        let mut saw_restarted = false;
        while let Ok(event) = handle.rx.try_recv() {
            match event {
                SessionEvent::Restarted => saw_restarted = true,
                SessionEvent::Closed(_) | SessionEvent::Exit(_) => {
                    panic!("restart must not broadcast Closed/Exit on the old channel")
                }
                _ => {}
            }
        }
        assert!(
            saw_restarted,
            "restart must broadcast Restarted on the old channel"
        );
        // The id still resolves to a live, relaunched session.
        assert!(registry.attach_for_ws(&id, None, None).is_some());
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn generation_bumps_on_restart() {
        // The per-PTY-life epoch must advance on restart: the session keeps its
        // id but the ring/`seq` reset to 0, so a reattach with a stale `since`
        // cursor would silently desync. The bumped generation is the client's
        // cache-invalidation signal (see `get_or_create_for_ws`'s gate).
        let registry = Registry::new(test_config(4096, 8, 60));
        let first = registry.create(opts_with_window("win-gen")).unwrap();
        let id = first.id().to_string();
        let gen1 = first.generation;
        drop(first);
        assert!(registry.restart(&id, RestartOverrides::default()).unwrap());
        let second = registry.attach(&id, None).unwrap();
        assert!(
            second.generation > gen1,
            "restart must mint a higher generation (was {gen1}, got {})",
            second.generation
        );
        registry.close_all(CloseReason::Shutdown);
    }

    #[tokio::test]
    async fn reattach_honors_since_only_on_matching_generation() {
        // A reattach that echoes a generation resumes from `since` only when
        // that generation still matches the live session; a mismatch forces a
        // full replay so a stale cursor never yields a silently-truncated
        // screen.
        let registry = Registry::new(test_config(1 << 16, 4, 60));
        let mut first = registry.create(opts_with_window("win-gate")).unwrap();
        let id = first.id().to_string();
        let gen = first.generation;
        // Drive output so the ring is non-empty and `seq` advances.
        first.send_input(b"echo chan-gate-probe\n");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut got_output = false;
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, first.rx.recv()).await {
                Ok(Ok(SessionEvent::Output(_))) => {
                    got_output = true;
                    break;
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => break,
            }
        }
        assert!(got_output, "session produced no output to seed the ring");
        let end = registry.attach(&id, None).unwrap().seq;
        assert!(end > 0, "seq did not advance past 0");
        // Matching generation: `since` honored -> a small delta from `end`.
        let matched = registry
            .get_or_create_for_ws(
                Some(&id),
                Some(end),
                opts_with_window("win-gate"),
                TerminalPlacement::default(),
                Some(gen),
                None,
            )
            .unwrap();
        // Mismatched generation: `since` ignored -> full ring replay. The full
        // replay carries the pre-`end` history the delta omits, so it is
        // strictly larger -- robust to any trailing prompt output both observe.
        let mismatched = registry
            .get_or_create_for_ws(
                Some(&id),
                Some(end),
                opts_with_window("win-gate"),
                TerminalPlacement::default(),
                Some(gen + 1),
                None,
            )
            .unwrap();
        assert!(
            mismatched.replay.concat().len() > matched.replay.concat().len(),
            "a mismatched generation must replay more (full ring) than the matched delta"
        );
        assert!(!matched.replaces_view, "the live generation resumes");
        assert!(
            mismatched.replaces_view,
            "another generation is an earlier life's view, which needs a reset"
        );
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn cross_window_move_rebinds_window_and_survives_source_discard() {
        // Move invariant: a terminal dragged from window A to window B must
        // re-home to B on reattach, so A's discard (it emptied out) does NOT
        // reap the moved session -- only sessions STILL bound to A.
        let registry = Registry::new(test_config(1024, 4, 10));
        // Opened in window A...
        let handle = registry.create(opts_with_window("win-a")).unwrap();
        let id = handle.id().to_string();
        drop(handle); // the move detaches it from the source

        // ...dragged to window B: B reattaches by id with window_id=B.
        let reattached = registry
            .get_or_create_for_ws(
                Some(&id),
                Some(0),
                opts_with_window("win-b"),
                TerminalPlacement::default(),
                None,
                None,
            )
            .expect("reattach");
        assert_eq!(
            reattached.id(),
            id,
            "reattached the SAME session (no respawn)"
        );
        drop(reattached);

        // The SOURCE window A discards. It must reap nothing -- the session
        // moved to B.
        assert_eq!(
            registry.forget_window("win-a"),
            0,
            "discarding the source must not reap the moved session"
        );
        assert_eq!(registry.len(), 1, "the moved session survives");
        assert!(registry.attach(&id, None).is_some(), "moved PTY still live");

        // Discarding B (its true owner now) reaps it.
        assert_eq!(registry.forget_window("win-b"), 1);
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn a_move_out_keeps_the_moved_session_through_the_source_windows_discard() {
        // A window's only terminal is dragged to another window. The source
        // empties, sends its move-out DELETE (`unpersist_window` naming the
        // moved session), and then asks the desktop host to close the window,
        // whose discard runs `forget_window` on every tenant. The target's attach is asynchronous
        // and can arrive after both, so the session must still be live for it.
        let registry = Registry::new(test_config(1024, 4, 10));
        let handle = registry.create(opts_with_window("win-a")).unwrap();
        let id = handle.id().to_string();
        drop(handle);
        registry.mark_window_persisted("win-a");

        registry.unpersist_window("win-a", Some(&id));
        assert_eq!(
            registry.forget_window("win-a"),
            0,
            "the source window's discard must not reap the session it moved out"
        );
        let reattached = registry
            .get_or_create_for_ws(
                Some(&id),
                Some(0),
                opts_with_window("win-b"),
                TerminalPlacement::default(),
                None,
                None,
            )
            .expect("the target attaches after the source window closed");
        assert_eq!(reattached.id(), id, "the same session, not a fresh shell");
        drop(reattached);

        // The exemption covers only what the move carried: a session the
        // source window opens afterwards is reaped by its next discard.
        let later = registry.create(opts_with_window("win-a")).unwrap();
        drop(later);
        assert_eq!(registry.forget_window("win-a"), 1);
        assert_eq!(registry.forget_window("win-b"), 1);
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn cap_exceeded_refuses_create() {
        let registry = Registry::new(test_config(1024, 1, 10));
        let _first = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let err = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap_err();
        assert!(matches!(err, CreateError::Capped));
    }

    #[test]
    fn fd_headroom_keeps_terminal_spawns_away_from_process_limit() {
        assert!(fd_headroom_allows(100, 256, TERMINAL_SESSION_FD_ESTIMATE));
        assert!(!fd_headroom_allows(216, 256, TERMINAL_SESSION_FD_ESTIMATE));
    }

    #[test]
    fn get_or_create_without_session_id_creates_fresh_even_for_same_window_and_tab_name() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let first = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: Some("B19v2".into()),
                tab_group: None,
                window_id: Some("window-a".into()),
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let first_id = first.id().to_string();

        let second = registry
            .get_or_create(
                None,
                Some(0),
                CreateOptions {
                    size: test_size(),
                    tab_name: Some("B19v2".into()),
                    tab_group: None,
                    window_id: Some("window-a".into()),
                    mcp_env: true,
                    cwd: None,
                    command: None,
                    env: Default::default(),
                    profile: None,
                },
            )
            .unwrap();

        assert_ne!(second.id(), first_id);
        assert_eq!(registry.len(), 2);
        registry.close(&first_id, CloseReason::Explicit);
        registry.close(second.id(), CloseReason::Explicit);
    }

    #[test]
    fn get_or_create_without_session_id_does_not_match_ambiguous_window_tab_identity() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let first = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: Some("dup".into()),
                tab_group: None,
                window_id: Some("window-a".into()),
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let second = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: Some("dup".into()),
                tab_group: None,
                window_id: Some("window-a".into()),
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();

        let third = registry
            .get_or_create(
                None,
                Some(0),
                CreateOptions {
                    size: test_size(),
                    tab_name: Some("dup".into()),
                    tab_group: None,
                    window_id: Some("window-a".into()),
                    mcp_env: true,
                    cwd: None,
                    command: None,
                    env: Default::default(),
                    profile: None,
                },
            )
            .unwrap();

        assert_ne!(third.id(), first.id());
        assert_ne!(third.id(), second.id());
        assert_eq!(registry.len(), 3);
        registry.close(first.id(), CloseReason::Explicit);
        registry.close(second.id(), CloseReason::Explicit);
        registry.close(third.id(), CloseReason::Explicit);
    }

    // POSIX printf plus parameter expansion; not valid under the Windows
    // default shell (PowerShell).
    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_uses_configured_default_term() {
        // TERM env var on the spawned shell honors
        // `TerminalConfig::default_term`. A bare `printf "$TERM"`
        // command exits immediately so the captured tail of output
        // contains the env value we set, not interactive shell noise.
        let mut config = test_config(4096, 4, 60);
        config.terminal.default_term = "tmux-256color".into();
        let registry = Arc::new(Registry::new(config));
        let mut handle = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some("printf 'TERM=<%s>\\n' \"$TERM\"".into()),
                env: Default::default(),
                profile: None,
            })
            .unwrap();

        let out = collect_until(&mut handle, "TERM=<tmux-256color>", Duration::from_secs(5)).await;
        assert!(
            out.contains("TERM=<tmux-256color>"),
            "PTY did not echo configured TERM: {out:?}"
        );
        registry.close(handle.id(), CloseReason::Explicit);
    }

    // POSIX printf plus parameter expansion; not valid under the Windows
    // default shell (PowerShell).
    #[cfg(unix)]
    #[tokio::test]
    async fn every_spawn_exports_chan_terminal_ghostty() {
        // No workspace window, control socket, or MCP environment participates
        // in these spawns. Reading from the child proves CHAN_TERMINAL survives
        // the shared environment scrub, on a create and on a restart alike.
        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        let mut original = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let original_id = original.id().to_string();
        original.send_input(b"printf 'ORIGINAL=<%s>\\n' \"$CHAN_TERMINAL\"\n");
        let original_out =
            collect_until(&mut original, "ORIGINAL=<ghostty>", Duration::from_secs(5)).await;
        assert!(
            original_out.contains("ORIGINAL=<ghostty>"),
            "a created shell does not carry CHAN_TERMINAL=ghostty: {original_out:?}"
        );

        let mut created = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some("printf 'CREATED=<%s>\\n' \"$CHAN_TERMINAL\"".into()),
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let created_out =
            collect_until(&mut created, "CREATED=<ghostty>", Duration::from_secs(5)).await;
        assert!(
            created_out.contains("CREATED=<ghostty>"),
            "a created command does not carry CHAN_TERMINAL=ghostty: {created_out:?}"
        );

        assert!(registry
            .restart(&original_id, RestartOverrides::default())
            .unwrap());
        let mut restarted = registry.attach(&original_id, None).unwrap();
        restarted.send_input(b"printf 'RESTARTED=<%s>\\n' \"$CHAN_TERMINAL\"\n");
        let restarted_out = collect_until(
            &mut restarted,
            "RESTARTED=<ghostty>",
            Duration::from_secs(5),
        )
        .await;
        assert!(
            restarted_out.contains("RESTARTED=<ghostty>"),
            "a restarted shell does not carry CHAN_TERMINAL=ghostty: {restarted_out:?}"
        );

        registry.close(created.id(), CloseReason::Explicit);
        registry.close(&original_id, CloseReason::Explicit);
    }

    #[test]
    fn declared_profiles_refresh_from_both_the_push_and_the_pull() {
        // The endpoint feeding the shell picker answers from the LIVE server
        // config. If the spawn kept reading the boot-time snapshot, the picker
        // would list a profile that clicking it silently ignores, so both
        // refresh channels, the push and the pull, have to carry profiles.
        fn profile(id: &str) -> TerminalProfile {
            TerminalProfile {
                id: id.into(),
                name: None,
                program: Some("/bin/sh".into()),
                args: None,
                kind: None,
                hidden: false,
            }
        }

        let registry = Registry::new(test_config(4096, 4, 60));
        assert!(
            registry.resolve_terminal_profiles().profiles.is_empty(),
            "boot snapshot declares none"
        );

        // The push a workspace server's config-change path makes.
        registry.set_terminal_profiles(TerminalProfilePrefs {
            profiles: vec![profile("pushed")],
            default_profile: Some("pushed".into()),
        });
        let prefs = registry.resolve_terminal_profiles();
        assert_eq!(prefs.profiles.len(), 1);
        assert_eq!(prefs.profiles[0].id, "pushed");
        assert_eq!(prefs.default_profile.as_deref(), Some("pushed"));

        // The pull a terminal-only tenant installs, which has no push channel.
        let pulled = Arc::new(Mutex::new(Some(TerminalProfilePrefs {
            profiles: vec![profile("pulled")],
            default_profile: None,
        })));
        registry.install_terminal_profiles_resolver(TerminalProfilesResolver::new({
            let pulled = pulled.clone();
            move || pulled.lock().unwrap().clone()
        }));
        assert_eq!(
            registry.resolve_terminal_profiles().profiles[0].id,
            "pulled"
        );

        // An unreadable store keeps the last good value rather than dropping
        // the user's profiles back to the boot snapshot: spawning stays
        // fail-open.
        *pulled.lock().unwrap() = None;
        assert_eq!(
            registry.resolve_terminal_profiles().profiles[0].id,
            "pulled"
        );
    }

    // systemd supervision state is a Linux-host concern, and the child half
    // reads the spawned environment with a POSIX-shell harness.
    #[cfg(unix)]
    #[test]
    fn session_spawn_scrubs_systemd_notification_env() {
        let caller = std::thread::current()
            .name()
            .expect("libtest caller name")
            .to_owned();
        let output = Command::new(std::env::current_exe().unwrap())
            .env("CHAN_SYSTEMD_ENV_SCRUB_CHILD", "1")
            .env("WATCHDOG_USEC", "30000000")
            .env("WATCHDOG_PID", std::process::id().to_string())
            .env("NOTIFY_SOCKET", "/run/chan-test-notify.sock")
            .arg("terminal_sessions::tests::session_spawn_scrubs_systemd_notification_env_child")
            .arg("--exact")
            .arg("--nocapture")
            .arg("--test-threads=2")
            .arg("--color=never")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "spawned terminal inherited systemd notification state\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("test result: ok. 1 passed;"),
            "systemd-env child did not run one test:\n{stdout}"
        );
        let passed = format!("test {caller}_child ... ok");
        assert!(
            stdout.lines().any(|line| line == passed),
            "systemd-env child did not run its caller's child: {caller}\n{stdout}"
        );
    }

    // A key chan sets for itself but not for this spawn (a windowless tab
    // has no CHAN_WINDOW_ID, no control socket is configured, MCP env is off)
    // is removed, not inherited from the server's own environment, as when
    // the server itself runs in a chan terminal.
    #[cfg(unix)]
    #[test]
    fn session_spawn_does_not_inherit_chan_keys_it_leaves_unset() {
        let caller = std::thread::current()
            .name()
            .expect("libtest caller name")
            .to_owned();
        let output = Command::new(std::env::current_exe().unwrap())
            .env("CHAN_INHERITED_KEYS_CHILD", "1")
            .env("CHAN_WINDOW_ID", "w-the-server's-own")
            .env("CHAN_CONTROL_SOCKET", "/run/the-server's-own.sock")
            .env("CHAN_LIBRARY_ID", "lib-the-server's-own")
            .env("CHAN_MCP_SOCKET", "/run/the-server's-own-mcp.sock")
            .arg("terminal_sessions::tests::session_spawn_does_not_inherit_chan_keys_it_leaves_unset_child")
            .arg("--exact")
            .arg("--nocapture")
            .arg("--test-threads=2")
            .arg("--color=never")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "spawned terminal inherited the server's own chan keys\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("test result: ok. 1 passed;"),
            "inherited-keys child did not run one test:\n{stdout}"
        );
        let passed = format!("test {caller}_child ... ok");
        assert!(
            stdout.lines().any(|line| line == passed),
            "inherited-keys child did not run its caller's child: {caller}\n{stdout}"
        );
    }

    // Gated with its parent above: only that test's re-invocation of this
    // binary makes this one do real work.
    #[cfg(unix)]
    #[tokio::test]
    async fn session_spawn_does_not_inherit_chan_keys_it_leaves_unset_child() {
        if std::env::var_os("CHAN_INHERITED_KEYS_CHILD").is_none() {
            return;
        }

        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        let mut handle = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some(
                    "sleep 0.1; printf 'KEYS=<%s|%s|%s|%s>\\n' \"$CHAN_WINDOW_ID\" \
                     \"$CHAN_CONTROL_SOCKET\" \"$CHAN_MCP_SOCKET\" \"$CHAN_LIBRARY_ID\""
                        .into(),
                ),
                env: Default::default(),
                profile: None,
            })
            .unwrap();

        let expected = "KEYS=<|||>";
        let out = collect_until(&mut handle, expected, Duration::from_secs(5)).await;
        assert!(
            out.contains(expected),
            "the server's own chan keys reached the terminal: {out:?}"
        );
        registry.close(handle.id(), CloseReason::Explicit);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn devserver_spawn_exports_its_library_id() {
        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        registry.install_library_id("lib-current".into());
        let mut handle = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some("printf 'LIB=<%s>\\n' \"$CHAN_LIBRARY_ID\"".into()),
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let out = collect_until(&mut handle, "LIB=<lib-current>", Duration::from_secs(5)).await;
        assert!(
            out.contains("LIB=<lib-current>"),
            "library id was not exported: {out:?}"
        );
        registry.close(handle.id(), CloseReason::Explicit);
    }

    // Gated with its parent above: only that test's re-invocation of this
    // binary makes this one do real work.
    #[cfg(unix)]
    #[tokio::test]
    async fn session_spawn_scrubs_systemd_notification_env_child() {
        if std::env::var_os("CHAN_SYSTEMD_ENV_SCRUB_CHILD").is_none() {
            return;
        }

        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        let mut handle = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some(
                    "sleep 0.1; printf 'WATCHDOG_USEC=<%s> WATCHDOG_PID=<%s> NOTIFY_SOCKET=<%s>\\n' \
                     \"$WATCHDOG_USEC\" \"$WATCHDOG_PID\" \"$NOTIFY_SOCKET\""
                        .into(),
                ),
                env: Default::default(),
                profile: None,
            })
            .unwrap();

        let expected = "WATCHDOG_USEC=<> WATCHDOG_PID=<> NOTIFY_SOCKET=<>";
        let out = collect_until(&mut handle, expected, Duration::from_secs(5)).await;
        assert!(
            out.contains(expected),
            "systemd notification variables reached the terminal: {out:?}"
        );
        registry.close(handle.id(), CloseReason::Explicit);
    }

    // A caller's explicit env entry reaches the child over chan's spawn
    // defaults (TERM, HOME, the colour keys, the NO_COLOR / CI removal),
    // while a key chan sets for itself keeps chan's value.
    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_env_overrides_win_over_the_spawn_defaults() {
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_string_lossy().into_owned();
        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        let env = [
            ("NO_COLOR", "1"),
            ("TERM", "dumb"),
            ("CI", "true"),
            ("CODEX_CI", "1"),
            ("FORCE_COLOR", "0"),
            ("HOME", home_path.as_str()),
            ("CHAN_TERMINAL", "caller"),
            ("CHAN_AGENT", "codex"),
            ("CHAN_HOME", "/tmp/chan-tenv-home"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
        let mut handle = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some(
                    "sleep 0.1; printf 'ENV=<%s|%s|%s|%s|%s|%s|%s|%s|%s>\\n' \"$NO_COLOR\" \"$TERM\" \
                     \"$CI\" \"$CODEX_CI\" \"$FORCE_COLOR\" \"$HOME\" \"$CHAN_TERMINAL\" \
                     \"$CHAN_AGENT\" \"$CHAN_HOME\""
                        .into(),
                ),
                env,
                profile: None,
            })
            .unwrap();

        let expected =
            format!("ENV=<1|dumb|true|1|0|{home_path}|ghostty|codex|/tmp/chan-tenv-home>");
        let out = collect_until(&mut handle, &expected, Duration::from_secs(5)).await;
        assert!(
            out.contains(&expected),
            "the child's env does not carry the caller's entries: want {expected:?}, got {out:?}"
        );
        registry.close(handle.id(), CloseReason::Explicit);
    }

    // A caller that declines colour (`NO_COLOR` set, or `TERM=dumb`) gets
    // none of chan's colour forcing, while the colour keys the server
    // inherited pass through as any inherited key does, and a caller empties
    // one to clear it. The server's env is this test's re-invocation of its
    // own binary, so the child half sees colour keys it inherited.
    #[cfg(unix)]
    #[test]
    fn a_caller_declining_colour_gets_no_colour_forcing() {
        let caller = std::thread::current()
            .name()
            .expect("libtest caller name")
            .to_owned();
        let output = Command::new(std::env::current_exe().unwrap())
            .env("CHAN_COLOUR_DECLINE_CHILD", "1")
            .env("NO_COLOR", "server")
            .env("COLORTERM", "server")
            .env("CLICOLOR", "server")
            .env("CLICOLOR_FORCE", "server")
            .env("FORCE_COLOR", "server")
            .arg("terminal_sessions::tests::a_caller_declining_colour_gets_no_colour_forcing_child")
            .arg("--exact")
            .arg("--nocapture")
            .arg("--test-threads=2")
            .arg("--color=never")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "a spawn's colour keys ignored the caller's choice\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("test result: ok. 1 passed;"),
            "colour child did not run one test:\n{stdout}"
        );
        let passed = format!("test {caller}_child ... ok");
        assert!(
            stdout.lines().any(|line| line == passed),
            "colour child did not run its caller's child: {caller}\n{stdout}"
        );
    }

    // Gated with its parent above: only that test's re-invocation of this
    // binary makes this one do real work.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_caller_declining_colour_gets_no_colour_forcing_child() {
        if std::env::var_os("CHAN_COLOUR_DECLINE_CHILD").is_none() {
            return;
        }
        let config = test_config(4096, 4, 60);
        let default_term = config.terminal.default_term.clone();
        let registry = Arc::new(Registry::new(config));
        // NO_COLOR, TERM, then the four keys chan forces colour with.
        let colour = |caller: &[(&str, &str)], expected: String, case: &'static str| {
            let registry = registry.clone();
            let env = caller
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect();
            async move {
                let mut handle = registry
                    .create(CreateOptions {
                        size: test_size(),
                        tab_name: None,
                        tab_group: None,
                        window_id: None,
                        mcp_env: false,
                        cwd: None,
                        command: Some(
                            "sleep 0.1; printf 'COLOUR=<%s|%s|%s|%s|%s|%s>\\n' \"$NO_COLOR\" \
                             \"$TERM\" \"$COLORTERM\" \"$CLICOLOR\" \"$CLICOLOR_FORCE\" \
                             \"$FORCE_COLOR\""
                                .into(),
                        ),
                        env,
                        profile: None,
                    })
                    .unwrap();
                let out = collect_until(&mut handle, &expected, Duration::from_secs(5)).await;
                assert!(
                    out.contains(&expected),
                    "{case}: want {expected:?}, got {out:?}"
                );
                registry.close(handle.id(), CloseReason::Explicit);
            }
        };

        colour(
            &[("NO_COLOR", "1")],
            format!("COLOUR=<1|{default_term}|server|server|server|server>"),
            "a caller's NO_COLOR withdraws chan's colour forcing and keeps the server's",
        )
        .await;
        colour(
            &[("TERM", "dumb")],
            "COLOUR=<server|dumb|server|server|server|server>".to_string(),
            "a caller's TERM=dumb withdraws chan's colour forcing and keeps NO_COLOR",
        )
        .await;
        colour(
            &[("NO_COLOR", "1"), ("FORCE_COLOR", "")],
            format!("COLOUR=<1|{default_term}|server|server|server|>"),
            "a caller empties an inherited forcing key to clear it",
        )
        .await;
        colour(
            &[],
            format!("COLOUR=<|{default_term}|truecolor|1|1|3>"),
            "a caller that declines nothing gets chan's colour forcing",
        )
        .await;
    }

    // POSIX printf command; not valid under the Windows default shell
    // (PowerShell). A session that inherits the tenant default records its
    // command text into the ring as a banner, and `collect_until` reads that
    // replay first, so the needle is assembled through `%s`: the banner never
    // holds it, and only the command's output can.
    #[cfg(unix)]
    #[tokio::test]
    async fn tenant_default_command_runs_when_session_omits_one() {
        // A tenant default command set after construction runs on a session
        // that brings none of its own, so a single-purpose terminal window's
        // PTY runs the given command instead of an interactive shell.
        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        registry.set_default_command(Some("printf 'DEFAULT=<%s>\\n' ran".into()));
        let mut handle = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let out = collect_until(&mut handle, "DEFAULT=<ran>", Duration::from_secs(5)).await;
        assert!(
            out.contains("DEFAULT=<ran>"),
            "tenant default command did not run: {out:?}"
        );
        registry.close(handle.id(), CloseReason::Explicit);
    }

    // POSIX printf commands; not valid under the Windows default shell
    // (PowerShell). The explicit command's needle is assembled through `%s`
    // so only its output, never a banner carrying its text, satisfies the
    // wait. The default's is spelled out, so the absence check also rejects a
    // banner of the default command.
    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_command_overrides_tenant_default() {
        // An explicit per-session command wins over the tenant default.
        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        registry.set_default_command(Some("printf 'PICK=<default>\\n'".into()));
        let mut handle = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some("printf 'PICK=<%s>\\n' explicit".into()),
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let out = collect_until(&mut handle, "PICK=<explicit>", Duration::from_secs(5)).await;
        assert!(
            out.contains("PICK=<explicit>"),
            "explicit command did not win over tenant default: {out:?}"
        );
        assert!(
            !out.contains("PICK=<default>"),
            "tenant default ran despite an explicit command: {out:?}"
        );
        registry.close(handle.id(), CloseReason::Explicit);
    }

    /// An open request that brings no command, so the tenant default applies.
    /// Used by the POSIX sh tests below, so it is gated like them.
    #[cfg(unix)]
    fn tenant_default_opts() -> CreateOptions {
        CreateOptions {
            size: test_size(),
            tab_name: None,
            tab_group: None,
            window_id: None,
            mcp_env: false,
            cwd: None,
            command: None,
            env: Default::default(),
            profile: None,
        }
    }

    #[cfg(unix)]
    fn sh_argv(script: &str, args: &[&str]) -> Vec<OsString> {
        ["/bin/sh", "-c", script]
            .into_iter()
            .chain(args.iter().copied())
            .map(OsString::from)
            .collect()
    }

    // POSIX sh; not valid under the Windows default shell. The argv items
    // carry a space, a `;`, a `$HOME` and quotes: a join plus a shell re-parse
    // would split the first, run the second as two commands, expand the third
    // and strip the fourth, and `$#` would no longer read 4.
    #[cfg(unix)]
    #[tokio::test]
    async fn tenant_exec_program_reaches_the_child_as_argv_unparsed() {
        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        registry.set_default_program(Some(TenantProgram::Exec(sh_argv(
            "printf 'ARGC=%s\\n' \"$#\"; printf 'ARGV=<%s>\\n' \"$@\"",
            &["argv0", "a b", "c;d", "$HOME", "'q'"],
        ))));
        let mut handle = registry.create(tenant_default_opts()).unwrap();
        let out = collect_until(&mut handle, "ARGV=<'q'>", Duration::from_secs(5)).await;
        for needle in [
            "ARGC=4",
            "ARGV=<a b>",
            "ARGV=<c;d>",
            "ARGV=<$HOME>",
            "ARGV=<'q'>",
        ] {
            assert!(
                out.contains(needle),
                "{needle} missing from the exec output: {out:?}"
            );
        }
        registry.close(handle.id(), CloseReason::Explicit);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tenant_exec_program_prints_no_banner() {
        // An exec program has no command line to echo: the ring starts with
        // the child's own output and the session reports no spawn command.
        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        registry.set_default_program(Some(TenantProgram::Exec(sh_argv(
            "printf 'OUT=<%s>\\n' ran",
            &[],
        ))));
        let mut handle = registry.create(tenant_default_opts()).unwrap();
        let out = collect_until(&mut handle, "OUT=<ran>", Duration::from_secs(5)).await;
        assert!(
            out.contains("OUT=<ran>"),
            "exec program did not run: {out:?}"
        );
        assert!(
            !out.contains("printf"),
            "an exec program must print no banner: {out:?}"
        );
        assert!(
            handle.spawn_command().is_none(),
            "an exec session carries no shell command line"
        );
        let ring = String::from_utf8_lossy(&registry.all_scrollback()).into_owned();
        assert!(
            !ring.contains("/bin/sh"),
            "the ring must not carry the argv: {ring:?}"
        );
        registry.close(handle.id(), CloseReason::Explicit);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tenant_exec_program_starts_in_the_registry_root() {
        // The registry root is the PTY cwd for an exec program, and the cwd
        // report sees it there.
        let config = test_config(4096, 4, 60);
        let root = config.workspace_root.canonicalize().unwrap();
        let registry = Arc::new(Registry::new(config));
        registry.set_default_program(Some(TenantProgram::Exec(sh_argv(
            "pwd; printf 'PWD-DONE\\n'; sleep 30",
            &[],
        ))));
        let mut handle = registry.create(tenant_default_opts()).unwrap();
        let out = collect_until(&mut handle, "PWD-DONE", Duration::from_secs(5)).await;
        let root_text = root.to_string_lossy().into_owned();
        assert!(
            out.contains(&root_text),
            "exec program did not start in the root {root_text}: {out:?}"
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            handle.cwd().map(|cwd| cwd.canonicalize().unwrap()),
            Some(root),
            "the cwd report answers inside the root"
        );
        registry.close(handle.id(), CloseReason::Explicit);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cwd_report_answers_inside_the_session_start_directory() {
        // A standalone terminal window's registry root is the home directory
        // while a spawn may start anywhere on the machine: the report answers
        // inside that start directory, and still refuses a directory under
        // neither it nor the root.
        let config = test_config(4096, 4, 60);
        let root = config.workspace_root.canonicalize().unwrap();
        let start = tempfile::tempdir().unwrap();
        let start_dir = start.path().canonicalize().unwrap();
        assert!(
            !start_dir.starts_with(&root),
            "the start directory must lie outside the registry root"
        );
        let registry = Arc::new(Registry::new(config));
        registry.set_default_program(Some(TenantProgram::Exec(sh_argv(
            "printf 'START-DONE\\n'; sleep 30",
            &[],
        ))));
        let mut opts = tenant_default_opts();
        opts.cwd = Some(start_dir.clone());
        let mut handle = registry.create(opts).unwrap();
        let out = collect_until(&mut handle, "START-DONE", Duration::from_secs(5)).await;
        assert!(
            out.contains("START-DONE"),
            "exec program did not run: {out:?}"
        );
        assert_eq!(
            handle.cwd().map(|cwd| cwd.canonicalize().unwrap()),
            Some(start_dir.clone()),
            "the cwd report answers inside the start directory"
        );
        registry.close(handle.id(), CloseReason::Explicit);

        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        registry.set_default_program(Some(TenantProgram::Exec(sh_argv(
            "cd /; printf 'LEFT-DONE\\n'; sleep 30",
            &[],
        ))));
        let mut opts = tenant_default_opts();
        opts.cwd = Some(start_dir);
        let mut handle = registry.create(opts).unwrap();
        let out = collect_until(&mut handle, "LEFT-DONE", Duration::from_secs(5)).await;
        assert!(
            out.contains("LEFT-DONE"),
            "exec program did not run: {out:?}"
        );
        assert_eq!(
            handle.cwd(),
            None,
            "a directory under neither root is not reported"
        );
        registry.close(handle.id(), CloseReason::Explicit);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tenant_exec_program_exit_code_reaches_last_exit() {
        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        registry.set_default_program(Some(TenantProgram::Exec(sh_argv("exit 7", &[]))));
        let handle = registry.create(tenant_default_opts()).unwrap();
        let mut exit = None;
        for _ in 0..400 {
            if let Some(code) = registry.last_exit() {
                exit = Some(code);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            exit,
            Some(TerminalExit::Code { code: 7 }),
            "the exec program's exit code reaches the registry"
        );
        registry.close(handle.id(), CloseReason::Explicit);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restart_of_an_exec_session_re_execs_its_argv() {
        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        registry.set_default_program(Some(TenantProgram::Exec(sh_argv(
            "printf 'RUN=<%s>\\n' \"$1\"; sleep 30",
            &["sh", "a b"],
        ))));
        let mut handle = registry.create(tenant_default_opts()).unwrap();
        let out = collect_until(&mut handle, "RUN=<a b>", Duration::from_secs(5)).await;
        assert!(out.contains("RUN=<a b>"), "first run: {out:?}");
        let id = handle.id().to_string();
        // The session, not the registry default, carries the argv.
        registry.set_default_program(None);
        assert!(registry
            .restart(&id, RestartOverrides::default())
            .expect("restart"));
        let mut handle = registry.attach(&id, None).expect("restarted session");
        let out = collect_until(&mut handle, "RUN=<a b>", Duration::from_secs(5)).await;
        assert!(
            out.contains("RUN=<a b>"),
            "restart did not re-exec the argv: {out:?}"
        );
        assert!(handle.spawn_command().is_none());
        registry.close(&id, CloseReason::Explicit);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restart_command_override_replaces_an_exec_program() {
        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        registry.set_default_program(Some(TenantProgram::Exec(sh_argv(
            "printf 'RUN=<%s>\\n' exec; sleep 30",
            &[],
        ))));
        let mut handle = registry.create(tenant_default_opts()).unwrap();
        let out = collect_until(&mut handle, "RUN=<exec>", Duration::from_secs(5)).await;
        assert!(out.contains("RUN=<exec>"), "first run: {out:?}");
        let id = handle.id().to_string();
        let command = "printf 'SHELL=<%s>\\n' x; sleep 30";
        assert!(registry
            .restart(
                &id,
                RestartOverrides {
                    command: Some(command.to_string()),
                    ..Default::default()
                },
            )
            .expect("restart"));
        let mut handle = registry.attach(&id, None).expect("restarted session");
        let out = collect_until(&mut handle, "SHELL=<x>", Duration::from_secs(5)).await;
        assert!(
            out.contains("SHELL=<x>"),
            "the command override did not replace the exec program: {out:?}"
        );
        assert_eq!(handle.spawn_command(), Some(command));
        registry.close(&id, CloseReason::Explicit);
    }

    #[test]
    fn control_tenant_session_echoes_command_banner_first() {
        // A session that inherits the TENANT default command (the devserver
        // control / single-purpose tenant) writes the bare `{command}\r\n` as the
        // FIRST ring bytes -- before the child's output and so durable across a
        // scrollback replay. The banner is the bare script + newline (no prefix)
        // so the command's own output begins on the next line.
        let registry = Registry::new(test_config(4096, 4, 60));
        registry.set_default_command(Some("printf done".into()));
        let _handle = registry.create(opts_with_window("win-ctl")).unwrap();
        let ring = registry.all_scrollback();
        assert!(
            ring.starts_with(b"printf done\r\n"),
            "command banner must be the first ring bytes: {:?}",
            String::from_utf8_lossy(&ring)
        );
        assert!(
            !ring.starts_with(b"running:"),
            "banner must carry no `running:` prefix: {:?}",
            String::from_utf8_lossy(&ring)
        );
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn shared_tenant_session_has_no_command_banner() {
        // The shared interactive tenant has no default command, so its session
        // runs the user's shell and gets NO banner -- the announce path never
        // fires, so the ring never leads with an injected `{command}\r\n` line
        // (a degenerate empty banner would lead with `\r\n`).
        let registry = Registry::new(test_config(4096, 4, 60));
        let _handle = registry.create(opts_with_window("win-sh")).unwrap();
        let ring = registry.all_scrollback();
        assert!(
            !ring.starts_with(b"\r\n"),
            "shared interactive terminal must have no banner: {:?}",
            String::from_utf8_lossy(&ring)
        );
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn per_session_command_has_no_command_banner() {
        // A per-session command (a team agent terminal spawned via
        // `POST /api/terminals`) is NOT a single-purpose tenant -- the command did
        // not come from the tenant default, so it gets NO banner: the ring must
        // not lead with the bare `printf agent\r\n` echo a control tenant would
        // inject.
        let registry = Registry::new(test_config(4096, 4, 60));
        let mut opts = opts_with_window("win-agent");
        opts.command = Some("printf agent".into());
        let _handle = registry.create(opts).unwrap();
        let ring = registry.all_scrollback();
        assert!(
            !ring.starts_with(b"printf agent\r\n"),
            "a per-session command must have no banner: {:?}",
            String::from_utf8_lossy(&ring)
        );
        registry.close_all(CloseReason::Shutdown);
    }

    #[cfg(unix)]
    #[test]
    fn user_shell_resolves_to_a_nonempty_executable() {
        // The single-sourced resolver: $SHELL → passwd → /bin/sh, each validated
        // executable. Whatever it returns must be a real, runnable shell.
        use std::os::unix::fs::PermissionsExt;
        let shell = user_shell();
        assert!(!shell.is_empty(), "resolver returned an empty shell");
        let path = std::path::Path::new(&shell);
        assert!(path.is_absolute(), "shell path should be absolute: {shell}");
        let meta = std::fs::metadata(path).expect("resolved shell exists on disk");
        assert!(
            meta.permissions().mode() & 0o111 != 0,
            "resolved shell is executable: {shell}"
        );
    }

    // POSIX printf command; not valid under the Windows default shell
    // (PowerShell). The `%s` keeps the needle out of the command text, so a
    // banner carrying that text cannot put it in the scrollback.
    #[cfg(unix)]
    #[tokio::test]
    async fn all_scrollback_returns_session_output() {
        let registry = Arc::new(Registry::new(test_config(4096, 4, 60)));
        let mut handle = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some("printf 'SCRAPE=<%s>\\n' tok123".into()),
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let _ = collect_until(&mut handle, "SCRAPE=<tok123>", Duration::from_secs(5)).await;
        let text = String::from_utf8_lossy(&registry.all_scrollback()).into_owned();
        assert!(
            text.contains("SCRAPE=<tok123>"),
            "all_scrollback missing the session output: {text:?}"
        );
        registry.close(handle.id(), CloseReason::Explicit);
    }

    #[test]
    fn workspace_close_removes_sessions() {
        let registry = Registry::new(test_config(1024, 4, 10));
        let handle = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let id = handle.id().to_string();
        registry.close_all(CloseReason::Workspace);
        assert_eq!(registry.len(), 0);
        assert!(registry.attach(&id, None).is_none());
    }

    // The harness types POSIX printf into the session; not valid under the
    // Windows default shell (PowerShell).
    #[cfg(unix)]
    #[tokio::test]
    async fn two_attaches_share_io() {
        let registry = Registry::new(test_config(4096, 4, 60));
        let first = registry
            .create(CreateOptions {
                size: PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let mut second = registry.attach(first.id(), Some(first.seq)).unwrap();
        first.send_input(b"printf '\\n__SHARED__\\n'\r");
        let mut saw = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, second.rx.recv()).await {
                Ok(Ok(SessionEvent::Output(bytes))) => {
                    if String::from_utf8_lossy(&bytes).contains("__SHARED__") {
                        saw = true;
                        break;
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => break,
            }
        }
        assert!(saw, "second attach did not receive output from first input");
        registry.close(first.id(), CloseReason::Explicit);
    }

    #[tokio::test]
    async fn request_redraw_broadcasts_current_size() {
        let registry = Registry::new(test_config(4096, 4, 60));
        let first = registry
            .create(CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        let mut second = registry.attach(first.id(), Some(first.seq)).unwrap();
        second.request_redraw();

        let mut saw = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, second.rx.recv()).await {
                Ok(Ok(SessionEvent::Resize(size))) => {
                    saw = size.rows == test_size().rows && size.cols == test_size().cols;
                    if saw {
                        break;
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => break,
            }
        }
        assert!(saw, "redraw did not re-apply the current PTY size");
        registry.close(first.id(), CloseReason::Explicit);
    }

    /// A registry session with a controllable id / window / group /
    /// broadcast flag and NO real PTY. `send_input` still bumps
    /// `last_activity` (the PTY write fails silently because the command
    /// receiver is dropped), so a delivery is observable as a bumped
    /// `last_activity` without spawning a shell.
    fn dummy_session(
        id: &str,
        window_id: Option<&str>,
        tab_group: Option<&str>,
        broadcast: bool,
    ) -> Arc<Session> {
        // `test_session_with_ring` already drops the command/output
        // receivers, so `send_input` fails silently but still bumps
        // `last_activity` (the delivery signal). Sole owner, so unwrap to
        // set the fields the cross-window fan reads (private, same module).
        let mut s = Arc::try_unwrap(test_session_with_ring(64)).expect("sole owner");
        s.id = id.to_string();
        s.window_id = Mutex::new(window_id.map(str::to_string));
        s.live_metadata = Mutex::new(LiveTerminalMetadata {
            name: None,
            group: tab_group.unwrap_or(DEFAULT_TERMINAL_GROUP).to_string(),
        });
        // Sentinel: 0 is distinguishable from any real `now_unix_secs()`.
        s.last_activity = AtomicI64::new(0);
        s.broadcast = AtomicBool::new(broadcast);
        Arc::new(s)
    }

    fn insert_session(registry: &Registry, session: Arc<Session>) {
        registry
            .sessions
            .lock()
            .unwrap()
            .insert(session.id.clone(), session);
    }

    /// A live session carrying a `tab_name`, for exercising the lowest-free
    /// `next_terminal_name` scan (which reads `tab_name`, not `id`).
    fn named_session(id: &str, tab_name: &str) -> Arc<Session> {
        let mut s = Arc::try_unwrap(test_session_with_ring(64)).expect("sole owner");
        s.id = id.to_string();
        s.live_metadata = Mutex::new(LiveTerminalMetadata {
            name: Some(tab_name.to_string()),
            group: DEFAULT_TERMINAL_GROUP.to_string(),
        });
        Arc::new(s)
    }

    fn was_delivered(registry: &Registry, id: &str) -> bool {
        registry
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|s| s.last_activity.load(Ordering::Relaxed) != 0)
            .unwrap_or(false)
    }

    #[test]
    fn cross_window_fan_respects_group_window_and_broadcast_toggle() {
        let registry = Registry::new(test_config(64, 16, 600));
        // Source in window A, group G.
        insert_session(
            &registry,
            dummy_session("src", Some("winA"), Some("G"), true),
        );
        // Same group, other window, broadcast ON -> receives.
        insert_session(
            &registry,
            dummy_session("on", Some("winB"), Some("G"), true),
        );
        // Same group, other window, broadcast OFF -> skipped.
        insert_session(
            &registry,
            dummy_session("off", Some("winB"), Some("G"), false),
        );
        // Other group, other window, broadcast ON -> skipped (wrong group).
        insert_session(
            &registry,
            dummy_session("other_group", Some("winB"), Some("H"), true),
        );
        // Same group, SAME window -> skipped (fanned client-side).
        insert_session(
            &registry,
            dummy_session("same_window", Some("winA"), Some("G"), true),
        );

        registry.broadcast_input_cross_window("src", b"hi");

        assert!(
            was_delivered(&registry, "on"),
            "broadcast-on member should receive"
        );
        assert!(
            !was_delivered(&registry, "off"),
            "broadcast-off member must not receive"
        );
        assert!(
            !was_delivered(&registry, "other_group"),
            "other-group member must not receive"
        );
        assert!(
            !was_delivered(&registry, "same_window"),
            "same-window member is handled client-side, not here"
        );
        assert!(
            !was_delivered(&registry, "src"),
            "source must not echo to itself"
        );
    }

    #[test]
    fn next_terminal_name_is_per_tenant() {
        let one = Registry::new(test_config(64, 16, 600));
        let two = Registry::new(test_config(64, 16, 600));
        insert_session(&one, named_session("a", "Terminal-1"));
        // A second tenant has its own numbering: `next_terminal_name`
        // reads only its own registry's sessions and reservations, so a
        // second workspace window starts at 1, unaffected by `one`'s live
        // terminals.
        assert_eq!(two.next_terminal_name(), "Terminal-1");
        // `one` already has Terminal-1 live -> next is 2.
        assert_eq!(one.next_terminal_name(), "Terminal-2");
    }

    #[test]
    fn next_terminal_name_reuses_the_lowest_free_slot() {
        let reg = Registry::new(test_config(64, 16, 600));
        // Empty registry starts at 1.
        assert_eq!(reg.next_terminal_name(), "Terminal-1");
        // Two live terminals -> next extends past the max.
        insert_session(&reg, named_session("a", "Terminal-1"));
        insert_session(&reg, named_session("b", "Terminal-2"));
        assert_eq!(reg.next_terminal_name(), "Terminal-3");
        // Free the middle one -> its number is reused: open 1+2, close 2,
        // and the next slot is 2.
        reg.sessions.lock().unwrap().remove("b");
        assert_eq!(reg.next_terminal_name(), "Terminal-2");
        // A gap below the max is filled before extending: live {1, 3} -> 2.
        insert_session(&reg, named_session("c", "Terminal-3"));
        assert_eq!(reg.next_terminal_name(), "Terminal-2");
        // Non-default names never occupy a slot; bare "Terminal" counts as 1.
        let reg2 = Registry::new(test_config(64, 16, 600));
        insert_session(&reg2, named_session("x", "build"));
        insert_session(&reg2, named_session("y", "Terminal"));
        assert_eq!(reg2.next_terminal_name(), "Terminal-2");
    }

    #[test]
    fn parse_terminal_ordinal_parses_default_names_only() {
        assert_eq!(parse_terminal_ordinal("Terminal-1"), Some(1));
        assert_eq!(parse_terminal_ordinal("Terminal-12"), Some(12));
        assert_eq!(parse_terminal_ordinal("Terminal"), Some(1));
        assert_eq!(parse_terminal_ordinal("build"), None);
        assert_eq!(parse_terminal_ordinal("lead-2"), None);
        assert_eq!(parse_terminal_ordinal("Terminal-"), None);
        assert_eq!(parse_terminal_ordinal("Terminal-1x"), None);
        assert_eq!(parse_terminal_ordinal("Terminal-0"), None);
    }

    /// Run real PTY allocation on both sides of the barrier. Besides the name
    /// reservation contract, this guards FreeBSD's serialized `openpty` call:
    /// its libc implementation uses a process-global `ptsname` buffer.
    fn concurrent_created_names(proposed_name: Option<&str>) -> Vec<String> {
        let registry = Arc::new(Registry::new(test_config(1024, 4, 60)));
        *registry.spawn_barrier.lock().unwrap() = Some(Arc::new(std::sync::Barrier::new(2)));
        let mut creators = Vec::new();
        for window_id in ["win-a", "win-b"] {
            let registry = registry.clone();
            let proposed_name = proposed_name.map(str::to_string);
            creators.push(std::thread::spawn(move || {
                registry
                    .create(CreateOptions {
                        tab_name: proposed_name,
                        ..opts_with_window(window_id)
                    })
                    .expect("concurrent terminal create")
                    .live_metadata()
                    .name
                    .expect("new terminal has a settled name")
            }));
        }
        let mut names: Vec<String> = creators
            .into_iter()
            .map(|creator| creator.join().expect("creator thread"))
            .collect();
        *registry.spawn_barrier.lock().unwrap() = None;
        registry.close_all(CloseReason::Shutdown);
        names.sort();
        names
    }

    #[test]
    fn concurrent_default_creates_reserve_distinct_lowest_free_names() {
        assert_eq!(
            concurrent_created_names(None),
            vec!["Terminal-1".to_string(), "Terminal-2".to_string()]
        );
    }

    #[test]
    fn concurrent_duplicate_explicit_creates_use_the_shared_suffix_policy() {
        assert_eq!(
            concurrent_created_names(Some("worker")),
            vec!["worker".to_string(), "worker-2".to_string()]
        );
    }

    #[test]
    fn failed_spawn_releases_its_name_reservation() {
        let registry = Registry::new(test_config(1024, 4, 60));
        let mut failed_opts = opts_with_window("win-failed");
        failed_opts.tab_name = Some("released".into());
        failed_opts
            .env
            .insert("CHAN_TEST_FAIL_TERMINAL_SPAWN".into(), "1".into());
        let failed = registry.create(failed_opts);
        assert!(matches!(failed, Err(CreateError::Spawn(_))));
        assert!(registry.name_reservations.lock().unwrap().is_empty());

        let handle = registry
            .create(CreateOptions {
                tab_name: Some("released".into()),
                ..opts_with_window("win-ok")
            })
            .unwrap();
        assert_eq!(handle.live_metadata().name.as_deref(), Some("released"));
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn create_restart_and_live_rename_share_suffixes_and_self_exclusion() {
        let registry = Registry::new(test_config(1024, 8, 60));
        let first = registry
            .create(CreateOptions {
                tab_name: Some("lane".into()),
                ..opts_with_window("win-a")
            })
            .unwrap();
        let second = registry
            .create(CreateOptions {
                tab_name: Some("lane".into()),
                ..opts_with_window("win-b")
            })
            .unwrap();
        assert_eq!(first.live_metadata().name.as_deref(), Some("lane"));
        assert_eq!(second.live_metadata().name.as_deref(), Some("lane-2"));

        let second_id = second.id().to_string();
        assert!(registry
            .restart(
                &second_id,
                RestartOverrides {
                    tab_name: Some("lane".into()),
                    tab_group: Some(Some("workers".into())),
                    ..RestartOverrides::default()
                },
            )
            .unwrap());
        let restarted = registry.attach(&second_id, None).unwrap();
        assert_eq!(
            restarted.live_metadata(),
            LiveTerminalMetadata {
                name: Some("lane-2".into()),
                group: "workers".into(),
            }
        );
        assert_eq!(restarted.spawn_name(), Some("lane-2"));
        assert_eq!(restarted.spawn_group(), Some("workers"));

        let third = registry
            .create(CreateOptions {
                tab_name: Some("lane".into()),
                ..opts_with_window("win-c")
            })
            .unwrap();
        let third_id = third.id().to_string();
        assert_eq!(third.live_metadata().name.as_deref(), Some("lane-3"));
        let settled = registry
            .update_live_metadata(&third_id, "lane".into(), Some("review".into()))
            .unwrap();
        assert_eq!(
            settled,
            LiveTerminalMetadata {
                name: Some("lane-3".into()),
                group: "review".into(),
            }
        );

        let first_id = first.id().to_string();
        registry
            .update_live_metadata(&first_id, "renamed".into(), Some("workers".into()))
            .unwrap();
        assert_eq!(
            registry
                .restart_matching(Some("lane"), None, RestartOverrides::default())
                .unwrap(),
            0
        );
        assert_eq!(
            registry
                .restart_matching(Some("renamed"), None, RestartOverrides::default())
                .unwrap(),
            1
        );
        let renamed = registry.attach(&first_id, None).unwrap();
        assert_eq!(renamed.live_metadata().name.as_deref(), Some("renamed"));
        assert_eq!(renamed.spawn_name(), Some("renamed"));
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn live_metadata_readers_never_observe_a_torn_name_group_pair() {
        let registry = Arc::new(Registry::new(test_config(64, 4, 60)));
        let (session, _commands) =
            test_agent_session(64, "atomic", Some("old"), Some("old-group"), None, &[]);
        insert_session(&registry, session.clone());
        let start = Arc::new(std::sync::Barrier::new(2));
        let writer_registry = registry.clone();
        let writer_start = start.clone();
        let writer = std::thread::spawn(move || {
            writer_start.wait();
            for n in 0..10_000 {
                let (name, group) = if n % 2 == 0 {
                    ("new", "new-group")
                } else {
                    ("old", "old-group")
                };
                writer_registry
                    .update_live_metadata("atomic", name.into(), Some(group.into()))
                    .unwrap();
                std::thread::yield_now();
            }
        });
        start.wait();
        while !writer.is_finished() {
            let metadata = session.live_metadata();
            assert!(
                metadata
                    == (LiveTerminalMetadata {
                        name: Some("old".into()),
                        group: "old-group".into(),
                    })
                    || metadata
                        == (LiveTerminalMetadata {
                            name: Some("new".into()),
                            group: "new-group".into(),
                        }),
                "observed torn live metadata: {metadata:?}"
            );
        }
        writer.join().unwrap();
        registry.close_all(CloseReason::Shutdown);
    }

    #[test]
    fn by_name_selectors_ignore_spawn_and_prior_live_names() {
        let registry = Registry::new(test_config(1024, 4, 60));
        let (mut session, commands) =
            test_agent_session(1024, "selector", Some("spawn-name"), Some("old"), None, &[]);
        Arc::get_mut(&mut session).unwrap().window_id = Mutex::new(Some("win-selector".into()));
        session.record_output(b"selector tail");
        insert_session(&registry, session);

        let settled = registry
            .update_live_metadata("selector", "live-name".into(), Some("new".into()))
            .unwrap();
        assert_eq!(settled.name.as_deref(), Some("live-name"));
        let summary = registry.session_summaries().pop().unwrap();
        assert_eq!(summary.tab_name.as_deref(), Some("live-name"));
        assert_eq!(summary.spawn_name.as_deref(), Some("spawn-name"));

        assert_eq!(
            registry.write_input_matching(Some("spawn-name"), None, b"old"),
            0
        );
        assert_eq!(
            registry.write_input_matching(Some("live-name"), None, b"new"),
            1
        );
        assert!(matches!(commands.recv().unwrap(), PtyCommand::Input(data) if data == b"new"));
        assert_eq!(
            registry
                .enqueue_write_matching(Some("spawn-name"), None, "old", None)
                .queued,
            0
        );
        assert_eq!(
            registry
                .enqueue_write_matching(Some("live-name"), None, "new", None)
                .queued,
            1
        );
        assert!(registry.scrollback_matching("spawn-name").is_empty());
        assert_eq!(registry.scrollback_matching("live-name").len(), 1);
        assert!(registry
            .window_ids_matching(Some("spawn-name"), None)
            .is_empty());
        assert_eq!(
            registry.window_ids_matching(Some("live-name"), None),
            vec!["win-selector".to_string()]
        );
        assert_eq!(registry.close_matching(Some("spawn-name"), None), 0);
        assert_eq!(registry.close_matching(Some("live-name"), None), 1);
    }

    #[test]
    fn live_group_update_changes_cross_window_broadcast_membership_immediately() {
        let registry = Registry::new(test_config(64, 4, 60));
        insert_session(
            &registry,
            dummy_session("source", Some("win-a"), Some("group-a"), true),
        );
        insert_session(
            &registry,
            dummy_session("target", Some("win-b"), Some("group-b"), true),
        );
        registry.broadcast_input_cross_window("source", b"before");
        assert!(!was_delivered(&registry, "target"));

        registry
            .update_live_metadata("target", "target".into(), Some("group-a".into()))
            .unwrap();
        registry.broadcast_input_cross_window("source", b"after");
        assert!(was_delivered(&registry, "target"));
    }

    #[test]
    fn roster_reports_window_group_and_broadcast() {
        let registry = Registry::new(test_config(64, 16, 600));
        insert_session(&registry, dummy_session("a", Some("winA"), Some("G"), true));
        insert_session(&registry, dummy_session("b", Some("winB"), None, false));

        let mut roster = registry.roster();
        roster.sort_by(|x, y| x.id.cmp(&y.id));
        assert_eq!(roster.len(), 2);

        assert_eq!(roster[0].id, "a");
        assert_eq!(roster[0].window_id.as_deref(), Some("winA"));
        assert_eq!(roster[0].tab_group, "G");
        assert!(roster[0].broadcast);

        assert_eq!(roster[1].id, "b");
        // No explicit group resolves to the default, matching the SPA.
        assert_eq!(roster[1].tab_group, DEFAULT_TERMINAL_GROUP);
        assert!(!roster[1].broadcast);
    }

    /// Each session's `(id, window_live)`, sorted by id.
    fn roster_liveness(registry: &Registry) -> Vec<(String, bool)> {
        let mut live: Vec<(String, bool)> = registry
            .roster()
            .into_iter()
            .map(|entry| (entry.id, entry.window_live))
            .collect();
        live.sort();
        live
    }

    /// `window_live` follows the window's presence: false while no socket
    /// holds the window, true while one does, false again after the last one
    /// drops; a session with no window is never live, and with no presence
    /// installed no window is.
    #[test]
    fn roster_says_whether_a_page_holds_each_sessions_window() {
        let registry = Arc::new(Registry::new(test_config(64, 16, 600)));
        insert_session(&registry, dummy_session("a", Some("winA"), None, false));
        insert_session(&registry, dummy_session("b", Some("winB"), None, true));
        insert_session(&registry, dummy_session("h", None, None, false));
        let owned = |rows: &[(&str, bool)]| -> Vec<(String, bool)> {
            rows.iter()
                .map(|(id, live)| (id.to_string(), *live))
                .collect()
        };
        let none_live = owned(&[("a", false), ("b", false), ("h", false)]);

        let presence = Arc::new(WindowPresence::new());
        let early = presence.connect("winA", None);
        assert_eq!(
            roster_liveness(&registry),
            none_live,
            "a registry with no presence installed read a window as live"
        );
        drop(early);

        registry.install_window_presence(Arc::clone(&presence));
        assert_eq!(
            roster_liveness(&registry),
            none_live,
            "a window no socket holds read as live"
        );

        let page = presence.connect("winA", Some("desk-a"));
        assert_eq!(
            roster_liveness(&registry),
            owned(&[("a", true), ("b", false), ("h", false)]),
            "only the session whose window a socket holds is live"
        );
        let reload = presence.connect("winA", None);
        drop(page);
        assert_eq!(
            roster_liveness(&registry),
            owned(&[("a", true), ("b", false), ("h", false)]),
            "a window with a socket left stopped reading as live"
        );
        drop(reload);
        assert_eq!(
            roster_liveness(&registry),
            none_live,
            "a window whose last socket dropped still reads as live"
        );
    }

    /// Whether `notify` holds a permit, taking it when it does.
    fn take_permit(notify: &Notify) -> bool {
        use std::future::Future;
        let notified = std::pin::pin!(notify.notified());
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        notified.poll(&mut context).is_ready()
    }

    /// The roster signal fires when a window that holds a session gains its
    /// first socket and when it loses its last one, since either changes the
    /// session's `window_live` with no session changing; not for a socket that
    /// leaves the set of connected windows as it was, and not for a window
    /// with no session, which changes no entry.
    #[test]
    fn a_window_connecting_or_disconnecting_signals_the_roster() {
        let registry = Arc::new(Registry::new(test_config(64, 16, 600)));
        insert_session(&registry, dummy_session("a", Some("w1"), None, false));
        let presence = Arc::new(WindowPresence::new());
        registry.install_window_presence(Arc::clone(&presence));
        let roster = registry.roster_notify();
        assert!(!take_permit(&roster), "the signal fired before any change");

        let first = presence.connect("w1", Some("desk-a"));
        assert!(take_permit(&roster), "the window's first socket");
        let second = presence.connect("w1", Some("tab-b"));
        assert!(
            !take_permit(&roster),
            "a second holder of a connected window"
        );
        let untagged = presence.connect("w1", None);
        assert!(!take_permit(&roster), "an untagged socket beside others");
        drop(second);
        assert!(!take_permit(&roster), "a holder leaving a connected window");
        drop(first);
        assert!(!take_permit(&roster), "a socket leaving a connected window");
        drop(untagged);
        assert!(take_permit(&roster), "the window's last socket");

        let empty = presence.connect("w-empty", None);
        assert!(!take_permit(&roster), "a window with no session connecting");
        drop(empty);
        assert!(
            !take_permit(&roster),
            "a window with no session disconnecting"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fdstore_metadata_round_trips_distinct_live_and_spawn_values_and_reads_legacy() {
        let meta = FdStoreSessionMeta {
            tenant_prefix: "tenant".into(),
            session_id: "session".into(),
            tab_name: Some("live-name".into()),
            tab_group: Some("live-group".into()),
            spawn_name: Some("spawn-name".into()),
            spawn_group: Some("spawn-group".into()),
            window_id: Some("window".into()),
            pane_id: None,
            side: None,
            tab_id: None,
            cwd: None,
            command: None,
            env: Default::default(),
            profile: None,
            mcp_env: false,
            child_pid: None,
            size: test_size().into(),
            seq: 0,
            generation: 1,
            alt_screen: false,
            private_modes: Vec::new(),
            program_status: None,
        };
        let encoded = serde_json::to_value(&meta).unwrap();
        let decoded: FdStoreSessionMeta = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(decoded, meta);

        let mut legacy = encoded;
        let object = legacy.as_object_mut().unwrap();
        object.remove("spawn_name");
        object.remove("spawn_group");
        let decoded: FdStoreSessionMeta = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.tab_name.as_deref(), Some("live-name"));
        assert_eq!(decoded.tab_group.as_deref(), Some("live-group"));
        assert_eq!(decoded.spawn_name, None);
        assert_eq!(decoded.spawn_group, None);
    }

    #[cfg(target_os = "linux")]
    mod fdstore_parking {
        use super::*;

        mod program_status_restore;

        #[derive(Default)]
        struct RecordingParkState {
            calls: Mutex<Vec<String>>,
            refuse_park: AtomicBool,
            snapshot_registry: Mutex<Option<Arc<Registry>>>,
            snapshot_seen: Mutex<Vec<String>>,
        }

        #[derive(Clone, Default)]
        struct RecordingPark(Arc<RecordingParkState>);

        impl RecordingPark {
            fn parker(&self) -> FdStoreParker {
                FdStoreParker::new(self.clone())
            }

            fn calls(&self) -> Vec<String> {
                self.0.calls.lock().unwrap().clone()
            }

            fn unpark_calls(&self) -> Vec<String> {
                self.calls()
                    .into_iter()
                    .filter(|call| call.starts_with("unpark:"))
                    .collect()
            }

            fn wait_for_call(&self, prefix: &str) -> String {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                loop {
                    if let Some(call) = self
                        .calls()
                        .into_iter()
                        .find(|call| call.starts_with(prefix))
                    {
                        return call;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "no {prefix} call within deadline; calls: {:?}",
                        self.calls()
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }

        /// Log one call per fd name, ring files under their own verb, so an
        /// assertion on the PTY names reads the same with a ring beside them.
        fn record_names<'a>(
            calls: &Mutex<Vec<String>>,
            verb: &str,
            names: impl IntoIterator<Item = &'a str>,
        ) {
            let mut calls = calls.lock().unwrap();
            for name in names {
                if name.starts_with(FDSTORE_RING_FD_PREFIX) {
                    calls.push(format!("{verb}-ring:{name}"));
                } else {
                    calls.push(format!("{verb}:{name}"));
                }
            }
        }

        impl FdStorePark for RecordingPark {
            fn park(&self, fds: &[(&str, std::os::fd::BorrowedFd<'_>)]) -> bool {
                // Simulate the devserver commit: snapshot the registry from
                // inside the hook. Deadlock-free only if the caller holds no
                // registry lock, and the provisional parked state must
                // already be visible here.
                if let Some(registry) = self.0.snapshot_registry.lock().unwrap().clone() {
                    let seen: Vec<String> = registry
                        .fdstore_manifest_sessions("t")
                        .into_iter()
                        .map(|entry| entry.fd_name)
                        .collect();
                    self.0.snapshot_seen.lock().unwrap().extend(seen);
                }
                record_names(&self.0.calls, "park", fds.iter().map(|(name, _)| *name));
                !self.0.refuse_park.load(Ordering::Relaxed)
            }

            fn unpark(&self, fd_names: &[&str]) {
                record_names(&self.0.calls, "unpark", fd_names.iter().copied());
            }

            fn adopt(&self, fd_name: &str) -> bool {
                self.0
                    .calls
                    .lock()
                    .unwrap()
                    .push(format!("adopt:{fd_name}"));
                true
            }

            fn changed(&self) {
                self.0.calls.lock().unwrap().push("changed".to_string());
            }
        }

        fn opts(window_id: Option<&str>, command: Option<&str>) -> CreateOptions {
            CreateOptions {
                size: test_size(),
                tab_name: None,
                tab_group: None,
                window_id: window_id.map(str::to_string),
                mcp_env: false,
                cwd: None,
                command: command.map(str::to_string),
                env: Default::default(),
                profile: None,
            }
        }

        fn parked_registry(hook: &RecordingPark) -> Registry {
            let registry = Registry::new(test_config(4096, 8, 600));
            registry.install_fd_parker(hook.parker());
            registry
        }

        #[test]
        fn windowed_create_parks_and_close_unparks_same_name() {
            let hook = RecordingPark::default();
            let registry = parked_registry(&hook);
            let handle = registry.create(opts(Some("w1"), None)).unwrap();
            let id = handle.id().to_string();

            let park = hook.wait_for_call("park:");
            let name = park.strip_prefix("park:").unwrap().to_string();
            assert!(name.starts_with(FDSTORE_FD_PREFIX));
            assert!(name.contains(&id));
            // The ring file parks in the same call, under the name derived
            // from the same session and pid.
            let pid = name.rsplit('.').next().unwrap();
            let ring = format!("{FDSTORE_RING_FD_PREFIX}{id}.{pid}");
            assert_eq!(
                hook.calls()
                    .into_iter()
                    .filter(|call| call.starts_with("park"))
                    .collect::<Vec<_>>(),
                vec![format!("park:{name}"), format!("park-ring:{ring}")]
            );

            assert!(registry.close(&id, CloseReason::Explicit));
            assert_eq!(hook.unpark_calls(), vec![format!("unpark:{name}")]);
            assert!(
                hook.calls().contains(&format!("unpark-ring:{ring}")),
                "a close removes the ring file with the PTY: {:?}",
                hook.calls()
            );
        }

        // A quiet shell's reader sleeps in its wait until output arrives or
        // the registry asks it to stop: it takes no timed wake while idle, and
        // one stop request ends it at once.
        #[test]
        fn an_idle_reader_sleeps_until_a_stop_request_wakes_it() {
            let hook = RecordingPark::default();
            let registry = parked_registry(&hook);
            let handle = registry
                .create(opts(Some("w1"), Some("exec sleep 86397")))
                .unwrap();
            let id = handle.id().to_string();
            hook.wait_for_call("park:");

            let (woke_tx, woke_rx) = std::sync::mpsc::channel::<()>();
            arm_attach_seam(&id, AttachSeam::ReaderIdleWake, move || {
                let _ = woke_tx.send(());
            });
            assert!(
                woke_rx.recv_timeout(Duration::from_millis(1500)).is_err(),
                "an idle reader woke with no output to read and no stop request"
            );

            registry.request_parked_reader_stop();
            assert_eq!(
                registry.wait_parked_readers(std::time::Instant::now() + Duration::from_secs(5)),
                0,
                "the stop request woke the idle reader and it stopped"
            );
            registry.close_all(CloseReason::Shutdown);
        }

        // The registry's stop descriptor stays readable once a stop request
        // fires it. A reader the request did not stop keeps reading its PTY,
        // and after that one wake it stops watching the descriptor instead of
        // waking on it again at once.
        #[test]
        fn a_stop_request_leaves_an_unparked_reader_reading_without_a_spin() {
            let hook = RecordingPark::default();
            let registry = parked_registry(&hook);
            // Windowless, so never parked and never asked to stop.
            let mut handle = registry.create(opts(None, Some("exec cat"))).unwrap();
            let id = handle.id().to_string();

            let (woke_tx, woke_rx) = std::sync::mpsc::channel::<()>();
            {
                let woke_tx = woke_tx.clone();
                arm_attach_seam(&id, AttachSeam::ReaderIdleWake, move || {
                    let _ = woke_tx.send(());
                });
            }
            registry.request_parked_reader_stop();
            woke_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the stop descriptor woke the unparked reader");
            arm_attach_seam(&id, AttachSeam::ReaderIdleWake, move || {
                let _ = woke_tx.send(());
            });
            assert!(
                woke_rx.recv_timeout(Duration::from_millis(500)).is_err(),
                "the unparked reader woke again at once on the readable stop descriptor"
            );

            handle.send_input(b"after-the-stop\n");
            wait_for_output(&mut handle, b"after-the-stop");
            registry.close_all(CloseReason::Shutdown);
        }

        #[test]
        fn windowless_create_parks_only_on_first_window_rebind() {
            let hook = RecordingPark::default();
            let registry = parked_registry(&hook);
            let handle = registry.create(opts(None, None)).unwrap();
            let id = handle.id().to_string();
            assert!(hook.calls().is_empty(), "windowless session parked");

            drop(handle);
            let handle = registry
                .get_or_create_for_ws(
                    Some(&id),
                    None,
                    opts(Some("w1"), None),
                    TerminalPlacement::default(),
                    None,
                    None,
                )
                .unwrap();
            assert_eq!(handle.id(), id);
            hook.wait_for_call("park:");
            registry.close_all(CloseReason::Shutdown);
        }

        #[test]
        fn child_exit_unparks_immediately_and_keeps_attached_session() {
            let hook = RecordingPark::default();
            let registry = parked_registry(&hook);
            // `true` exits at once; the attached handle keeps the dead
            // session viewable while its store entry must already be gone.
            let handle = registry.create(opts(Some("w1"), Some("true"))).unwrap();
            let id = handle.id().to_string();
            hook.wait_for_call("park:");
            hook.wait_for_call("unpark:");
            assert!(
                registry.session_window_id(&id).is_some(),
                "attached dead session was removed from the registry"
            );

            // A later close converges on the same take-once state: no second
            // store removal.
            registry.close(&id, CloseReason::Explicit);
            assert_eq!(hook.unpark_calls().len(), 1);
        }

        #[test]
        fn restart_parks_new_incarnation_before_unparking_old() {
            let hook = RecordingPark::default();
            let registry = parked_registry(&hook);
            let handle = registry.create(opts(Some("w1"), None)).unwrap();
            let id = handle.id().to_string();
            let old_park = hook.wait_for_call("park:");
            let old_name = old_park.strip_prefix("park:").unwrap().to_string();

            assert!(registry
                .restart(
                    &id,
                    RestartOverrides {
                        tab_name: None,
                        tab_group: None,
                        window_id: None,
                        command: None,
                        env: None,
                        profile: None,
                    },
                )
                .unwrap());
            hook.wait_for_call("unpark:");

            let calls = hook.calls();
            let parks: Vec<&String> = calls.iter().filter(|c| c.starts_with("park:")).collect();
            assert_eq!(parks.len(), 2, "calls: {calls:?}");
            let new_name = parks[1].strip_prefix("park:").unwrap().to_string();
            assert_ne!(new_name, old_name, "incarnations must not share a name");
            let new_park_at = calls.iter().position(|c| *c == *parks[1]).unwrap();
            let old_unpark_at = calls
                .iter()
                .position(|c| *c == format!("unpark:{old_name}"))
                .expect("old incarnation unparked");
            assert!(
                new_park_at < old_unpark_at,
                "new must be stored before old is removed: {calls:?}"
            );
            registry.close_all(CloseReason::Shutdown);
        }

        #[test]
        fn park_refusal_leaves_session_alive_and_unparked() {
            let hook = RecordingPark::default();
            hook.0.refuse_park.store(true, Ordering::Relaxed);
            let registry = parked_registry(&hook);
            let handle = registry.create(opts(Some("w1"), None)).unwrap();
            let id = handle.id().to_string();
            hook.wait_for_call("park:");

            assert!(registry.close(&id, CloseReason::Explicit));
            assert!(
                hook.unpark_calls().is_empty(),
                "refused park must roll back the reservation"
            );
        }

        #[test]
        fn park_commit_snapshot_sees_provisional_state_without_deadlock() {
            let hook = RecordingPark::default();
            let registry = Arc::new(Registry::new(test_config(4096, 8, 600)));
            registry.install_fd_parker(hook.parker());
            *hook.0.snapshot_registry.lock().unwrap() = Some(registry.clone());

            let handle = registry.create(opts(Some("w1"), None)).unwrap();
            let park = hook.wait_for_call("park:");
            let name = park.strip_prefix("park:").unwrap();
            let seen = hook.0.snapshot_seen.lock().unwrap().clone();
            assert!(
                seen.iter().any(|entry| entry == name),
                "commit snapshot missed the provisional parked session: {seen:?}"
            );
            drop(handle);
            registry.close_all(CloseReason::Shutdown);
        }

        #[test]
        fn detach_parked_sessions_preserves_children_and_skips_unparked() {
            let hook = RecordingPark::default();
            let registry = parked_registry(&hook);
            let parked = registry.create(opts(Some("w1"), None)).unwrap();
            let parked_id = parked.id().to_string();
            let windowless = registry.create(opts(None, None)).unwrap();
            let windowless_id = windowless.id().to_string();
            hook.wait_for_call("park:");
            let child_pid = {
                let sessions = registry.sessions.lock().unwrap();
                sessions.get(&parked_id).unwrap().child_pid.unwrap()
            };

            assert_eq!(registry.detach_parked_sessions(), 1);
            assert!(registry.session_window_id(&parked_id).is_none());
            assert!(registry.session_window_id(&windowless_id).is_some());
            assert!(
                hook.unpark_calls().is_empty(),
                "detach must keep the store entry"
            );
            assert!(
                std::fs::metadata(format!("/proc/{child_pid}")).is_ok(),
                "detached child was killed"
            );

            // The preserved shell is this test's responsibility now.
            let pid = rustix::process::Pid::from_raw(child_pid as i32).unwrap();
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            registry.close_all(CloseReason::Shutdown);
        }

        #[test]
        fn registry_drop_unparks_and_kills_leftovers() {
            let hook = RecordingPark::default();
            let registry = parked_registry(&hook);
            let _handle = registry.create(opts(Some("w1"), None)).unwrap();
            hook.wait_for_call("park:");
            drop(registry);
            assert_eq!(hook.unpark_calls().len(), 1, "drop must not preserve");
        }

        #[test]
        fn close_all_reports_count_and_unparks() {
            let hook = RecordingPark::default();
            let registry = parked_registry(&hook);
            let _windowed = registry.create(opts(Some("w1"), None)).unwrap();
            let _windowless = registry.create(opts(None, None)).unwrap();
            hook.wait_for_call("park:");

            assert_eq!(registry.close_all(CloseReason::Shutdown), 2);
            assert_eq!(hook.unpark_calls().len(), 1);
        }

        /// A close that runs WHILE `park` is in flight consumes the
        /// provisional reservation and fires its FDSTOREREMOVE before the
        /// FDSTORE lands; the successful park must then compensate with its
        /// own removal of the same name, because no take-once path is left.
        /// Deterministic via re-entrancy: the hook closes the session
        /// through the registry from INSIDE `park`, with enter/exit markers
        /// distinguishing the early provisional remove (between them) from
        /// the required compensating remove (after them).
        #[derive(Default)]
        struct ReentrantCloseState {
            calls: Mutex<Vec<String>>,
            registry: Mutex<Option<Arc<Registry>>>,
        }

        #[derive(Clone, Default)]
        struct ReentrantClosePark(Arc<ReentrantCloseState>);

        impl FdStorePark for ReentrantClosePark {
            fn park(&self, fds: &[(&str, std::os::fd::BorrowedFd<'_>)]) -> bool {
                let fd_name = fds[0].0;
                self.0
                    .calls
                    .lock()
                    .unwrap()
                    .push(format!("park-enter:{fd_name}"));
                // The session id is the middle of the fd name:
                // chan.pty.<session_id>.<child_pid>.
                let sid = fd_name
                    .strip_prefix(FDSTORE_FD_PREFIX)
                    .and_then(|rest| rest.rsplit_once('.'))
                    .map(|(sid, _)| sid.to_string())
                    .expect("chan fd name");
                if let Some(registry) = self.0.registry.lock().unwrap().clone() {
                    // The mid-flight close: consumes the provisional
                    // reservation and sends the early remove.
                    assert!(registry.close(&sid, CloseReason::Explicit));
                }
                self.0
                    .calls
                    .lock()
                    .unwrap()
                    .push(format!("park-exit:{fd_name}"));
                true
            }

            fn unpark(&self, fd_names: &[&str]) {
                record_names(&self.0.calls, "unpark", fd_names.iter().copied());
            }

            fn adopt(&self, _fd_name: &str) -> bool {
                true
            }

            fn changed(&self) {}
        }

        #[test]
        fn close_during_park_gets_a_compensating_remove() {
            let hook = ReentrantClosePark::default();
            let registry = Arc::new(Registry::new(test_config(4096, 8, 600)));
            registry.install_fd_parker(FdStoreParker::new(hook.clone()));
            *hook.0.registry.lock().unwrap() = Some(registry.clone());

            let _handle = registry.create(opts(Some("w1"), None)).unwrap();

            let calls = hook.0.calls.lock().unwrap().clone();
            assert_eq!(calls.len(), 6, "calls: {calls:?}");
            let name = calls[0]
                .strip_prefix("park-enter:")
                .expect("first call is park entry");
            let ring = name.replacen(FDSTORE_FD_PREFIX, FDSTORE_RING_FD_PREFIX, 1);
            assert_eq!(
                calls,
                vec![
                    format!("park-enter:{name}"),
                    // The consumed reservation's EARLY remove, racing ahead
                    // of the store.
                    format!("unpark:{name}"),
                    format!("unpark-ring:{ring}"),
                    format!("park-exit:{name}"),
                    // The COMPENSATING remove for the now-ownerless fds.
                    format!("unpark:{name}"),
                    format!("unpark-ring:{ring}"),
                ],
                "the successful park must compensate for the consumed reservation"
            );
        }

        #[test]
        fn restore_adopts_without_a_store_call_and_unparks_on_close() {
            let hook = RecordingPark::default();
            let registry = parked_registry(&hook);

            // Closing an imported session signals its pid, so the pid is a
            // child of this test, reaped only once the controller that
            // signals it has stopped: until then its pid cannot be reused.
            let mut child = Command::new("sleep")
                .arg("60")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let pid = child.id();
            let pty = native_pty_system().openpty(test_size()).unwrap();
            let raw_fd = pty.master.as_raw_fd().unwrap();
            let master_fd = clone_master_fd(raw_fd).unwrap();
            let meta = FdStoreSessionMeta {
                tenant_prefix: "t".into(),
                session_id: "imported-session".into(),
                tab_name: Some("live-name".into()),
                tab_group: Some("live-group".into()),
                spawn_name: Some("spawn-name".into()),
                spawn_group: Some("spawn-group".into()),
                window_id: Some("w1".into()),
                pane_id: None,
                side: None,
                tab_id: None,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
                mcp_env: false,
                child_pid: Some(pid),
                size: test_size().into(),
                seq: 7,
                generation: 3,
                alt_screen: false,
                private_modes: Vec::new(),
                program_status: None,
            };
            let report = registry.restore_fdstore_sessions(vec![FdStoreSessionImport {
                meta,
                child_identity: RecordedChildIdentity {
                    boot_id: current_boot_id(),
                    start_time: process_start_time(pid),
                },
                master_fd,
                ring_fd: None,
                replay: b"tail".to_vec(),
                sealed_manifest: true,
            }]);
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);

            let handle = registry.attach("imported-session", None).unwrap();
            assert_eq!(
                handle.live_metadata(),
                LiveTerminalMetadata {
                    name: Some("live-name".into()),
                    group: "live-group".into(),
                }
            );
            assert_eq!(handle.spawn_name(), Some("spawn-name"));
            assert_eq!(handle.spawn_group(), Some("spawn-group"));

            let adopt = hook.wait_for_call("adopt:");
            let name = adopt.strip_prefix("adopt:").unwrap().to_string();
            assert_eq!(name, fdstore_fd_name("imported-session", Some(pid)));
            assert!(
                !hook.calls().iter().any(|c| c.starts_with("park:")),
                "adoption must not re-store an inherited fd"
            );

            let session = registry.sessions.lock().unwrap()["imported-session"].clone();
            assert!(registry.close("imported-session", CloseReason::Explicit));
            assert_eq!(hook.unpark_calls(), vec![format!("unpark:{name}")]);
            assert!(
                session.ended.wait(Duration::from_secs(30)).is_some(),
                "the controller of the closed session never stopped"
            );
            child.wait().unwrap();
        }

        struct IdentityChild {
            child: Option<std::process::Child>,
            pin: OwnedFd,
            identity: RecordedChildIdentity,
            controllers: Vec<Arc<Session>>,
        }

        impl IdentityChild {
            fn start(resistant: bool) -> Self {
                use std::io::BufRead;
                let script = if resistant {
                    "trap '' HUP TERM; printf 'ready\\n'; exec sleep 60"
                } else {
                    "printf 'ready\\n'; exec sleep 60"
                };
                let child = Command::new("sh")
                    .args(["-c", script])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap();
                let pid = child.id();
                let pin = rustix::process::pidfd_open(
                    rustix::process::Pid::from_raw(pid as i32).unwrap(),
                    rustix::process::PidfdFlags::empty(),
                )
                .expect("owned-child pidfd_open must work");
                let mut fixture = Self {
                    child: Some(child),
                    pin,
                    identity: RecordedChildIdentity {
                        boot_id: current_boot_id(),
                        start_time: process_start_time(pid),
                    },
                    controllers: Vec::new(),
                };
                let stdout = fixture.child.as_mut().unwrap().stdout.take().unwrap();
                let mut ready = [filedescriptor::pollfd {
                    fd: stdout.as_raw_fd(),
                    events: filedescriptor::POLLIN,
                    revents: 0,
                }];
                assert_eq!(
                    filedescriptor::poll(&mut ready, Some(Duration::from_secs(5))).unwrap(),
                    1
                );
                let mut line = String::new();
                std::io::BufReader::new(stdout)
                    .read_line(&mut line)
                    .unwrap();
                assert_eq!(line, "ready\n");
                assert!(fixture.identity.start_time.is_some());
                fixture
            }

            fn pid(&self) -> u32 {
                self.child.as_ref().unwrap().id()
            }

            fn exited(&self, bound: Duration) -> bool {
                let mut fds = [filedescriptor::pollfd {
                    fd: self.pin.as_raw_fd(),
                    events: filedescriptor::POLLIN,
                    revents: 0,
                }];
                filedescriptor::poll(&mut fds, Some(bound))
                    .expect("owned-child pidfd poll must work");
                assert_eq!(
                    fds[0].revents & !(filedescriptor::POLLIN | filedescriptor::POLLHUP),
                    0
                );
                fds[0].revents != 0
            }

            fn import(&self, id: &str) -> (FdStoreSessionImport, portable_pty::PtyPair) {
                let (mut import, pair) = ringless_import(id, 3, b"kept tail");
                import.meta.child_pid = Some(self.pid());
                import.child_identity = self.identity.clone();
                import.sealed_manifest = true;
                (import, pair)
            }

            fn track(&mut self, registry: &Registry, id: &str) -> Option<Arc<Session>> {
                let session = registry.sessions.lock().unwrap().get(id).cloned();
                if let Some(session) = &session {
                    self.controllers.push(session.clone());
                }
                session
            }
        }

        impl Drop for IdentityChild {
            fn drop(&mut self) {
                let mut stopped = true;
                for session in &self.controllers {
                    session.close(CloseReason::Shutdown);
                    stopped &= session.ended.wait(Duration::from_secs(5)).is_some();
                }
                let _ =
                    rustix::process::pidfd_send_signal(&self.pin, rustix::process::Signal::KILL);
                if stopped {
                    if let Some(mut child) = self.child.take() {
                        let _ = child.wait();
                    }
                } else {
                    // An unfinished numeric-PID controller must not outlive
                    // the fixture's ownership of the process-table entry.
                    std::mem::forget(self.child.take());
                    eprintln!("controller did not stop; child left unreaped for process teardown");
                }
            }
        }

        #[test]
        fn child_identity_import_mismatch_preserves_sentinel() {
            let mut sentinel = IdentityChild::start(false);
            let (mut import, _pair) = sentinel.import("identity-mismatch");
            import.child_identity.start_time = sentinel.identity.start_time.map(|time| time + 1);
            let registry = parked_registry(&RecordingPark::default());
            let report = registry.restore_fdstore_sessions(vec![import]);
            if let Some(session) = sentinel.track(&registry, "identity-mismatch") {
                registry.close("identity-mismatch", CloseReason::Explicit);
                assert!(session.ended.wait(Duration::from_secs(5)).is_some());
            }
            assert!(
                !sentinel.exited(Duration::ZERO),
                "mismatching import authorized a close signal to the sentinel"
            );
            assert_eq!(report.restored, 0);
            assert!(report
                .skipped
                .iter()
                .any(|reason| reason.contains("child start time does not match")));
        }

        #[test]
        fn child_identity_import_missing_evidence_is_not_descriptor_only() {
            let mut child = IdentityChild::start(false);
            let (mut import, _pair) = child.import("identity-missing");
            import.child_identity = RecordedChildIdentity::default();
            let registry = parked_registry(&RecordingPark::default());
            let report = registry.restore_fdstore_sessions(vec![import]);
            child.track(&registry, "identity-missing");
            assert_eq!(
                report.restored, 0,
                "a claimed PID with missing evidence must be refused"
            );
            assert_eq!(report.skipped_sessions[0].child_pid, Some(child.pid()));
            assert!(report.skipped[0].contains("manifest boot id is missing"));
        }

        #[test]
        fn child_identity_descriptor_only_import_has_no_signal_target() {
            let (import, _pair) = ringless_import("identity-no-child", 3, b"tail");
            let registry = parked_registry(&RecordingPark::default());
            assert_eq!(registry.restore_fdstore_sessions(vec![import]).restored, 1);
            let session = registry.sessions.lock().unwrap()["identity-no-child"].clone();
            assert_eq!(session.child_pid, None);
            registry.close("identity-no-child", CloseReason::Explicit);
            assert_eq!(session.ended.wait(Duration::from_secs(5)), Some(false));
        }

        #[test]
        fn restore_fdstore_sessions_holds_window_lifecycle_with_sessions_unlocked() {
            use std::sync::Barrier;
            let (mut import, _pair) = ringless_import("restore-lock-order", 3, b"tail");
            import.meta.window_id = Some("w-restore".into());
            let registry = Arc::new(parked_registry(&RecordingPark::default()));
            let entered = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let (entered_hook, release_hook) = (entered.clone(), release.clone());
            registry.install_window_reaper(WindowReaper::with_lifecycle(
                |_, _, _, _| {},
                move |window, _| {
                    if window == "w-restore" {
                        entered_hook.wait();
                        release_hook.wait();
                    }
                },
            ));
            let worker = registry.clone();
            let restoring =
                std::thread::spawn(move || worker.restore_fdstore_sessions(vec![import]));
            entered.wait();
            let lifecycle_locked = registry.window_lifecycle.try_lock().is_err();
            let sessions_unlocked = registry.sessions.try_lock().is_ok();
            release.wait();
            let report = restoring.join().unwrap();
            assert_eq!(report.restored, 1);
            assert!(
                lifecycle_locked,
                "restore_fdstore_sessions bypassed window_lifecycle during window_became_active"
            );
            assert!(
                sessions_unlocked,
                "restore_fdstore_sessions held sessions lock across window_became_active"
            );
            registry.close_all(CloseReason::Shutdown);
        }

        fn identity_close_control(resistant: bool) {
            let mut child = IdentityChild::start(resistant);
            let (import, _pair) = child.import("identity-close");
            let registry = parked_registry(&RecordingPark::default());
            let report = registry.restore_fdstore_sessions(vec![import]);
            let session = child.track(&registry, "identity-close");
            assert_eq!(report.restored, 1, "{:?}", report.skipped);
            let session = session.unwrap();
            let attached = registry.attach("identity-close", Some(0)).unwrap();
            assert_eq!(attached.replay.concat(), b"kept tail");
            assert!(registry.close("identity-close", CloseReason::Explicit));
            assert!(
                child.exited(Duration::from_secs(5)),
                "verified child did not exit after close"
            );
            let ended = session.ended.wait(Duration::from_secs(5));
            assert_eq!(
                ended,
                Some(true),
                "close must observe the pinned child's exit before fixture reap"
            );
            assert!(!registry.close("identity-close", CloseReason::Explicit));
        }

        #[test]
        fn child_identity_close_observes_normal_child_exit() {
            identity_close_control(false);
        }

        #[test]
        fn child_identity_close_kills_resistant_child() {
            identity_close_control(true);
        }

        #[test]
        fn child_identity_close_after_exit_does_not_require_reaping() {
            let mut child = IdentityChild::start(false);
            let (import, _pair) = child.import("identity-exited");
            let registry = parked_registry(&RecordingPark::default());
            let report = registry.restore_fdstore_sessions(vec![import]);
            let session = child.track(&registry, "identity-exited");
            assert_eq!(report.restored, 1, "{:?}", report.skipped);
            rustix::process::pidfd_send_signal(&child.pin, rustix::process::Signal::KILL).unwrap();
            assert!(child.exited(Duration::from_secs(5)));
            registry.close("identity-exited", CloseReason::Explicit);
            assert_eq!(
                session.unwrap().ended.wait(Duration::from_secs(5)),
                Some(true),
                "an exited pinned child must be observed without reaping or a numeric PID probe"
            );
        }

        #[test]
        fn child_identity_import_retains_a_pidfd_until_close() {
            let mut child = IdentityChild::start(false);
            let count_handles = || {
                let pid_line = format!("Pid:\t{}", child.pid());
                std::fs::read_dir("/proc/self/fdinfo")
                    .unwrap()
                    .filter_map(|entry| {
                        let path = entry.unwrap().path();
                        match std::fs::read_to_string(path) {
                            Ok(info) => Some(info.lines().any(|line| line == pid_line)),
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                            Err(error) => panic!("reading a process handle: {error}"),
                        }
                    })
                    .filter(|matches| *matches)
                    .count()
            };
            let before = count_handles();
            assert_eq!(before, 1, "the fixture owns exactly one cleanup pidfd");
            let (import, _pair) = child.import("identity-retained");
            let registry = parked_registry(&RecordingPark::default());
            let report = registry.restore_fdstore_sessions(vec![import]);
            let during = count_handles();
            let session = child.track(&registry, "identity-retained");
            assert_eq!(report.restored, 1, "{:?}", report.skipped);
            assert_eq!(
                during,
                before + 1,
                "an imported controller must retain its own verified pidfd"
            );
            registry.close("identity-retained", CloseReason::Explicit);
            assert!(session
                .unwrap()
                .ended
                .wait(Duration::from_secs(5))
                .is_some());
        }

        #[test]
        fn child_identity_expired_pidfd_does_not_signal_a_later_child() {
            let mut original = IdentityChild::start(false);
            let sentinel = IdentityChild::start(false);
            rustix::process::pidfd_send_signal(&original.pin, rustix::process::Signal::KILL)
                .unwrap();
            original.child.take().unwrap().wait().unwrap();
            let mut signals = Vec::new();
            assert!(terminate_imported_child_with(
                &original.pin,
                |pin, signal| {
                    signals.push(signal_imported_child(pin, signal));
                },
                imported_child_exited_within
            ));
            assert_eq!(signals, vec![Err(rustix::io::Errno::SRCH); 2]);
            assert!(terminate_imported_child(&original.pin));
            assert!(
                !sentinel.exited(Duration::ZERO),
                "an expired handle must not target the sentinel"
            );
        }

        #[test]
        fn child_identity_snapshot_retains_imported_time() {
            let mut child = IdentityChild::start(false);
            let (import, _pair) = child.import("identity-snapshot");
            let registry = parked_registry(&RecordingPark::default());
            let report = registry.restore_fdstore_sessions(vec![import]);
            child.track(&registry, "identity-snapshot");
            assert_eq!(report.restored, 1, "{:?}", report.skipped);
            let entries = registry.fdstore_manifest_sessions("t");
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].child_start_time, child.identity.start_time);
        }

        #[test]
        fn child_identity_failed_capture_stays_absent_in_snapshots() {
            let child = IdentityChild::start(false);
            let reads = std::cell::Cell::new(0);
            let captured = capture_child_start_time(child.child.as_ref().unwrap(), |pid| {
                assert_eq!(pid, child.pid());
                reads.set(reads.get() + 1);
                None
            });
            let (mut session, _commands) =
                test_agent_session(1024, "identity-absent", None, None, None, &[]);
            let state = Arc::get_mut(&mut session).unwrap();
            state.child_pid = Some(child.pid());
            state.child_start_time = captured;
            session.adopt_fdstore(&RecordingPark::default().parker());
            assert!(process_start_time(child.pid()).is_some());
            for _ in 0..2 {
                assert_eq!(
                    session
                        .fdstore_manifest_entry("t")
                        .unwrap()
                        .child_start_time,
                    None,
                    "a failed initial capture must stay absent when procfs is readable"
                );
            }
            assert_eq!(reads.get(), 1);
        }

        #[test]
        fn child_identity_snapshot_does_not_refresh_recorded_time() {
            let child = IdentityChild::start(false);
            let recorded = child.identity.start_time.unwrap() + 1;
            let (mut session, _commands) =
                test_agent_session(1024, "identity-recorded", None, None, None, &[]);
            let state = Arc::get_mut(&mut session).unwrap();
            state.child_pid = Some(child.pid());
            state.child_start_time = Some(recorded);
            session.adopt_fdstore(&RecordingPark::default().parker());
            let entry = session.fdstore_manifest_entry("t").unwrap();
            assert_eq!(
                entry.child_start_time,
                Some(recorded),
                "snapshot export must copy its recorded time without refreshing the numeric PID"
            );
        }

        #[test]
        fn child_identity_close_keeps_the_selected_handle() {
            #[derive(Clone, Copy)]
            struct Handle(&'static str);
            let current = std::cell::Cell::new("original");
            let handle = Handle(current.get());
            current.set("sentinel-before-close");
            let trace = std::cell::RefCell::new(Vec::new());
            let waits = std::cell::Cell::new(0);
            let ended = terminate_imported_child_with(
                handle,
                |target, signal| {
                    trace.borrow_mut().push((target.0, format!("{signal:?}")));
                    if signal == rustix::process::Signal::TERM {
                        current.set("sentinel-after-term");
                    }
                },
                |target, bound| {
                    trace
                        .borrow_mut()
                        .push((target.0, format!("wait:{bound:?}")));
                    waits.set(waits.get() + 1);
                    waits.get() == 2
                },
            );
            assert!(ended);
            let trace = trace.borrow();
            assert_eq!(trace.len(), 5);
            assert!(
                trace.iter().all(|(target, _)| *target == "original"),
                "close redirected a retained handle: {trace:?}"
            );
            assert_eq!(current.get(), "sentinel-after-term");
            assert_eq!(trace[2].1, format!("wait:{IMPORTED_CHILD_EXIT_GRACE:?}"));
            assert_eq!(trace[4].1, "wait:500ms");
        }

        #[test]
        fn child_identity_controller_uses_the_verified_handle_at_every_edge() {
            fn handles_for(pid: u32) -> BTreeSet<RawFd> {
                let pid_line = format!("Pid:\t{pid}");
                std::fs::read_dir("/proc/self/fdinfo")
                    .unwrap()
                    .filter_map(|entry| {
                        let entry = entry.unwrap();
                        let info = match std::fs::read_to_string(entry.path()) {
                            Ok(info) => info,
                            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
                            Err(error) => panic!("reading a process handle: {error}"),
                        };
                        info.lines()
                            .any(|line| line == pid_line)
                            .then(|| entry.file_name().to_str().unwrap().parse().unwrap())
                    })
                    .collect()
            }

            let mut original = IdentityChild::start(false);
            let before_close = IdentityChild::start(false);
            let after_term = IdentityChild::start(false);
            let before = handles_for(original.pid());
            let (import, _pair) = original.import("identity-controller-selection");
            let registry = parked_registry(&RecordingPark::default());
            let report = registry.restore_fdstore_sessions(vec![import]);
            let session = original.track(&registry, "identity-controller-selection");
            assert_eq!(report.restored, 1, "{:?}", report.skipped);
            let session = session.unwrap();
            let during = handles_for(original.pid());
            let verified: Vec<_> = during.difference(&before).copied().collect();
            assert_eq!(verified.len(), 1);
            let verified = verified[0];

            // Only the numeric lookup is modeled. The controller and its
            // selected descriptor are real, and all fixture children stay owned.
            let numeric_lookup = Arc::new(std::sync::atomic::AtomicU32::new(before_close.pid()));
            let trace = Arc::new(Mutex::new(Vec::new()));
            let observed = trace.clone();
            let lookup = numeric_lookup.clone();
            let later_pid = after_term.pid();
            IMPORTED_CHILD_CLOSE_HOOKS.lock().unwrap().push((
                original.pid(),
                Box::new(move |pin| {
                    let mut waits = 0;
                    terminate_imported_child_with(
                        pin,
                        |selected, signal| {
                            observed.lock().unwrap().push((
                                selected.as_raw_fd(),
                                format!("{signal:?}"),
                                lookup.load(Ordering::SeqCst),
                            ));
                            if signal == rustix::process::Signal::TERM {
                                lookup.store(later_pid, Ordering::SeqCst);
                            }
                        },
                        |selected, bound| {
                            observed.lock().unwrap().push((
                                selected.as_raw_fd(),
                                format!("wait:{bound:?}"),
                                lookup.load(Ordering::SeqCst),
                            ));
                            waits += 1;
                            waits == 2
                        },
                    )
                }),
            ));
            assert!(registry.close("identity-controller-selection", CloseReason::Explicit));
            let ended = session.ended.wait(Duration::from_secs(5));
            // Disarm even if the controller never reached the hook.
            IMPORTED_CHILD_CLOSE_HOOKS
                .lock()
                .unwrap()
                .retain(|(pid, _)| *pid != original.pid());
            assert_eq!(ended, Some(true));
            let trace = trace.lock().unwrap();
            assert_eq!(
                trace.len(),
                5,
                "the controller must drive the injected close"
            );
            assert!(
                trace.iter().all(|(fd, _, _)| *fd == verified),
                "the imported controller must use its verified handle at every close edge: {trace:?}"
            );
            assert_eq!(
                trace
                    .iter()
                    .map(|(_, action, _)| action.clone())
                    .collect::<Vec<_>>(),
                [
                    format!("{:?}", rustix::process::Signal::HUP),
                    format!("{:?}", rustix::process::Signal::TERM),
                    "wait:1s".to_string(),
                    format!("{:?}", rustix::process::Signal::KILL),
                    "wait:500ms".to_string(),
                ]
            );
            assert_eq!(trace[0].2, before_close.pid());
            assert_eq!(trace[1].2, before_close.pid());
            assert!(trace[2..]
                .iter()
                .all(|(_, _, pid)| *pid == after_term.pid()));
            assert!(!original.exited(Duration::ZERO));
            assert!(!before_close.exited(Duration::ZERO));
            assert!(!after_term.exited(Duration::ZERO));
        }

        /// A stand-in for the systemd fd store and the restart manifest file:
        /// `park` keeps a duplicate of every fd it is handed under its store
        /// name and publishes the manifest from a registry snapshot, as the
        /// devserver's additive commit does. What the next process imports is
        /// the last published manifest joined with the stored fds by name.
        #[derive(Clone, Default)]
        struct StoreSim(Arc<StoreSimState>);

        #[derive(Default)]
        struct StoreSimState {
            fds: Mutex<HashMap<String, OwnedFd>>,
            registry: Mutex<std::sync::Weak<Registry>>,
            published: Mutex<Vec<FdStoreManifestEntry>>,
            /// How many manifests were published.
            commits: AtomicUsize,
        }

        impl StoreSim {
            fn serve(&self, registry: &Arc<Registry>) {
                *self.0.registry.lock().unwrap() = Arc::downgrade(registry);
                registry.install_fd_parker(FdStoreParker::new(self.clone()));
            }

            /// Rewrite the manifest from the live parked set, and tell the
            /// registry it is committed, as the devserver's writes do.
            fn publish(&self) {
                let registry = self.0.registry.lock().unwrap().upgrade();
                if let Some(registry) = registry {
                    self.0.commits.fetch_add(1, Ordering::Relaxed);
                    let entries = registry.fdstore_manifest_sessions("t");
                    registry.fdstore_manifest_committed("t", &entries);
                    *self.0.published.lock().unwrap() = entries;
                }
            }

            /// The next process's imports, built from the last published
            /// manifest and the fds the store retained.
            fn imports(&self) -> Vec<FdStoreSessionImport> {
                let mut fds = self.0.fds.lock().unwrap();
                std::mem::take(&mut *self.0.published.lock().unwrap())
                    .into_iter()
                    .map(|entry| FdStoreSessionImport {
                        child_identity: RecordedChildIdentity {
                            boot_id: current_boot_id(),
                            start_time: entry.child_start_time,
                        },
                        master_fd: fds
                            .remove(&entry.fd_name)
                            .expect("the store retains every manifested PTY"),
                        ring_fd: entry.ring_fd_name.map(|name| {
                            fds.remove(&name)
                                .expect("the store retains every manifested ring file")
                        }),
                        meta: entry.meta,
                        replay: entry.replay,
                        // Published at park and on changes, never by a seal.
                        sealed_manifest: false,
                    })
                    .collect()
            }

            /// The ring file stored under `name`, read back as a next process
            /// would.
            fn stored_ring(&self, name: &str) -> (RingFile, u64) {
                let fd = self.0.fds.lock().unwrap()[name]
                    .try_clone()
                    .expect("duplicate a stored fd");
                let mut file = RingFile::adopt(fd).expect("a ring file");
                let (end, _) = file.read().expect("a readable ring file");
                (file, end)
            }

            /// What a next process imports when the one before it died
            /// before its first manifest commit: the same published manifest
            /// and a duplicate of every fd, which the store keeps for the
            /// process after it.
            fn imports_keeping(&self) -> Vec<FdStoreSessionImport> {
                let fds = self.0.fds.lock().unwrap();
                let duplicate = |name: &str| {
                    fds.get(name)
                        .expect("the store retains every manifested fd")
                        .try_clone()
                        .expect("duplicate a stored fd")
                };
                self.0
                    .published
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|entry| FdStoreSessionImport {
                        child_identity: RecordedChildIdentity {
                            boot_id: current_boot_id(),
                            start_time: entry.child_start_time,
                        },
                        master_fd: duplicate(&entry.fd_name),
                        ring_fd: entry.ring_fd_name.as_deref().map(duplicate),
                        meta: entry.meta.clone(),
                        replay: entry.replay.clone(),
                        sealed_manifest: false,
                    })
                    .collect()
            }
        }

        impl StoreSim {
            fn store(&self, fds: &[(&str, std::os::fd::BorrowedFd<'_>)]) {
                for (name, fd) in fds {
                    self.0.fds.lock().unwrap().insert(
                        name.to_string(),
                        fd.try_clone_to_owned().expect("duplicate a parked fd"),
                    );
                }
            }
        }

        impl FdStorePark for StoreSim {
            fn park(&self, fds: &[(&str, std::os::fd::BorrowedFd<'_>)]) -> bool {
                self.store(fds);
                self.publish();
                true
            }

            fn park_deferring_commit(&self, fds: &[(&str, std::os::fd::BorrowedFd<'_>)]) -> bool {
                self.store(fds);
                true
            }

            fn unpark(&self, fd_names: &[&str]) {
                let mut fds = self.0.fds.lock().unwrap();
                for name in fd_names {
                    fds.remove(*name);
                }
            }

            fn adopt(&self, _fd_name: &str) -> bool {
                true
            }

            fn changed(&self) {
                self.publish();
            }
        }

        /// The live ring these tests run with: over the manifest's replay
        /// tail and under the default 2 MiB ring.
        const LIVE_RING_BYTES: usize = 4 * FDSTORE_REPLAY_BYTES;

        /// A windowed session over a real PTY master with no child process,
        /// registered and parked in `registry`, so every byte in its ring is
        /// one the test recorded. The returned pair keeps the slave open.
        fn parked_session_without_a_child(
            registry: &Registry,
            id: &str,
        ) -> (Arc<Session>, portable_pty::PtyPair) {
            let pair = native_pty_system().openpty(test_size()).unwrap();
            let master_fd = clone_master_fd(pair.master.as_raw_fd().unwrap()).unwrap();
            let template =
                Arc::try_unwrap(test_agent_session(LIVE_RING_BYTES, id, None, None, None, &[]).0)
                    .expect("a fresh test session has one owner");
            let session = Arc::new(Session {
                master_fd: Some(master_fd),
                window_id: Mutex::new(Some("w1".to_string())),
                ..template
            });
            registry
                .sessions
                .lock()
                .unwrap()
                .insert(id.to_string(), session.clone());
            registry.park_if_windowed(&session);
            assert!(session.is_fdstore_parked());
            (session, pair)
        }

        /// Distinct printable lines, so a replay that is short, shifted or
        /// reordered cannot compare equal.
        fn numbered_lines(bytes: usize) -> Vec<u8> {
            let mut out = Vec::with_capacity(bytes + 32);
            let mut line = 0u64;
            while out.len() < bytes {
                out.extend_from_slice(format!("ring line {line:08}\n").as_bytes());
                line += 1;
            }
            out.truncate(bytes);
            out
        }

        // A restart must not shorten a session's replay: a fresh attach after
        // the import replays what the same attach replayed before it, the
        // whole live ring, not the manifest's bounded tail.
        #[test]
        fn a_restore_replays_the_whole_parked_ring_not_the_manifest_tail() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let id = "ring-over-the-tail";
            let (session, _pair) = parked_session_without_a_child(&registry, id);

            let written = numbered_lines(3 * FDSTORE_REPLAY_BYTES + 123);
            for chunk in written.chunks(4096) {
                session.record_output(chunk);
            }
            let before = registry.attach(id, Some(0)).unwrap();
            assert_eq!(before.missed_bytes, 0);
            assert!(
                before.replay.concat() == written,
                "the live ring holds every byte written"
            );
            drop(before);

            // A graceful restart: the final manifest write, then the detach.
            store.publish();
            assert_eq!(registry.detach_parked_sessions(), 1);
            drop(session);

            let next = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let report = next.restore_fdstore_sessions(store.imports());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let after = next.attach(id, Some(0)).unwrap();
            assert_eq!(
                after.missed_bytes, 0,
                "a fresh attach after the restore misses bytes the parked ring held"
            );
            assert_eq!(after.seq, written.len() as u64);
            let replay = after.replay.concat();
            assert!(
                replay == written,
                "the restored replay is {} bytes of the {} the parked ring held",
                replay.len(),
                written.len()
            );
        }

        // Output does not refresh the manifest, so a crash restores from the
        // manifest published at the last park, move or rename. The output
        // the session took after that publication must still reach a fresh
        // attach, with `seq` counting it.
        #[test]
        fn a_crash_restore_keeps_output_written_after_the_last_manifest() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let id = "ring-after-the-manifest";
            let (session, _pair) = parked_session_without_a_child(&registry, id);

            let early = numbered_lines(1000);
            session.record_output(&early);
            // A metadata change republishes the manifest mid-life, as a
            // cross-window move does; nothing republishes it after this.
            store.changed();
            let late = numbered_lines(FDSTORE_REPLAY_BYTES / 2);
            for chunk in late.chunks(4096) {
                session.record_output(chunk);
            }
            let mut written = early.clone();
            written.extend_from_slice(&late);

            // The crash: no final manifest write. The store keeps the fds.
            assert_eq!(registry.detach_parked_sessions(), 1);
            drop(session);

            let next = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let report = next.restore_fdstore_sessions(store.imports());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let after = next.attach(id, Some(0)).unwrap();
            assert_eq!(after.missed_bytes, 0);
            let replay = after.replay.concat();
            assert!(
                replay == written,
                "the crash restore replays {} bytes, the session took {} (the manifest saw {})",
                replay.len(),
                written.len(),
                early.len()
            );
            assert_eq!(
                after.seq,
                written.len() as u64,
                "the restored seq counts the output written after the manifest"
            );
        }

        /// A crash restore of a parked session over a real PTY whose manifest
        /// was written at 80x24. With `resized_to`, the PTY is resized after
        /// that manifest write as the controller does it (the kernel's size,
        /// then the session's record), and no manifest follows. Returns the
        /// restored session's handle and the pair, whose master is the
        /// restored PTY's.
        fn restore_after_a_resize(
            id: &str,
            resized_to: Option<PtySize>,
        ) -> (Registry, AttachHandle, portable_pty::PtyPair) {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let (session, pair) = parked_session_without_a_child(&registry, id);
            store.changed();
            if let Some(size) = resized_to {
                pair.master.resize(size).unwrap();
                *session.winsize.lock().unwrap() = size;
            }
            assert_eq!(registry.detach_parked_sessions(), 1);
            drop(session);

            let next = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let report = next.restore_fdstore_sessions(store.imports());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let after = next.attach(id, None).unwrap();
            (next, after, pair)
        }

        // A resize the controller applied after the last manifest write is in
        // the kernel's size, not the manifest's. The restored session starts
        // from the kernel's, so a client declaring the manifest's stale size
        // is fitted before its first repaint.
        #[test]
        fn a_restore_takes_the_ptys_real_size_not_the_manifests() {
            let real = PtySize {
                rows: 43,
                cols: 132,
                pixel_width: 0,
                pixel_height: 0,
            };
            let (_next, mut after, pair) =
                restore_after_a_resize("resized-after-the-manifest", Some(real));
            assert!(
                after.fit(test_size()),
                "a client declaring the manifest's 80x24 must be fitted: the PTY is at 132x43"
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                match after.rx.try_recv() {
                    Ok(SessionEvent::Resize(size)) if size == test_size() => break,
                    Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                    Err(error) => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "the restored PTY never took 80x24: {error:?}"
                        );
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
            let kernel = pair.master.get_size().unwrap();
            assert_eq!((kernel.cols, kernel.rows), (80, 24));
        }

        #[test]
        fn first_size_candidate_cannot_resize_a_restored_pty() {
            let (_next, after, pair) = restore_after_a_resize("restored-size-owner", None);
            assert!(
                !after.fit_if_unsized(PtySize {
                    cols: 132,
                    ..test_size()
                }),
                "a restored PTY is already sized"
            );
            assert_eq!(pair.master.get_size().unwrap(), test_size());
            assert!(
                after.fit(PtySize {
                    cols: 132,
                    ..test_size()
                }),
                "a visible client can still fit a restored PTY"
            );
        }

        // When no resize followed the manifest, its size is the PTY's, and a
        // client declaring it is not resized.
        #[test]
        fn a_restore_whose_manifest_has_the_real_size_fits_nothing() {
            let (_next, after, _pair) = restore_after_a_resize("sized-as-the-manifest", None);
            assert!(
                !after.fit(test_size()),
                "a client declaring the PTY's own 80x24 needs no resize"
            );
        }

        /// The import of a manifest entry that names no ring file, as a
        /// manifest from before ring files or a partial store gives, from a
        /// manifest that is not the seal's final write: a
        /// windowed session over a real PTY master with no child process,
        /// ending at `tail`'s length. The returned pair keeps the slave open.
        fn ringless_import(
            id: &str,
            generation: u64,
            tail: &[u8],
        ) -> (FdStoreSessionImport, portable_pty::PtyPair) {
            let pair = native_pty_system().openpty(test_size()).unwrap();
            let master_fd = clone_master_fd(pair.master.as_raw_fd().unwrap()).unwrap();
            let meta = FdStoreSessionMeta {
                tenant_prefix: "t".into(),
                session_id: id.into(),
                tab_name: None,
                tab_group: None,
                spawn_name: None,
                spawn_group: None,
                window_id: Some("w1".into()),
                pane_id: None,
                side: None,
                tab_id: None,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
                mcp_env: false,
                child_pid: None,
                size: test_size().into(),
                seq: tail.len() as u64,
                generation,
                alt_screen: false,
                private_modes: Vec::new(),
                program_status: None,
            };
            let import = FdStoreSessionImport {
                meta,
                child_identity: RecordedChildIdentity::default(),
                master_fd,
                ring_fd: None,
                replay: tail.to_vec(),
                sealed_manifest: false,
            };
            (import, pair)
        }

        fn assert_lossy_restore_replaces_view(since: u64) {
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            let tail = b"\x1b[>8uretained row\r\n";
            let (import, _pair) = ringless_import("replace-view", 5, tail);
            let report = registry.restore_fdstore_sessions(vec![import]);
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let handle = registry
                .get_or_create_for_ws(
                    Some("replace-view"),
                    Some(since),
                    opts(Some("w1"), None),
                    TerminalPlacement::default(),
                    Some(5),
                    None,
                )
                .unwrap();
            assert_ne!(handle.generation, 5);
            assert_eq!(handle.replay.concat(), tail);
            assert_eq!(handle.seq, tail.len() as u64);
            assert_eq!(handle.missed_bytes, since.saturating_sub(handle.seq));
            assert!(!handle.continues_view);
            assert!(
                handle.replaces_view,
                "a lossy predecessor's whole-ring answer must reset the kept view"
            );
        }

        #[test]
        fn restore_view_reset_preserves_a_skipped_alternate_screen_replay() {
            for since in [6, 29, 40] {
                let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
                let tail = b"history row\r\n\x1b[?1049h\x1b[>8utui";
                let (mut import, _pair) = ringless_import("alternate-view", 5, tail);
                import.meta.alt_screen = true;
                let report = registry.restore_fdstore_sessions(vec![import]);
                assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
                let handle = registry
                    .get_or_create_for_ws(
                        Some("alternate-view"),
                        Some(since),
                        opts(Some("w1"), None),
                        TerminalPlacement::default(),
                        Some(5),
                        None,
                    )
                    .unwrap();
                assert_ne!(handle.generation, 5);
                assert!(handle.alt_screen);
                assert!(handle.replay.is_empty());
                assert_eq!(handle.seq, tail.len() as u64);
                assert_eq!(handle.missed_bytes, 0);
                assert!(!handle.continues_view);
                assert!(
                    !handle.replaces_view,
                    "skipping alternate-screen replay must preserve the kept view and keyboard modes"
                );
            }
        }

        #[test]
        fn restore_view_reset_replaces_a_cursor_past_the_restored_bound() {
            assert_lossy_restore_replaces_view(40);
        }

        #[test]
        fn restore_view_reset_replaces_a_cursor_at_the_restored_bound() {
            assert_lossy_restore_replaces_view(b"\x1b[>8uretained row\r\n".len() as u64);
        }

        #[test]
        fn restore_view_reset_replaces_a_cursor_before_the_restored_bound() {
            assert_lossy_restore_replaces_view(6);
        }

        #[test]
        fn restore_view_reset_preserves_an_empty_restored_ring() {
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            let (import, _pair) = ringless_import("empty-restored-view", 5, b"");
            let report = registry.restore_fdstore_sessions(vec![import]);
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let handle = registry
                .get_or_create_for_ws(
                    Some("empty-restored-view"),
                    Some(8),
                    opts(Some("w1"), None),
                    TerminalPlacement::default(),
                    Some(5),
                    None,
                )
                .unwrap();
            assert_ne!(handle.generation, 5);
            assert!(handle.replay.is_empty());
            assert_eq!(handle.seq, 0);
            assert_eq!(handle.missed_bytes, 8);
            assert!(
                !handle.replaces_view,
                "an empty restored ring has no replay to replace the kept view"
            );
        }

        #[test]
        fn restore_view_reset_replaces_another_life_with_an_empty_replay() {
            for alt_screen in [false, true] {
                let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
                let (mut import, _pair) = ringless_import("other-life-empty", 5, b"");
                import.sealed_manifest = true;
                import.meta.alt_screen = alt_screen;
                let report = registry.restore_fdstore_sessions(vec![import]);
                assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
                let handle = registry
                    .get_or_create_for_ws(
                        Some("other-life-empty"),
                        Some(8),
                        opts(Some("w1"), None),
                        TerminalPlacement::default(),
                        Some(4),
                        None,
                    )
                    .unwrap();
                assert_eq!(handle.generation, 5);
                assert_eq!(handle.alt_screen, alt_screen);
                assert!(handle.replay.is_empty());
                assert_eq!(handle.seq, 0);
                assert!(!handle.continues_view);
                assert!(
                    handle.replaces_view,
                    "another life's view must reset even when no bytes are replayed"
                );
            }
        }

        #[test]
        fn restore_view_reset_preserves_exact_and_current_generation_resumes() {
            for sealed in [false, true] {
                let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
                let tail = b"\x1b[>8uretained row\r\n";
                let (mut import, _pair) = ringless_import("preserve-view", 5, tail);
                import.sealed_manifest = sealed;
                let report = registry.restore_fdstore_sessions(vec![import]);
                assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
                let fresh = registry
                    .get_or_create_for_ws(
                        Some("preserve-view"),
                        Some(0),
                        opts(Some("w1"), None),
                        TerminalPlacement::default(),
                        None,
                        None,
                    )
                    .unwrap();
                assert!(!fresh.replaces_view, "a fresh view has no kept screen");
                let generation = fresh.generation;
                assert_eq!(generation == 5, sealed);
                drop(fresh);
                let resumed = registry
                    .get_or_create_for_ws(
                        Some("preserve-view"),
                        Some(tail.len() as u64),
                        opts(Some("w1"), None),
                        TerminalPlacement::default(),
                        Some(generation),
                        None,
                    )
                    .unwrap();
                assert!(resumed.continues_view);
                assert!(!resumed.replaces_view);
                assert_eq!(resumed.missed_bytes, 0);
                assert!(resumed.replay.is_empty());
            }
        }

        // Activation gives every session restored without a ring file its
        // ring file and commits the manifest once. The first boot after an
        // upgrade restores every session that way, and a commit per session
        // rewrote the manifest, with every tail not yet dropped, once each.
        #[test]
        fn activation_commits_the_manifest_once_for_every_session_without_a_ring_file() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let mut imports = Vec::new();
            let mut pairs = Vec::new();
            for n in 0..3 {
                let id = format!("restored-without-a-ring-{n}");
                let (import, pair) = ringless_import(&id, 1, b"restored");
                // The store retains the PTY the previous process parked.
                store.0.fds.lock().unwrap().insert(
                    fdstore_fd_name(&id, None),
                    import.master_fd.try_clone().unwrap(),
                );
                imports.push(import);
                pairs.push(pair);
            }
            let report = registry.restore_fdstore_sessions(imports);
            assert_eq!(report.restored, 3, "skipped: {:?}", report.skipped);

            // Activation: the reconcile, then the manifest rewrite.
            let before = store.0.commits.load(Ordering::Relaxed);
            registry.park_unparked_windowed_sessions();
            store.publish();
            let commits = store.0.commits.load(Ordering::Relaxed) - before;
            assert_eq!(
                commits, 1,
                "activation committed the manifest {commits} times for three sessions without a ring file, want once"
            );
            let published = store.0.published.lock().unwrap();
            let fds = store.0.fds.lock().unwrap();
            for entry in published.iter() {
                let ring_name = entry.ring_fd_name.as_deref().expect("a ring file named");
                assert!(fds.contains_key(ring_name), "{ring_name} is stored");
                assert!(entry.replay.is_empty(), "a mirrored ring carries no tail");
            }
            assert_eq!(published.len(), 3);
        }

        // A session restored without a ring file (a manifest from before ring
        // files, a partial store, a failed create) is given one when parking
        // activates, so the restore after the next crash replays its whole
        // ring rather than the manifest's tail.
        #[test]
        fn a_session_restored_without_a_ring_file_gets_one_at_activation() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let id = "restored-without-a-ring";
            let restored = numbered_lines(1000);
            let (import, _pair) = ringless_import(id, 3, &restored);
            // The store retains the PTY the previous process parked.
            store.0.fds.lock().unwrap().insert(
                fdstore_fd_name(id, None),
                import.master_fd.try_clone().unwrap(),
            );
            let report = registry.restore_fdstore_sessions(vec![import]);
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);

            // Activation: the reconcile, then the manifest rewrite.
            registry.park_unparked_windowed_sessions();
            store.publish();
            let ring_name = fdstore_ring_fd_name(id, None);
            let stored_ring = store.0.fds.lock().unwrap().contains_key(&ring_name);

            let late = numbered_lines(3 * FDSTORE_REPLAY_BYTES + 77);
            for chunk in late.chunks(4096) {
                assert!(registry.inject_output(id, chunk));
            }
            let mut written = restored.clone();
            written.extend_from_slice(&late);
            // A rename republishes the manifest; then the crash.
            store.changed();
            assert_eq!(registry.detach_parked_sessions(), 1);

            let next = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let report = next.restore_fdstore_sessions(store.imports());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let after = next.attach(id, Some(0)).unwrap();
            let replay = after.replay.concat();
            assert!(
                replay == written,
                "the second restore replays {} bytes of the {} the session took",
                replay.len(),
                written.len()
            );
            assert_eq!(after.missed_bytes, 0);
            assert!(stored_ring, "activation stores {ring_name} beside the PTY");
        }

        // The alt-screen flag and the private modes travel with the ring's
        // bytes. vim is open at the last manifest rewrite, then quits, a build
        // prints, and the process is killed: the restore takes the bytes from
        // the ring file, and must take the flags from the same moment, or a
        // fresh attach replays nothing under a stale alt-screen flag.
        #[test]
        fn a_crash_restore_takes_the_terminal_flags_with_the_ring() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let id = "flags-beside-the-bytes";
            let (session, _pair) = parked_session_without_a_child(&registry, id);

            session.record_output(b"$ vim notes\r\n\x1b[?1049h\x1b[?1000h\x1b[?1006hvim's screen");
            // A move republishes the manifest while vim is open.
            store.changed();
            session.record_output(b"\x1b[?1006l\x1b[?1000l\x1b[?1049l$ make\r\n");
            let build = numbered_lines(FDSTORE_REPLAY_BYTES / 2);
            for chunk in build.chunks(4096) {
                session.record_output(chunk);
            }
            assert_eq!(registry.detach_parked_sessions(), 1);
            drop(session);

            let next = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let report = next.restore_fdstore_sessions(store.imports());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let after = next.attach(id, Some(0)).unwrap();
            let replay = after.replay.concat();
            assert!(
                replay.ends_with(&build),
                "a fresh attach after the crash replays {} bytes, want the build output after vim quit",
                replay.len()
            );
            assert!(!after.alt_screen, "vim quit before the crash");
            assert!(
                after.mode_reassert.is_empty(),
                "vim's mouse modes are reasserted after it quit: {:?}",
                String::from_utf8_lossy(&after.mode_reassert)
            );
        }

        // A manifest entry whose ring file is mirroring carries no tail: the
        // file holds the ring. When that file is then unusable, the session
        // restores at the manifest's seq with an empty ring, and a fresh
        // attach reports every byte before it as missed.
        #[test]
        fn a_mirrored_ring_carries_no_manifest_tail() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let id = "ring-without-a-tail";
            let (session, _pair) = parked_session_without_a_child(&registry, id);
            session.record_output(&numbered_lines(5000));
            store.changed();
            {
                let published = store.0.published.lock().unwrap();
                assert!(
                    published[0].replay.is_empty(),
                    "a mirrored ring carries no tail"
                );
                assert_eq!(published[0].meta.seq, 5000);
            }
            let ring_name = fdstore_ring_fd_name(id, None);
            let ring_file =
                File::from(store.0.fds.lock().unwrap()[&ring_name].try_clone().unwrap());
            std::os::unix::fs::FileExt::write_all_at(&ring_file, b"NOTARING", 0).unwrap();
            assert_eq!(registry.detach_parked_sessions(), 1);
            drop(session);

            let next = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let report = next.restore_fdstore_sessions(store.imports());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let after = next.attach(id, Some(0)).unwrap();
            assert!(after.replay.concat().is_empty());
            assert_eq!(after.seq, 5000);
            assert_eq!(
                after.missed_bytes, 5000,
                "the notice counts the lost history"
            );
        }

        // A ring whose mirror stopped after a failed write keeps its tail in
        // the manifest: its file ends behind the session.
        #[test]
        fn a_ring_whose_mirror_stopped_keeps_its_manifest_tail() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let (session, _pair) = parked_session_without_a_child(&registry, "tail-kept");
            session.record_output(&numbered_lines(1000));
            session
                .output
                .lock()
                .unwrap()
                .ring
                .fail_one_mirror_write_after(0);
            session.record_output(b"after the failed write\n");
            store.changed();
            let published = store.0.published.lock().unwrap();
            assert!(published[0].ring_fd_name.is_some());
            assert!(
                published[0].replay.ends_with(b"after the failed write\n"),
                "a ring without a mirror carries its tail"
            );
        }

        // A write to the ring file that fails, as one refused for memory would,
        // stops the mirror while the session goes on, and the file marks the
        // stop. After a crash the restore from that file knows it may end
        // behind the session: the previous process's client, whose cursor is
        // past the file's end, gets the whole ring and a notice, even once
        // this process's output moves the end past that cursor.
        #[test]
        fn a_restore_from_a_ring_file_that_stopped_refuses_old_cursors_past_it() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let id = "ring-file-stopped";
            let (session, _pair) = parked_session_without_a_child(&registry, id);
            let early = numbered_lines(1000);
            session.record_output(&early);
            session
                .output
                .lock()
                .unwrap()
                .ring
                .fail_one_mirror_write_after(0);
            session.record_output(&b"lost ".repeat(120));
            let attached = registry.attach(id, Some(0)).unwrap();
            let (cursor, generation) = (attached.seq, attached.generation);
            assert_eq!(cursor, 1600);
            drop(attached);
            assert_eq!(registry.detach_parked_sessions(), 1);
            drop(session);

            let next = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let report = next.restore_fdstore_sessions(store.imports());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let late = b"after the restart\n".repeat(60);
            assert!(next.inject_output(id, &late));
            let resumed = next
                .get_or_create_for_ws(
                    Some(id),
                    Some(cursor),
                    opts(Some("w1"), None),
                    TerminalPlacement::default(),
                    Some(generation),
                    None,
                )
                .unwrap();
            let mut ring = early.clone();
            ring.extend_from_slice(&late);
            assert!(
                resumed.replay.concat() == ring,
                "the old client's cursor past the stopped file replays {} bytes, want the whole ring",
                resumed.replay.concat().len()
            );
            assert_eq!(resumed.missed_bytes, 600);
            assert_ne!(resumed.generation, generation);
        }

        // A ring park the store refuses (its cap, a failed store, barrier or
        // commit) leaves the session as it was: its PTY parked alone, no ring
        // file named or mirrored, the manifest's tail kept.
        #[test]
        fn a_refused_ring_park_leaves_the_pty_parked_alone() {
            let hook = RecordingPark::default();
            let registry = parked_registry(&hook);
            let id = "ring-park-refused";
            let (import, _pair) = ringless_import(id, 1, b"restored");
            let report = registry.restore_fdstore_sessions(vec![import]);
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            hook.0.refuse_park.store(true, Ordering::Relaxed);
            registry.park_unparked_windowed_sessions();

            let ring_name = fdstore_ring_fd_name(id, None);
            assert!(
                hook.calls()
                    .iter()
                    .any(|call| call.starts_with("park") && call.ends_with(&ring_name)),
                "the reconcile asks the store for the ring: {:?}",
                hook.calls()
            );
            let session = registry.sessions.lock().unwrap()[id].clone();
            assert!(session.is_fdstore_parked());
            assert!(!session.has_ring_file());
            assert!(!session.output.lock().unwrap().ring.is_mirrored());
            let entry = registry.fdstore_manifest_sessions("t").pop().unwrap();
            assert_eq!(entry.ring_fd_name, None);
            assert_eq!(entry.replay, b"restored", "the session keeps its tail");
        }

        // A program still on the alternate screen at a crash is restored there
        // with its modes: output published them to the ring file after the
        // last manifest rewrite, which saw a plain shell.
        #[test]
        fn a_crash_restore_keeps_a_program_still_on_the_alternate_screen() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let id = "still-on-the-alternate-screen";
            let (session, _pair) = parked_session_without_a_child(&registry, id);
            session.record_output(b"$ htop\r\n");
            store.changed();
            session.record_output(b"\x1b[?1049h\x1b[?1006;1000hhtop's screen");
            assert_eq!(registry.detach_parked_sessions(), 1);
            drop(session);

            let next = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let report = next.restore_fdstore_sessions(store.imports());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let after = next.attach(id, Some(0)).unwrap();
            assert!(after.alt_screen, "htop is still on the alternate screen");
            assert!(after.replay.is_empty());
            assert_eq!(
                String::from_utf8_lossy(&after.mode_reassert),
                "\x1b[?1000h\x1b[?1006h"
            );
        }

        // A restore that ends where its previous process did carries on the
        // sequence that process's last read began, so the first read after
        // it finishes the switch and the mode reset in that sequence.
        #[test]
        fn an_exact_restore_finishes_the_sequence_its_last_read_began() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(64, 8, 600)));
            store.serve(&registry);
            let id = "restored-inside-a-sequence";
            let (session, _pair) = parked_session_without_a_child(&registry, id);
            session.record_output(b"\x1b[?1049h\x1b[?1000htui\x1b[?1000;10");
            store.changed();
            assert_eq!(registry.detach_parked_sessions(), 1);
            drop(session);

            let next = Arc::new(Registry::new(test_config(64, 8, 600)));
            let report = next.restore_fdstore_sessions(store.imports());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let viewer = next.attach(id, None).unwrap();
            assert!(
                viewer.alt_screen,
                "fixture: restored on the alternate screen"
            );
            let cursor = viewer.seq;
            assert!(next.inject_output(id, b"49l"));
            assert!(next.inject_output(id, &[b'n'; 64]));
            let recovered = viewer.replay_from(cursor);
            assert!(
                recovered.missed_bytes > 0,
                "fixture: the ring moved past the read that ends the sequence"
            );
            assert!(
                !recovered.alt_screen,
                "the first read after the restore ends the switch to the normal screen"
            );
            assert_eq!(
                recovered.replay_screen,
                Some(TerminalScreen::Normal),
                "the read after it starts on the normal screen"
            );
            assert_eq!(
                String::from_utf8_lossy(&next.attach(id, Some(0)).unwrap().mode_reassert),
                "",
                "the same read ends the mouse mode"
            );
        }

        // A restore carries on an open sequence of any length: here a switch
        // of 24 parameters whose last read left 120 bytes of it open.
        #[test]
        fn an_exact_restore_finishes_a_long_sequence_its_last_read_began() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(1024, 8, 600)));
            store.serve(&registry);
            let id = "restored-inside-a-long-sequence";
            let (session, _pair) = parked_session_without_a_child(&registry, id);
            session.record_output(b"\x1b[?1049h\x1b[?1000htui");
            session.record_output(&a_long_switch_begun());
            store.changed();
            assert_eq!(registry.detach_parked_sessions(), 1);
            drop(session);

            let next = Arc::new(Registry::new(test_config(1024, 8, 600)));
            let report = next.restore_fdstore_sessions(store.imports());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            assert!(
                next.attach(id, None).unwrap().alt_screen,
                "fixture: restored on the alternate screen"
            );
            assert!(next.inject_output(id, b"49l"));
            let attached = next.attach(id, Some(0)).unwrap();
            assert_eq!(
                (
                    attached.alt_screen,
                    String::from_utf8_lossy(&attached.mode_reassert).into_owned()
                ),
                (false, String::new()),
                "(alternate screen, mode reassert): the first read after the restore ends the \
                 switch and the mouse mode"
            );
        }

        // A restore that may end behind its previous process cannot tell
        // what followed the sequence its tail leaves open, so it carries
        // none: the first read after it starts no sequence there.
        #[test]
        fn a_restore_behind_its_previous_process_carries_no_open_sequence() {
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            let id = "behind-inside-a-sequence";
            let (import, _pair) = ringless_import(id, 5, b"$ \x1b[?10");
            let report = registry.restore_fdstore_sessions(vec![import]);
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            assert!(registry.inject_output(id, b"49h"));
            assert!(
                !registry.attach(id, None).unwrap().alt_screen,
                "the read after the gap is text, not the rest of a switch"
            );
        }

        // A restore that may end behind the previous process leaves that
        // mark on the ring file until a manifest carrying its new generation
        // is committed. Process A's mirror write fails at E1 and A goes on
        // to E2; B restores from the stopped file and dies before its first
        // manifest commit; C restores from A's manifest and the same file.
        // A's client, whose cursor is past E1, must still get the whole ring
        // and a notice from C, not a replay shifted into C's numbering.
        #[test]
        fn a_restore_that_dies_before_its_commit_leaves_the_file_marked_stopped() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let id = "stopped-then-restored-twice";
            let (session, _pair) = parked_session_without_a_child(&registry, id);
            let early = numbered_lines(1000);
            session.record_output(&early);
            session
                .output
                .lock()
                .unwrap()
                .ring
                .fail_one_mirror_write_after(0);
            session.record_output(&b"lost ".repeat(120));
            let attached = registry.attach(id, Some(0)).unwrap();
            let (cursor, generation) = (attached.seq, attached.generation);
            drop(attached);
            assert_eq!(registry.detach_parked_sessions(), 1);
            drop(session);

            // B commits no manifest: no parker, no activation.
            let b = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let report = b.restore_fdstore_sessions(store.imports_keeping());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            drop(b);

            let c = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let report = c.restore_fdstore_sessions(store.imports());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let late = b"after the second restart\n".repeat(60);
            assert!(c.inject_output(id, &late));
            let resumed = c
                .get_or_create_for_ws(
                    Some(id),
                    Some(cursor),
                    opts(Some("w1"), None),
                    TerminalPlacement::default(),
                    Some(generation),
                    None,
                )
                .unwrap();
            let mut ring = early.clone();
            ring.extend_from_slice(&late);
            assert!(
                resumed.missed_bytes > 0 && resumed.replay.concat() == ring,
                "A's client, resuming at {cursor} under generation {generation}, is replayed {} \
                 bytes with {} missed; want the whole {}-byte ring and a notice",
                resumed.replay.concat().len(),
                resumed.missed_bytes,
                ring.len()
            );
            assert_eq!(resumed.missed_bytes, 600);
        }

        // A lossy restore keeps its ring file's stop mark through output that
        // changes the terminal state, which rewrites the header's state
        // region beside the window.
        #[test]
        fn a_lossy_restore_keeps_the_mark_through_a_state_change() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let id = "stopped-then-mouse-mode";
            let (session, _pair) = parked_session_without_a_child(&registry, id);
            session.record_output(&numbered_lines(1000));
            session
                .output
                .lock()
                .unwrap()
                .ring
                .fail_one_mirror_write_after(0);
            session.record_output(&b"lost ".repeat(120));
            let attached = registry.attach(id, Some(0)).unwrap();
            let (cursor, generation) = (attached.seq, attached.generation);
            drop(attached);
            assert_eq!(registry.detach_parked_sessions(), 1);
            drop(session);

            let b = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let report = b.restore_fdstore_sessions(store.imports_keeping());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            assert!(b.inject_output(id, b"\x1b[?1000h"));
            drop(b);

            let c = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let report = c.restore_fdstore_sessions(store.imports());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let resumed = c
                .get_or_create_for_ws(
                    Some(id),
                    Some(cursor),
                    opts(Some("w1"), None),
                    TerminalPlacement::default(),
                    Some(generation),
                    None,
                )
                .unwrap();
            assert_ne!(
                resumed.generation, generation,
                "the restore after a state change read the file as exact"
            );
            assert_eq!(resumed.missed_bytes, 1600 - 1008);
        }

        // The mark a lossy restore keeps comes off once a manifest carrying
        // the generation it minted is committed: the restore after the next
        // crash reads the file as exact, and a client of the lossy restore
        // resumes under the generation it holds, with nothing missed.
        #[test]
        fn a_committed_manifest_takes_a_lossy_restores_mark_off() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let id = "stopped-then-committed";
            let (session, _pair) = parked_session_without_a_child(&registry, id);
            session.record_output(&numbered_lines(1000));
            session
                .output
                .lock()
                .unwrap()
                .ring
                .fail_one_mirror_write_after(0);
            session.record_output(&b"lost ".repeat(120));
            assert_eq!(registry.detach_parked_sessions(), 1);
            drop(session);

            let lossy = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&lossy);
            let report = lossy.restore_fdstore_sessions(store.imports_keeping());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            assert!(lossy.inject_output(id, b"served after the lossy restore\n"));
            let attached = lossy.attach(id, Some(0)).unwrap();
            let (cursor, generation) = (attached.seq, attached.generation);
            drop(attached);
            // Activation's commit, then output, then the crash.
            store.publish();
            let late = b"after the commit\n".repeat(10);
            assert!(lossy.inject_output(id, &late));
            assert_eq!(lossy.detach_parked_sessions(), 1);

            let next = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let report = next.restore_fdstore_sessions(store.imports());
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let resumed = next
                .get_or_create_for_ws(
                    Some(id),
                    Some(cursor),
                    opts(Some("w1"), None),
                    TerminalPlacement::default(),
                    Some(generation),
                    None,
                )
                .unwrap();
            assert_eq!(
                resumed.generation, generation,
                "the restore after the commit is lossy again, so the committed generation's clients lose their cursor"
            );
            assert_eq!(resumed.missed_bytes, 0);
            assert_eq!(resumed.replay.concat(), late);
        }

        // A restored session that gives up its ring file reports the file's
        // store name for removal. The store still holds it and activation
        // parks a new ring under the same name, so without the removal the
        // store would hold two fds under one name and a next boot could take
        // the broken one.
        #[test]
        fn a_restore_that_gives_up_its_ring_file_reports_it_for_removal() {
            use std::os::fd::AsRawFd;
            let registry = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            // A ring file that ends behind the manifest, so the restore resets
            // it, over a read-only fd, so the reset fails.
            let mut file = RingFile::create(LIVE_RING_BYTES).unwrap();
            file.append(0, b"behind the manifest").unwrap();
            let read_only =
                std::fs::File::open(format!("/proc/self/fd/{}", file.shared_file().as_raw_fd()))
                    .unwrap();
            let (mut reset_fails, _reset_pair) =
                ringless_import("reset-fails", 1, &numbered_lines(1000));
            reset_fails.ring_fd = Some(read_only.into());
            // A file too short to hold a ring.
            let (mut adopt_fails, _adopt_pair) = ringless_import("adopt-fails", 1, b"restored");
            adopt_fails.ring_fd = Some(tempfile::tempfile().unwrap().into());

            let report = registry.restore_fdstore_sessions(vec![reset_fails, adopt_fails]);
            assert_eq!(report.restored, 2, "skipped: {:?}", report.skipped);
            let mut abandoned = report.abandoned_ring_fds.clone();
            abandoned.sort();
            assert_eq!(
                abandoned,
                vec![
                    fdstore_ring_fd_name("adopt-fails", None),
                    fdstore_ring_fd_name("reset-fails", None),
                ],
                "the ring files the restore gave up on are not reported for removal"
            );
        }

        // A push publishes its bytes and the state they leave in one write,
        // so a process killed at any write of it leaves a ring file whose
        // state is the one its bytes leave. A stale alternate-screen flag
        // beside bytes that left the alternate screen would make a fresh
        // attach after the crash replay nothing.
        #[test]
        fn a_kill_at_any_write_of_a_push_leaves_the_state_beside_its_bytes() {
            let vim = b"$ vim notes\r\n\x1b[?1049hvim's screen";
            for writes in 0..4 {
                let store = StoreSim::default();
                let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
                store.serve(&registry);
                let id = format!("killed-after-{writes}-writes");
                let (session, _pair) = parked_session_without_a_child(&registry, &id);
                session.record_output(vim);
                session
                    .output
                    .lock()
                    .unwrap()
                    .ring
                    .kill_mirror_after(writes);
                session.record_output(b"\x1b[?1049l$ make\r\n");

                let (file, end) = store.stored_ring(&fdstore_ring_fd_name(&id, None));
                let alt_screen = file.terminal_state().expect("a state").alt_screen;
                let holds_the_exit = end > vim.len() as u64;
                assert_eq!(
                    alt_screen, !holds_the_exit,
                    "killed after {writes} writes of the push: the file ends at {end} with \
                     alt_screen {alt_screen}"
                );
            }
        }

        // A full reset changes the screen and the modes like a switch and a
        // mode reset do, so the push that holds it, or the one that finishes
        // it, writes the state it leaves. A file left with the program's
        // alternate screen and mouse tracking would bring both back to a
        // view after a restore.
        #[test]
        fn a_full_reset_leaves_its_state_in_the_ring_file() {
            let reads: [&[&[u8]]; 2] = [&[b"\x1bc$ "], &[b"\x1b", b"c$ "]];
            for (n, reads) in reads.into_iter().enumerate() {
                let store = StoreSim::default();
                let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
                store.serve(&registry);
                let id = format!("reset-{n}");
                let (session, _pair) = parked_session_without_a_child(&registry, &id);
                session.record_output(b"$ vim notes\r\n\x1b[?1049h\x1b[?1000hvim's screen");
                let ring = fdstore_ring_fd_name(&id, None);
                assert_eq!(
                    store.stored_ring(&ring).0.terminal_state(),
                    Some(TerminalState {
                        alt_screen: true,
                        private_modes: [1000].into(),
                    }),
                    "fixture: the file holds the program's screen and mouse mode"
                );
                for read in reads {
                    session.record_output(read);
                }
                assert_eq!(
                    store.stored_ring(&ring).0.terminal_state(),
                    Some(TerminalState {
                        alt_screen: false,
                        private_modes: BTreeSet::new(),
                    }),
                    "RIS in the reads {:?} leaves the normal screen and no mode on",
                    reads
                        .iter()
                        .map(|read| String::from_utf8_lossy(read))
                        .collect::<Vec<_>>()
                );
            }
        }

        // A read that sets or resets a tracked mode and selects no screen
        // writes the state it leaves too, as a shell's bracketed paste at each
        // prompt does. A file left naming the set before it would bring back
        // after a restore a mode the program turned off, or lose one it turned
        // on.
        #[test]
        fn a_mode_change_alone_leaves_its_state_in_the_ring_file() {
            let store = StoreSim::default();
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            store.serve(&registry);
            let id = "bracketed-paste";
            let (session, _pair) = parked_session_without_a_child(&registry, id);
            let ring = fdstore_ring_fd_name(id, None);
            let reads: [(&[u8], BTreeSet<u16>); 2] = [
                (b"\x1b[?2004h", [BRACKETED_PASTE_MODE].into()),
                (b"\x1b[?2004l", BTreeSet::new()),
            ];
            for (read, modes) in reads {
                session.record_output(read);
                assert_eq!(
                    store.stored_ring(&ring).0.terminal_state(),
                    Some(TerminalState {
                        alt_screen: false,
                        private_modes: modes,
                    }),
                    "the file names the modes the read {:?} leaves on",
                    String::from_utf8_lossy(read)
                );
            }
        }

        // A generation minted for a restore that may end behind the previous
        // process is never minted again by another process. B restores a
        // session with no ring file from a crash manifest, serves a client,
        // and dies with no manifest written; C restores from the same
        // manifest. B's client, whose cursor is in B's numbering, must not
        // be taken for one of C's.
        #[test]
        fn two_restores_of_one_crash_manifest_mint_different_generations() {
            let id = "restored-twice-from-a-crash";
            let restored = numbered_lines(1000);
            let b = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let (import, _b_pair) = ringless_import(id, 5, &restored);
            let report = b.restore_fdstore_sessions(vec![import]);
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            assert!(b.inject_output(id, &b"served by b\n".repeat(25)));
            let attached = b.attach(id, Some(0)).unwrap();
            let (cursor, generation) = (attached.seq, attached.generation);
            drop(attached);
            drop(b);

            let c = Registry::new(test_config(LIVE_RING_BYTES, 8, 600));
            let (import, _c_pair) = ringless_import(id, 5, &restored);
            let report = c.restore_fdstore_sessions(vec![import]);
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let late = b"after the second restart\n".repeat(60);
            assert!(c.inject_output(id, &late));
            let resumed = c
                .get_or_create_for_ws(
                    Some(id),
                    Some(cursor),
                    opts(Some("w1"), None),
                    TerminalPlacement::default(),
                    Some(generation),
                    None,
                )
                .unwrap();
            assert_ne!(
                resumed.generation,
                generation,
                "C minted generation {generation}, which B's client holds, so its cursor {cursor} \
                 in B's numbering is honoured in C's: {} bytes replayed, {} missed",
                resumed.replay.concat().len(),
                resumed.missed_bytes
            );
            let mut ring = restored.clone();
            ring.extend_from_slice(&late);
            assert!(
                resumed.replay.concat() == ring,
                "B's client gets the whole ring"
            );
        }

        // A restore from a manifest that is not the seal's final write may end
        // behind the previous process, so a client cursor from that process
        // past the restored `seq` names bytes this process never had. That
        // client gets the whole ring and a missed count for its notice, never
        // an empty or shifted replay, even once new output moves the end past
        // its cursor. A client of this process resumes as usual, and a cursor
        // past the end gets the whole ring from any session.
        #[test]
        fn a_cursor_the_restore_cannot_honour_gets_the_whole_ring_and_a_notice() {
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            let id = "cursor-past-the-restore";
            let restored = numbered_lines(1000);
            let (import, _pair) = ringless_import(id, 5, &restored);
            let report = registry.restore_fdstore_sessions(vec![import]);
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let resume = |since: u64, generation: u64| {
                registry
                    .get_or_create_for_ws(
                        Some(id),
                        Some(since),
                        opts(Some("w1"), None),
                        TerminalPlacement::default(),
                        Some(generation),
                        None,
                    )
                    .unwrap()
            };

            // The previous process's client had read 500 bytes past it.
            let ahead = resume(1500, 5);
            assert!(
                ahead.replay.concat() == restored,
                "a cursor ahead of the restored seq replays {} bytes, want the whole ring",
                ahead.replay.concat().len()
            );
            assert_eq!(
                ahead.missed_bytes, 500,
                "the notice counts the bytes past the restore"
            );
            assert!(
                ahead.replaces_view,
                "the whole-ring answer replaces the previous process's kept view"
            );
            drop(ahead);

            let late = b"late output that moves the end past the old cursor\n".repeat(20);
            assert!(registry.inject_output(id, &late));
            let mut ring = restored.clone();
            ring.extend_from_slice(&late);
            let inside = resume(1500, 5);
            assert!(
                inside.replay.concat() == ring,
                "an old cursor inside this process's numbering replays {} bytes, want the whole ring",
                inside.replay.concat().len()
            );
            assert_eq!(inside.missed_bytes, 500);
            drop(inside);

            let first = registry.attach(id, Some(0)).unwrap();
            let (cursor, generation) = (first.seq, first.generation);
            drop(first);
            assert!(registry.inject_output(id, b"after the reconnect\n"));
            let resumed = resume(cursor, generation);
            assert_eq!(resumed.replay.concat(), b"after the reconnect\n");
            assert_eq!(resumed.missed_bytes, 0);
            let end = resumed.seq;
            drop(resumed);

            let past = registry.attach(id, Some(end + 10)).unwrap();
            assert_eq!(past.replay.concat().len() as u64, end);
            assert_eq!(
                past.missed_bytes, 10,
                "a cursor past the end gets the whole ring"
            );
        }

        // A client past the restore parsed bytes this process never had,
        // which can hold a mode reset missing from its reconstructed view,
        // so it gets the suffix a live recovery gets. At or before the
        // restore, and with no cursor, nothing it parsed is missing.
        #[test]
        fn a_lossy_restore_client_gets_the_recovery_suffix_only_past_the_restore() {
            const SUFFIX: &[u8] = b"\x18\x1b7\x1b[?1049;1047;47l\x1b[?1l\x1b[?9l\x1b[?1000l\x1b[?1001l\x1b[?1002l\x1b[?1003l\x1b[?1004l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l\x1b[?2004h";
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            let id = "lossy-restore-prelude";
            let restored = numbered_lines(1000);
            let (import, _pair) = ringless_import(id, 5, &restored);
            let report = registry.restore_fdstore_sessions(vec![import]);
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            assert!(registry.inject_output(id, b"\x1b[?2004h"));
            let resume = |since: Option<u64>| {
                registry
                    .get_or_create_for_ws(
                        Some(id),
                        since,
                        opts(Some("w1"), None),
                        TerminalPlacement::default(),
                        Some(5),
                        None,
                    )
                    .unwrap()
            };

            let ahead = resume(Some(1500));
            assert_eq!(
                ahead.missed_bytes, 500,
                "fixture: a cursor past the restore"
            );
            assert_eq!(
                String::from_utf8_lossy(&ahead.mode_reassert),
                String::from_utf8_lossy(SUFFIX),
                "a cursor past the restore gets the recovery suffix"
            );
            assert_eq!(
                ahead.replay_screen,
                Some(TerminalScreen::Normal),
                "a cursor past the restore names the screen the restored bytes, which switch \
                 none, leave"
            );
            assert!(ahead.replaces_view);
            drop(ahead);

            let behind = resume(Some(800));
            assert_eq!(
                behind.missed_bytes, 0,
                "fixture: a cursor the restore honours"
            );
            assert_eq!(
                String::from_utf8_lossy(&behind.mode_reassert),
                "\x1b[?2004h",
                "a cursor the restore honours gets the enables-only prelude"
            );
            assert_eq!(
                behind.replay_screen, None,
                "a cursor the restore honours names no screen"
            );
            assert!(behind.replaces_view);
            drop(behind);

            let bare = resume(None);
            assert_eq!(bare.missed_bytes, 0);
            assert_eq!(
                String::from_utf8_lossy(&bare.mode_reassert),
                "\x1b[?2004h",
                "the lossy-restore generation with no cursor gets the enables-only prelude"
            );
            assert!(
                !bare.replaces_view,
                "the lossy-restore generation with no cursor is not an earlier life's"
            );
            assert_eq!(bare.replay_screen, None, "no cursor names no screen");
        }

        // A lossy restore whose bytes switch screens cannot tell which screen
        // they start on, so a client past the restore gets the recovery
        // suffix and no replay screen.
        #[test]
        fn a_lossy_restore_client_past_a_ring_that_switches_screens_gets_no_replay_screen() {
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            let id = "lossy-restore-switches";
            let restored = [
                numbered_lines(400),
                b"\x1b[?1049htui\x1b[?1049l".to_vec(),
                numbered_lines(400),
            ]
            .concat();
            let (import, _pair) = ringless_import(id, 5, &restored);
            let report = registry.restore_fdstore_sessions(vec![import]);
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let ahead = registry
                .get_or_create_for_ws(
                    Some(id),
                    Some(restored.len() as u64 + 500),
                    opts(Some("w1"), None),
                    TerminalPlacement::default(),
                    Some(5),
                    None,
                )
                .unwrap();
            assert_eq!(
                ahead.missed_bytes, 500,
                "fixture: a cursor past the restore"
            );
            assert!(
                ahead.mode_reassert.starts_with(b"\x18\x1b7"),
                "fixture: it gets the recovery suffix"
            );
            assert_eq!(ahead.replay_screen, None);
        }

        // A restore whose manifest kept no bytes starts its ring empty on the
        // screen the manifest names. On the alternate screen only a live
        // recovery reconciles, and this one's cursor stands for any the empty
        // ring cannot place.
        #[test]
        fn a_lossy_recovery_on_an_empty_restored_ring_names_the_screen_it_was_restored_on() {
            let registry = Arc::new(Registry::new(test_config(LIVE_RING_BYTES, 8, 600)));
            let id = "empty-ring-on-the-alternate-screen";
            let (mut import, _pair) = ringless_import(id, 5, b"");
            import.meta.seq = 600;
            import.meta.alt_screen = true;
            let report = registry.restore_fdstore_sessions(vec![import]);
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            let viewer = registry.attach(id, None).unwrap();
            assert!(
                viewer.alt_screen && viewer.replay.is_empty(),
                "fixture: an empty ring on the alternate screen"
            );
            let recovered = viewer.replay_from(viewer.seq + 5);
            assert!(
                recovered.missed_bytes > 0 && recovered.replay.is_empty(),
                "fixture: a cursor past the empty ring"
            );
            assert_eq!(
                recovered.replay_screen,
                Some(TerminalScreen::Alternate),
                "an empty ring starts on the screen the session is on"
            );
        }
    }
}
