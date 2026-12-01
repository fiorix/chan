//! Interactive PTY-backed terminal sessions and terminal control APIs.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chan_shell::{PaneSide, ResolvedSubmit, SubmitAgent};
use portable_pty::PtySize;
use serde::{Deserialize, Serialize};

use crate::error::err;
use crate::extract::{Json, Path as AxumPath, Query, Rejection};
use crate::routes::run_blocking;
use crate::signal::now_unix_secs;
use crate::state::AppState;
use crate::terminal_sessions::{
    AttachHandle, CloseReason, CreateError, CreateOptions, OutputFlow, ProgramReading,
    ProgramStatusSnapshot, QueuedMessagePreview, RestartOverrides, SessionEvent, SessionLifecycle,
    TerminalExit, TerminalPlacement, TerminalScreen, TmuxAnswer, TmuxConsentSnapshot, TmuxPaneRef,
    TmuxRequest, ALT_SCREEN_ATTACH_PRELUDE, DEFAULT_TERMINAL_GROUP, NO_PROGRESS_LIMIT,
};

#[path = "terminal_socket.rs"]
mod terminal_socket;
use terminal_socket::TerminalSocket;

const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;
const MAX_COLS: u16 = 500;
const MAX_ROWS: u16 = 200;

/// RIS (ESC c), a full reset ahead of a session frame when the kept view
/// must be replaced: a live restart, another echoed life, or a lossy
/// predecessor's whole-ring answer. The attach handle marks the latter
/// two with [`AttachHandle::replaces_view`], even for zero missed bytes.
/// A lossy predecessor with an empty ring or skipped alternate-screen
/// replay gets none. This reset is outside seq, replay_bytes and ack
/// progress; fresh dials without a generation receive no additional reset.
const RESET_TERMINAL: &[u8] = b"\x1bc";

#[derive(Debug, Default, Deserialize)]
pub struct TerminalQuery {
    h: Option<String>,
    session: Option<String>,
    since: Option<u64>,
    /// `1` when this client reports what it has parsed with `ack` frames. A
    /// server without this key ignores it and advertises no `ack_window`, so
    /// the client then sends none. A string, so that a later value is an
    /// unknown version here and not a refused dial.
    ack: Option<String>,
    cols: Option<u16>,
    rows: Option<u16>,
    /// A hidden view's candidate may size only a PTY no client has sized yet.
    #[serde(default)]
    size_if_unset: bool,
    tab_name: Option<String>,
    tab_group: Option<String>,
    window_id: Option<String>,
    /// The SPA layout coordinates of the attaching view, threaded onto the live
    /// session so `cs terminal list` can trace it to its window -> pane -> tab.
    pane_id: Option<String>,
    side: Option<PaneSide>,
    tab_id: Option<String>,
    /// The session incarnation epoch the client counted its `since` cursor
    /// in. Absent, `since` is honored as sent; present, `since` is honored
    /// only while this matches the live session's generation (a restart
    /// bumps it), and a stale generation replays the ring. On the alternate
    /// screen, only a non-zero cursor of the live generation replays its
    /// delta; any other dial, a stale generation's included, replays nothing.
    generation: Option<u64>,
    mcp_env: Option<TerminalMcpEnv>,
    cwd: Option<String>,
    /// Application marker for the shared standalone tenant: `app=files`
    /// opts the spawn into capability-rooted `cwd` resolution. Absent
    /// keeps the plain Terminal behavior in both tenants.
    app: Option<crate::app_query::AppQuery>,
    command: Option<String>,
    /// JSON-encoded spawn environment map. This is an internal SPA transport;
    /// the public control-socket request carries the map as structured JSON.
    env: Option<String>,
    /// Id of the shell profile to spawn (`GET /api/terminal/shells`). Absent
    /// uses the configured default profile, then the built-in resolution.
    /// Fresh-spawn only, like `cwd` / `command` / `env`: a reattach adopts the
    /// live session's shell and cannot change it.
    profile: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateTerminalBody {
    name: String,
    command: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
    /// Broadcast group the new session joins (sets `$CHAN_TAB_GROUP` and
    /// the registry's per-session `tab_group`). Absent / "default" leaves
    /// it ungrouped. Used by the Team Work bootstrap so every team
    /// terminal joins the team's group.
    #[serde(default)]
    group: Option<String>,
    /// Owning window for the new session. Team-dialog terminals are
    /// created through this POST and only ATTACHED over `/ws` afterwards,
    /// and attach does not rebind `window_id`. Without binding it here the
    /// session keeps `window_id = None`, so `cs terminal survey` (which
    /// resolves its target by window) reports "no live terminal session
    /// matched". The Team Work orchestrator passes the dialog window's
    /// `sessionWindowId()` so the survey overlay lands in the right window.
    #[serde(default)]
    window_id: Option<String>,
    /// Shell profile for the new session. Absent uses the configured default.
    #[serde(default)]
    profile: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreateTerminalResponse {
    session: String,
    tab_label: String,
}

#[derive(Debug, Deserialize)]
pub struct RestartTerminalBody {
    name: Option<String>,
    /// Broadcast group for the respawned shell. Sets `$CHAN_TAB_GROUP`
    /// and the registry's per-session `tab_group`. Absent / "default"
    /// resolves to the default group.
    group: Option<String>,
    window_id: Option<String>,
    /// Optional command override. When supplied, the restarted PTY
    /// runs this command instead of the original spawn command.
    /// Used by the team-bootstrap orchestrator to flip the host's
    /// terminal into the lead's session (e.g. `bash` -> `claude`).
    command: Option<String>,
    /// Optional env override, validated as a spawn's env is: a key chan
    /// sets for itself is refused, except a `CHAN_TAB_NAME` that restates
    /// `name`. It is merged into the restart options' env before the new
    /// PTY spawns, an entry replacing a stored one with the same key.
    #[serde(default)]
    env: Option<std::collections::BTreeMap<String, String>>,
    /// Switch the tab to a different shell profile. Absent restarts on the
    /// profile the session was spawned with -- restart means "same shell
    /// again", so a change is explicit, exactly like `command` and `env`.
    #[serde(default)]
    profile: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum TerminalMcpEnv {
    #[default]
    On,
    Off,
}

impl TerminalMcpEnv {
    fn enabled(self) -> bool {
        matches!(self, Self::On)
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum ClientFrame {
    #[serde(rename = "input")]
    Input {
        data: String,
        #[serde(default)]
        binary: bool,
    },
    /// Cross-window broadcast input. Fans `data` to same-group sessions in
    /// OTHER windows (the shared terminal registry spans every standalone
    /// terminal window). The source PTY and the same-window broadcast members
    /// are covered by the normal `Input` frame plus the SPA's client-side fan;
    /// this reaches the members one window's SPA cannot see.
    #[serde(rename = "broadcast-input")]
    BroadcastInput {
        data: String,
        #[serde(default)]
        binary: bool,
    },
    #[serde(rename = "resize")]
    Resize { cols: u16, rows: u16 },
    #[serde(rename = "cwd")]
    Cwd,
    #[serde(rename = "focus")]
    Focus { focused: bool },
    /// Sync this session's broadcast toggle to the server. The SPA sends
    /// it on toggle and on (re)connect, so the server can (1) gate the
    /// cross-window input fan on the receiver's own toggle and (2) surface
    /// the state in the cross-window roster other windows read.
    #[serde(rename = "set-broadcast")]
    SetBroadcast { on: bool },
    /// Refresh layout coordinates when a mounted terminal tab moves without
    /// reconnecting its PTY WebSocket.
    #[serde(rename = "placement")]
    Placement {
        #[serde(default)]
        pane_id: Option<String>,
        #[serde(default)]
        side: Option<PaneSide>,
        #[serde(default)]
        tab_id: Option<String>,
    },
    /// Atomically propose a new live name/group pair. The registry settles the
    /// final unique name and replies on this socket with the complete pair.
    #[serde(rename = "rename")]
    Rename {
        name: String,
        #[serde(default)]
        group: Option<String>,
    },
    #[serde(rename = "close")]
    Close,
    /// Rich Prompt bubble submit. Unlike `Input` (raw keystrokes
    /// straight to the PTY), this ENQUEUES `data` onto this session's write
    /// queue -- the SAME FIFO the control socket's `cs terminal write` feeds
    /// -- so bubble prompts and CLI pokes serialize through one drain and
    /// submit one after another when the agent is idle. The server resolves
    /// the submit template for `agent` (agy / claude / codex / gemini /
    /// kimi / muse / opencode)
    /// and the queue applies it at drain time; `agent` is optional and
    /// DEFAULTS to claude when the SPA does not know the terminal's launch
    /// command. A Rich Prompt is always its own agent turn: it is a boundary
    /// the notification batcher never crosses.
    #[serde(rename = "prompt")]
    Prompt {
        data: String,
        #[serde(default)]
        agent: Option<String>,
        /// Client-generated message id. When present the server acks the
        /// enqueue (`prompt-ack`) and emits `prompt-delivered` when the
        /// message leaves the queue for the PTY, so the Rich Prompt can keep
        /// the text visible until the agent consumes it. Absent = legacy
        /// fire-and-forget (the team orchestrator's lead-identity prompt
        /// stays untagged).
        #[serde(default)]
        id: Option<String>,
    },
    /// Subscribe to queue previews only while the terminal Details panel is visible.
    #[serde(rename = "queue-details")]
    QueueDetails { enabled: bool },
    /// Recall a still-queued Rich Prompt message by its `prompt_id` (the `id`
    /// from a `prompt` frame). Removes every queued entry of that message
    /// before it reaches the PTY; the server replies `prompt-cancelled`
    /// (removed=true) so the SPA can pop the draft back to the editor without
    /// double-delivery, or (removed=false) when it had already drained.
    #[serde(rename = "cancel-prompt")]
    CancelPrompt { id: String },
    /// The cumulative raw output position this client has parsed into its
    /// terminal, for a socket whose `session` frame advertised `ack_window`.
    /// A position from another generation describes a previous PTY life and
    /// is ignored.
    #[serde(rename = "ack")]
    Ack { generation: u64, seq: u64 },
    /// `{ "type": "ping" }` -- the terminal heartbeat, same vocabulary as the
    /// watcher socket's (`routes/ws.rs`). Answered with [`ServerFrame::Pong`]
    /// on this socket so a live-but-quiet tab keeps a frame flowing in each
    /// direction below the gateway bridge's idle cut. Never touches the PTY
    /// input path or the prompt queue.
    #[serde(rename = "ping")]
    Ping,
    /// The answer to the session's open tmux control-mode question (the
    /// `tmux_consent` of the `session` frame and the `tmux-consent` frames).
    /// Any attached client may answer; the first answer wins and one with no
    /// question standing changes nothing.
    #[serde(rename = "tmux-answer")]
    TmuxAnswer { answer: TmuxAnswer },
    /// A request of the tmux connection the session belongs to, from a
    /// tmux window of it: `{"type":"tmux-request","request":"new-window"}`,
    /// `"split"`, `"focus"`, `"window-size"`, `"resize-pane"`, `"open-window"` with
    /// `window`, `"detach"` or `"end"`. One with no connection changes
    /// nothing.
    #[serde(rename = "tmux-request")]
    TmuxRequest {
        #[serde(flatten)]
        request: TmuxRequest,
    },
}

/// Returns `None` for non-input or refused frames; its sole caller passes only input frames.
fn client_input_bytes(frame: &ClientFrame) -> Option<Cow<'_, [u8]>> {
    let (data, binary) = match frame {
        ClientFrame::Input { data, binary } => (data, *binary),
        ClientFrame::BroadcastInput { data, binary } => (data, *binary),
        _ => return None,
    };
    if !binary {
        return Some(Cow::Borrowed(data.as_bytes()));
    }
    let bytes = data
        .chars()
        .map(|character| u8::try_from(u32::from(character)).ok())
        .collect::<Option<Vec<_>>>()?;
    Some(Cow::Owned(bytes))
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(tag = "pty")]
enum SessionPty {
    #[serde(rename = "conpty")]
    Conpty {
        #[serde(skip_serializing_if = "Option::is_none")]
        windows_build_number: Option<NonZeroU32>,
    },
}

fn conpty_pty(build: Option<&str>) -> SessionPty {
    SessionPty::Conpty {
        windows_build_number: build.and_then(|build| build.parse().ok()),
    }
}

fn host_pty() -> Option<SessionPty> {
    static PTY: std::sync::LazyLock<Option<SessionPty>> = std::sync::LazyLock::new(|| {
        // On Windows sysinfo reads CurrentBuildNumber. Cache it because the
        // operating-system build is stable for this process.
        cfg!(windows).then(|| conpty_pty(sysinfo::System::kernel_version().as_deref()))
    });
    *PTY
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum ServerFrame {
    #[serde(rename = "session")]
    Session {
        id: String,
        /// The server's native PTY kind, independent of the viewing platform.
        /// A tmux pane has no native PTY of its own.
        #[serde(flatten)]
        pty: Option<SessionPty>,
        /// Server-authoritative live metadata and immutable spawn provenance.
        /// Optional names preserve honest unknowns from legacy fd-store data;
        /// these name and group fields are always present on the wire.
        name: Option<String>,
        group: String,
        spawn_name: Option<String>,
        spawn_group: Option<String>,
        seq: u64,
        /// This session incarnation's epoch. A restart reuses the id but bumps
        /// this and resets `seq`, so a client that redials echoes it with its
        /// `since` cursor, and a stale generation's cursor replays the ring,
        /// except on the alternate screen, where it replays nothing.
        generation: u64,
        missed_bytes: u64,
        /// Ring bytes sent immediately after this frame, excluding the
        /// alternate-screen prelude and private-mode reassert.
        replay_bytes: usize,
        /// `"normal"` or `"alternate"`: the screen the program had at the
        /// replay's first byte, present only on an attach that reconciles
        /// after missed bytes, a redial and a live recovery alike. The
        /// missed span can hold the program's switch away from the screen
        /// the client still shows, so a client that shows the other screen
        /// switches before writing the replay from its first byte; the
        /// server sends no switch. Absent where the ring cannot tell.
        #[serde(skip_serializing_if = "Option::is_none")]
        replay_screen: Option<TerminalScreen>,
        /// The most output this socket leaves unacknowledged, present only
        /// when the client dialed with `ack=1`. Its presence is what allows
        /// the client to send `ack` frames.
        #[serde(skip_serializing_if = "Option::is_none")]
        ack_window: Option<u64>,
        bytes_since_focus: u64,
        /// MESSAGE depth of the shared write queue at attach time (a gemini
        /// text+chord pair counts once), so every (re)attach re-syncs the
        /// SPA's queue badge.
        queue_depth: usize,
        /// The `prompt_id`s of Rich Prompt messages still in this session's
        /// write queue, in FIFO order (one per message; `cs terminal write`
        /// pokes have no id and are skipped). Lets a reattaching SPA re-prove
        /// its restored pending message is still queued (and its position)
        /// instead of trusting the anonymous `queue_depth`. Always present
        /// (empty when nothing tagged is queued).
        queued_prompt_ids: Vec<String>,
        program: Box<ProgramReading>,
        program_status: Arc<ProgramStatusSnapshot>,
        /// The tmux control-mode consent state, with the question that
        /// stands, if any, so a client joining mid-question shows it.
        tmux_consent: Arc<TmuxConsentSnapshot>,
        /// Set when the session shows a tmux pane: the connection's number
        /// and tmux's pane id. A window holding such a tab is a tmux window,
        /// where Cmd+T asks tmux for a window and the close prompt offers
        /// Detach.
        #[serde(skip_serializing_if = "Option::is_none")]
        tmux_pane: Option<Box<TmuxPaneWire>>,
        /// Submit encoding derived from this PTY incarnation's stored spawn
        /// command and `CHAN_AGENT`. Omitted for shells and unknown commands.
        /// Recomputed for every attach prelude, including after restart.
        #[serde(skip_serializing_if = "Option::is_none")]
        submit_agent: Option<&'static str>,
    },
    #[serde(rename = "program")]
    Program {
        id: String,
        generation: u64,
        program: ProgramReading,
    },
    #[serde(rename = "program-status")]
    ProgramStatus {
        id: String,
        generation: u64,
        program_status: Arc<ProgramStatusSnapshot>,
    },
    /// The tmux consent state changed: a question opened, or the open one
    /// was answered or timed out.
    #[serde(rename = "tmux-consent")]
    TmuxConsent {
        id: String,
        generation: u64,
        tmux_consent: Arc<TmuxConsentSnapshot>,
    },
    #[serde(rename = "renamed")]
    Renamed { name: String, group: String },
    #[serde(rename = "rename_failed")]
    RenameFailed { message: String },
    #[serde(rename = "activity")]
    Activity { bytes_since_focus: u64 },
    #[serde(rename = "ready")]
    Ready {
        cols: u16,
        rows: u16,
        #[serde(skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cwd_rel: Option<String>,
    },
    #[serde(rename = "cwd")]
    Cwd {
        #[serde(skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cwd_rel: Option<String>,
    },
    #[serde(rename = "resize")]
    Resize { cols: u16, rows: u16 },
    /// The PTY's process ended. `code` is omitted when no honest exit status
    /// exists (`TerminalExit::Unknown`: a devserver-restart-restored shell is
    /// reparented, so its real status is unobtainable); the SPA then renders
    /// a codeless "process exited".
    #[serde(rename = "exit")]
    Exit {
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<u32>,
    },
    #[serde(rename = "closed")]
    Closed { reason: CloseReason },
    #[serde(rename = "error")]
    Error {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<&'static str>,
    },
    /// Ack for a tagged `prompt` frame, sent inline on the same socket.
    /// `queued` says whether the WHOLE message fit the queue
    /// (all-or-nothing); `depth` is the message depth after the push -- the
    /// message's 1-based position -- on accept, or the unchanged depth on
    /// reject.
    #[serde(rename = "prompt-ack")]
    PromptAck {
        id: String,
        queued: bool,
        depth: usize,
    },
    /// A tagged message's LAST write reached the PTY; `depth` is the
    /// remaining message depth. Broadcast to every attached socket --
    /// non-owners ignore the unknown id but still read the depth.
    #[serde(rename = "prompt-delivered")]
    PromptDelivered { id: String, depth: usize },
    /// Ack for a `cancel-prompt`, sent inline on the requesting socket.
    /// `removed: true` = the message was still queued and every write of `id`
    /// was dropped (a `queue` depth frame follows); `removed: false` = it had
    /// already drained to the PTY, so the SPA must NOT recall it (treat as
    /// delivered). Resolves the cancel-vs-drain race.
    #[serde(rename = "prompt-cancelled")]
    PromptCancelled { id: String, removed: bool },
    /// MESSAGE depth of the shared write queue changed (an enqueue on either
    /// path, or a message fully drained). Absolute count -- idempotent under
    /// duplicates, multi-window safe.
    #[serde(rename = "queue")]
    Queue { depth: usize },
    #[serde(rename = "queue-details")]
    QueueDetails { messages: Vec<QueuedMessagePreview> },
    /// Answer to the client `ping` heartbeat, echoed on the same socket.
    /// Wire shape `{"type":"pong"}`, identical to the watcher socket's
    /// `PONG_FRAME` and pinned by
    /// [`tests::pong_frame_is_the_pinned_wire_shape`]; the SPA terminal
    /// transport parses this exact object.
    #[serde(rename = "pong")]
    Pong,
}

pub async fn api_terminal_ws(
    State(state): State<Arc<AppState>>,
    Query(query): Query<TerminalQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let size = pty_size(query.cols, query.rows);
    let tab_name = query
        .tab_name
        .as_deref()
        .and_then(|name| normalize_label(name, MAX_NAME_CHARS));
    let tab_group = query.tab_group.as_deref().and_then(normalize_tab_group);
    let window_id = query
        .window_id
        .as_deref()
        .and_then(|id| normalize_label(id, MAX_ID_CHARS));
    let pane_id = query
        .pane_id
        .as_deref()
        .and_then(|id| normalize_label(id, MAX_ID_CHARS));
    let side = query.side;
    let tab_id = query
        .tab_id
        .as_deref()
        .and_then(|id| normalize_label(id, MAX_ID_CHARS));
    // MCP env is off by default. An explicit `?mcp_env=on|off` query
    // wins (the SPA can force a per-terminal choice); when absent we fall
    // back to the non-team server-config default, which itself defaults
    // off. Team spawns don't reach here -- they read the team config's
    // own `mcp_env` toggle in control_socket::spawn_team.
    let mcp_env = match query.mcp_env {
        Some(choice) => choice.enabled(),
        None => state
            .server_config
            .lock()
            .map(|c| c.terminal.mcp_env)
            .unwrap_or(false),
    };
    let SpawnOverrides {
        command,
        env,
        profile,
    } = match terminal_query_spawn_overrides(&query) {
        Ok(overrides) => overrides,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let cwd = if query.session.is_some() {
        None
    } else if let Ok(workspace) = state.try_workspace() {
        let cwd = query.cwd.clone();
        let result = run_blocking("terminal cwd", move || {
            resolve_terminal_cwd(&workspace, cwd.as_deref())
        })
        .await;
        match result {
            Ok(Ok(cwd)) => cwd,
            Ok(Err(message)) => return err(StatusCode::BAD_REQUEST, message),
            Err(failed) => return failed.into_response(),
        }
    } else if matches!(query.app, Some(crate::app_query::AppQuery::Files)) {
        match state.standalone_files.clone() {
            Some(files) => {
                // A spawn from the file browser or an editor tab lands in
                // the requested directory, resolved through the capability root
                // (a real, non-symlink directory only). An absent or
                // invalid cwd falls back to the canonical home because the
                // spawn gesture must always land somewhere sensible.
                let cwd = query.cwd.clone();
                let result = run_blocking("terminal cwd", move || {
                    resolve_standalone_files_cwd(&files.fs, cwd.as_deref())
                })
                .await;
                match result {
                    Ok(cwd) => Some(cwd),
                    Err(failed) => return failed.into_response(),
                }
            }
            // No Files state on this tenant: keep the plain drop-cwd
            // posture below.
            None => None,
        }
    } else {
        // Workspace-less tenant with no `?app=files` marker: no root to
        // resolve a relative cwd against, so new sessions open in the registry
        // default ($HOME). A spawn from the file browser or an editor carries
        // the marker and takes the capability-rooted branch above.
        None
    };
    let flow = if query.ack.as_deref() == Some("1") {
        OutputFlow::Acknowledged
    } else {
        OutputFlow::Unacknowledged
    };
    let opts = TerminalWsOptions {
        flow,
        session_id: query.session,
        since: query.since,
        size,
        declared_size: query
            .cols
            .zip(query.rows)
            .map(|(cols, rows)| pty_size(Some(cols), Some(rows))),
        size_if_unset: query.size_if_unset,
        tab_name,
        tab_group,
        window_id,
        pane_id,
        side,
        tab_id,
        generation: query.generation,
        mcp_env,
        cwd,
        command,
        env,
        profile,
    };
    let clients = state.client_sessions.clone();
    let window = opts.window_id.clone().unwrap_or_default();
    ws.on_upgrade(move |socket| {
        crate::client_connections::serve(
            socket,
            clients,
            query.h,
            window,
            "terminal",
            move |socket, client| terminal_ws(socket, state, opts, client),
        )
    })
    .into_response()
}

pub async fn api_create_terminal(
    State(state): State<Arc<AppState>>,
    body: Result<Json<CreateTerminalBody>, Rejection>,
) -> Response {
    let Json(body) = match body {
        Ok(body) => body,
        Err(e) => {
            return err(
                StatusCode::BAD_REQUEST,
                format!("invalid terminal create: {e}"),
            )
        }
    };
    let name = match normalize_label(&body.name, MAX_NAME_CHARS) {
        Some(name) => name,
        None => return err(StatusCode::BAD_REQUEST, "terminal name is required".into()),
    };
    let command = match normalize_terminal_command(&body.command) {
        Some(command) => command,
        None => {
            return err(
                StatusCode::BAD_REQUEST,
                "terminal command is required".into(),
            )
        }
    };
    if let Err(message) = validate_terminal_env(&body.env, Some(&name)) {
        return err(StatusCode::BAD_REQUEST, message);
    }
    let opts = CreateOptions {
        size: pty_size(None, None),
        tab_name: Some(name.clone()),
        tab_group: body.group.as_deref().and_then(normalize_tab_group),
        window_id: body
            .window_id
            .as_deref()
            .and_then(|id| normalize_label(id, MAX_ID_CHARS)),
        // Off by default; honor the non-team server-config opt-in.
        mcp_env: state
            .server_config
            .lock()
            .map(|c| c.terminal.mcp_env)
            .unwrap_or(false),
        cwd: None,
        command: Some(command),
        profile: normalize_profile_id(body.profile.as_deref()),
        env: body.env,
    };
    match state.terminal_sessions.create(opts) {
        Ok(handle) => {
            let tab_label = handle.live_metadata().name.unwrap_or(name);
            (
                StatusCode::CREATED,
                Json(CreateTerminalResponse {
                    session: handle.id().to_string(),
                    tab_label,
                }),
            )
                .into_response()
        }
        Err(e) => create_error_response(e, "start"),
    }
}

/// `POST /api/terminals/{session}/tmux-request`: a request of the tmux
/// connection `session` belongs to, from a client with no socket to it at
/// hand: Cmd+T in a tmux window asks for a new window, the close prompt's
/// Detach drops the connection. A pane session's request reaches the control
/// session that holds its connection; a request with no connection changes
/// nothing. `404` for an unknown session.
pub async fn api_terminal_tmux_request(
    State(state): State<Arc<AppState>>,
    AxumPath(session): AxumPath<String>,
    body: Option<Json<TmuxRequest>>,
) -> Response {
    let Some(Json(request)) = body else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid tmux request: a JSON body with a request is required".into(),
        );
    };
    if state.terminal_sessions.tmux_request(&session, request) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        err(StatusCode::NOT_FOUND, "terminal session not found".into())
    }
}

pub async fn api_restart_terminal(
    State(state): State<Arc<AppState>>,
    AxumPath(session): AxumPath<String>,
    body: Option<Json<RestartTerminalBody>>,
) -> Response {
    let overrides = if let Some(Json(body)) = body {
        let tab_name = match body.name.as_deref() {
            Some(name) => match normalize_label(name, MAX_NAME_CHARS) {
                Some(name) => Some(name),
                None => return err(StatusCode::BAD_REQUEST, "terminal name is required".into()),
            },
            None => None,
        };
        if let Some(env) = body.env.as_ref() {
            if let Err(message) = validate_terminal_env(env, tab_name.as_deref()) {
                return err(StatusCode::BAD_REQUEST, message);
            }
        }
        // Three-way: outer None (no `group` field) keeps the existing
        // group; `Some(None)` (blank / "default") sets the default group;
        // `Some(Some(g))` sets group g.
        let tab_group = body.group.as_deref().map(normalize_tab_group);
        let window_id = match body.window_id.as_deref() {
            Some(id) => match normalize_label(id, MAX_ID_CHARS) {
                Some(id) => Some(id),
                None => {
                    return err(
                        StatusCode::BAD_REQUEST,
                        "terminal window id is required".into(),
                    )
                }
            },
            None => None,
        };
        RestartOverrides {
            tab_name,
            tab_group,
            window_id,
            command: body.command,
            env: body.env,
            profile: normalize_profile_id(body.profile.as_deref()),
        }
    } else {
        RestartOverrides::default()
    };
    match state.terminal_sessions.restart(&session, overrides) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, "terminal session not found".into()),
        Err(e) => create_error_response(e, "restart"),
    }
}

/// The HTTP answer for a failed create or restart. The status per variant is
/// the route contract; `verb` names the failed operation in a spawn error.
fn create_error_response(error: CreateError, verb: &str) -> Response {
    match error {
        CreateError::Capped => err(StatusCode::CONFLICT, "terminal session cap reached".into()),
        CreateError::FdPressure(e) => err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
        CreateError::Spawn(e) => err(
            StatusCode::BAD_REQUEST,
            format!("failed to {verb} terminal: {e}"),
        ),
        CreateError::Closed => err(StatusCode::GONE, "terminal session was closed".into()),
        CreateError::Exited(_) => err(StatusCode::GONE, "terminal session exited".into()),
    }
}

pub async fn api_delete_terminal(
    State(state): State<Arc<AppState>>,
    AxumPath(session): AxumPath<String>,
) -> Response {
    if state
        .terminal_sessions
        .close(&session, CloseReason::Explicit)
    {
        StatusCode::NO_CONTENT.into_response()
    } else {
        err(StatusCode::NOT_FOUND, "terminal session not found".into())
    }
}

#[derive(Debug, Deserialize)]
pub struct SetBroadcastBody {
    on: bool,
}

/// `POST /api/terminals/{session}/broadcast`: set a terminal's broadcast
/// toggle from ANOTHER window. The broadcast state is owned by the SPA window
/// hosting the session (its tab drives the `set-broadcast` WS frame), so this
/// does not flip the flag directly; it routes a `terminal_broadcast`
/// window-command back to the OWNING window over `/ws`, and that window flips
/// its tab (which re-syncs the flag + lights the sign). Lets the broadcast
/// menu's `Group broadcast` and per-row toggles act on same-group terminals in
/// other windows, not just the local layout. 404 when no live session matches
/// or it has no owning window (not remote-controllable).
pub async fn api_set_terminal_broadcast(
    State(state): State<Arc<AppState>>,
    AxumPath(session): AxumPath<String>,
    body: Result<Json<SetBroadcastBody>, Rejection>,
) -> Response {
    let Json(body) = match body {
        Ok(body) => body,
        Err(e) => {
            return err(
                StatusCode::BAD_REQUEST,
                format!("invalid broadcast toggle: {e}"),
            )
        }
    };
    let window_id = match state.terminal_sessions.session_window_id(&session) {
        Some(Some(window_id)) => window_id,
        Some(None) => {
            return err(
                StatusCode::NOT_FOUND,
                "terminal session has no owning window".into(),
            )
        }
        None => return err(StatusCode::NOT_FOUND, "terminal session not found".into()),
    };
    // The typed frame is what the `/ws` pump addresses to one window; a
    // hand-built object would serialize its keys sorted, miss the pump's
    // prefix scan, and reach every socket of the tenant.
    broadcast_response(
        &state,
        crate::control_socket::terminal_broadcast_frame(&window_id, session, body.on),
    )
}

fn broadcast_response(state: &AppState, frame: Result<String, String>) -> Response {
    let frame = match frame {
        Ok(frame) => frame,
        Err(error) => return err(StatusCode::INTERNAL_SERVER_ERROR, error),
    };
    let _ = state.events_tx.send(frame);
    StatusCode::NO_CONTENT.into_response()
}

struct TerminalWsOptions {
    session_id: Option<String>,
    since: Option<u64>,
    flow: OutputFlow,
    /// The spawn size: the query's, with the defaults for a dimension it
    /// leaves out.
    size: PtySize,
    /// The size the client's renderer has, when the query declares both
    /// dimensions. An attach fits a live PTY to it, subject to
    /// `size_if_unset`; declaring none leaves the PTY at its current size.
    declared_size: Option<PtySize>,
    size_if_unset: bool,
    tab_name: Option<String>,
    tab_group: Option<String>,
    window_id: Option<String>,
    pane_id: Option<String>,
    side: Option<PaneSide>,
    tab_id: Option<String>,
    generation: Option<u64>,
    mcp_env: bool,
    cwd: Option<PathBuf>,
    command: Option<String>,
    env: BTreeMap<String, String>,
    profile: Option<String>,
}

/// Longest terminal or tab name kept, in characters.
const MAX_NAME_CHARS: usize = 128;

/// Longest window, pane or tab id kept, in characters. These labels are trimmed,
/// then capped at this length. Blank values are dropped, except that terminal
/// restart refuses a blank window id with 400.
const MAX_ID_CHARS: usize = 256;

/// Trim `raw`, drop a blank result, and keep at most `max_chars` characters.
/// The cap counts characters, not bytes, so a multibyte label is cut on a
/// character boundary.
fn normalize_label(raw: &str, max_chars: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(max_chars).collect())
}

pub(crate) fn normalize_terminal_command(command: &str) -> Option<String> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// Check a spawn request's env. `tab_name` is the name the request gives
/// the terminal, the one chan exports as `CHAN_TAB_NAME`.
pub(crate) fn validate_terminal_env(
    env: &BTreeMap<String, String>,
    tab_name: Option<&str>,
) -> Result<(), String> {
    // chan exports the name trimmed and capped, so a restatement compares as
    // that same name on both sides: a caller that passes the name as typed
    // and one that passes it normalized agree about the same env.
    let tab_name = tab_name.and_then(|name| normalize_label(name, MAX_NAME_CHARS));
    for (key, value) in env {
        if key.trim().is_empty() || key.contains('=') || key.contains('\0') {
            return Err(format!("invalid terminal env key: {key:?}"));
        }
        let restated = normalize_label(value, MAX_NAME_CHARS);
        // chan writes these itself after the caller's entries, so a caller's
        // value would never reach the child.
        if chan_library::terminal_sessions::chan_overrides_spawn_env(
            key,
            restated.as_deref().unwrap_or(value),
            tab_name.as_deref(),
        ) {
            // Two of them have a flag of their own.
            let instead = if key.eq_ignore_ascii_case("CHAN_TAB_NAME") {
                "; name the terminal instead (cs --tab-name)"
            } else if key.eq_ignore_ascii_case("CHAN_TAB_GROUP") {
                "; give the terminal a group instead (cs --tab-group)"
            } else {
                ""
            };
            return Err(format!(
                "terminal env key {key} is chan's own and cannot be set{instead}"
            ));
        }
    }
    for value in env.values() {
        if value.contains('\0') {
            return Err("invalid terminal env value: contains NUL".into());
        }
    }
    Ok(())
}

/// Spawn-only overrides carried on a fresh-terminal WebSocket query.
#[derive(Debug)]
struct SpawnOverrides {
    command: Option<String>,
    env: BTreeMap<String, String>,
    profile: Option<String>,
}

fn terminal_query_spawn_overrides(query: &TerminalQuery) -> Result<SpawnOverrides, String> {
    // Reattach metadata never changes the live session's spawn identity. The
    // SPA omits these fields for a reattach; ignoring them here makes the
    // server-side contract explicit, just like cwd above. `profile` joins them:
    // reattaching to a live PTY cannot change the shell it is already running.
    if query.session.is_some() {
        return Ok(SpawnOverrides {
            command: None,
            env: BTreeMap::new(),
            profile: None,
        });
    }
    let command = match query.command.as_deref() {
        Some(command) => Some(
            normalize_terminal_command(command)
                .ok_or_else(|| "terminal command is required".to_string())?,
        ),
        None => None,
    };
    let env = match query.env.as_deref() {
        Some(env) => serde_json::from_str::<BTreeMap<String, String>>(env)
            .map_err(|e| format!("invalid terminal env: {e}"))?,
        None => BTreeMap::new(),
    };
    let tab_name = query
        .tab_name
        .as_deref()
        .and_then(|name| normalize_label(name, MAX_NAME_CHARS));
    validate_terminal_env(&env, tab_name.as_deref())?;
    Ok(SpawnOverrides {
        command,
        env,
        profile: normalize_profile_id(query.profile.as_deref()),
    })
}

/// Trim a profile id, treating blank as absent. Existence is deliberately NOT
/// checked here: the registry resolves the id at spawn against the merged
/// profile list, and falls back to the default with a warning when it names
/// nothing -- which is the behaviour we want if a profile is deleted between
/// the picker listing it and the tab opening.
fn normalize_profile_id(profile: Option<&str>) -> Option<String> {
    profile
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

const PROGRAM_STATUS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(150);

const PROGRAM_INTERVAL: std::time::Duration = std::time::Duration::from_millis(150);

/// A changed pair can return to the last sent value while its timer waits.
/// Keep both the consumed notification and that comparison across cancellation.
struct ProgramFeed {
    receiver: tokio::sync::watch::Receiver<ProgramReading>,
    last_sent: ProgramReading,
    pending: bool,
    next_send: tokio::time::Instant,
}

impl ProgramFeed {
    fn new(session: &AttachHandle, attached_at: tokio::time::Instant) -> Self {
        Self {
            receiver: session.program_rx.clone(),
            last_sent: session.initial_program.clone(),
            pending: false,
            next_send: attached_at + PROGRAM_INTERVAL,
        }
    }

    async fn next(&mut self) -> Result<ProgramReading, tokio::sync::watch::error::RecvError> {
        loop {
            if !self.pending {
                self.receiver.changed().await?;
                self.pending = true;
            }
            tokio::time::sleep_until(self.next_send).await;
            if let Some(reading) = self.take_changed() {
                return Ok(reading);
            }
        }
    }

    fn take_changed(&mut self) -> Option<ProgramReading> {
        self.pending = false;
        let reading = self.receiver.borrow_and_update().clone();
        if reading == self.last_sent {
            return None;
        }
        self.last_sent = reading.clone();
        Some(reading)
    }

    fn sent(&mut self) {
        self.next_send = tokio::time::Instant::now() + PROGRAM_INTERVAL;
    }
}

fn program_frame(session: &AttachHandle, program: ProgramReading) -> ServerFrame {
    ServerFrame::Program {
        id: session.id().to_owned(),
        generation: session.generation,
        program,
    }
}

/// Remembers a consumed watch notification across select cancellation while
/// waiting for the next allowed send. Clean receivers have no ready timer.
struct ProgramStatusFeed {
    receiver: tokio::sync::watch::Receiver<Arc<ProgramStatusSnapshot>>,
    pending: bool,
    next_send: tokio::time::Instant,
}

impl ProgramStatusFeed {
    fn new(session: &AttachHandle, attached_at: tokio::time::Instant) -> Self {
        Self {
            receiver: session.program_status_rx.clone(),
            pending: false,
            next_send: attached_at + PROGRAM_STATUS_INTERVAL,
        }
    }

    async fn next(
        &mut self,
    ) -> Result<Arc<ProgramStatusSnapshot>, tokio::sync::watch::error::RecvError> {
        if !self.pending {
            self.receiver.changed().await?;
            self.pending = true;
        }
        tokio::time::sleep_until(self.next_send).await;
        Ok(self.current())
    }

    fn current(&mut self) -> Arc<ProgramStatusSnapshot> {
        self.pending = false;
        self.receiver.borrow_and_update().clone()
    }

    fn sent(&mut self) {
        self.next_send = tokio::time::Instant::now() + PROGRAM_STATUS_INTERVAL;
    }
}

fn program_status_frame(
    session: &AttachHandle,
    program_status: Arc<ProgramStatusSnapshot>,
) -> ServerFrame {
    ServerFrame::ProgramStatus {
        id: session.id().to_owned(),
        generation: session.generation,
        program_status,
    }
}

/// A tmux pane reference on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TmuxPaneWire {
    connection: u64,
    pane: String,
}

impl From<TmuxPaneRef> for TmuxPaneWire {
    fn from(pane: TmuxPaneRef) -> Self {
        Self {
            connection: pane.connection.0,
            pane: pane.pane.to_string(),
        }
    }
}

fn tmux_consent_frame(
    session: &AttachHandle,
    tmux_consent: Arc<TmuxConsentSnapshot>,
) -> ServerFrame {
    ServerFrame::TmuxConsent {
        id: session.id().to_owned(),
        generation: session.generation,
        tmux_consent,
    }
}

/// How long a socket the server ends waits for the client's Close after its
/// own. Shorter than the shutdown grace, so a silent client cannot hold a
/// graceful shutdown past it.
const FINISH_DRAIN_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

/// End a socket after its final frame: send a Close with `code`, then read
/// and discard the client's frames until its Close, the stream's end, an
/// error or [`FINISH_DRAIN_BOUND`]. A connection dropped while received bytes
/// are unread is reset by the kernel, which discards what the server wrote
/// and has not yet sent, the final frame among them; reading them first lets
/// the connection end in order.
async fn finish_socket<S, E>(mut socket: S, code: u16, reason: Utf8Bytes)
where
    S: futures::Sink<Message> + futures::Stream<Item = Result<Message, E>> + Unpin,
{
    use futures::{SinkExt, StreamExt};
    if socket
        .send(Message::Close(Some(CloseFrame { code, reason })))
        .await
        .is_err()
    {
        return;
    }
    let _ = tokio::time::timeout(FINISH_DRAIN_BOUND, async {
        while let Some(Ok(message)) = socket.next().await {
            if matches!(message, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
}

/// End a socket on its session's exit: drop the session from the registry,
/// wait out the open intervals, then send the cleared reading, final status and `exit`.
/// The socket ends after it either way, so it sends one `exit` whether the
/// exit came as an event or with the attach, which can also find the event
/// on its subscription.
async fn send_exit(
    socket: &mut TerminalSocket,
    state: &AppState,
    session: &AttachHandle,
    program_status: &mut ProgramStatusFeed,
    program: &mut ProgramFeed,
    exit: &TerminalExit,
) {
    state.terminal_sessions.remove_incarnation(session);
    #[cfg(all(test, unix))]
    program_status_tests::observe_exit_wait(session.id());
    #[cfg(all(test, unix))]
    terminal_program_tests::observe_exit_wait(session.id());
    tokio::time::sleep_until(program_status.next_send.max(program.next_send)).await;
    if let Some(reading) = program.take_changed() {
        if socket
            .frame(session, program_frame(session, reading))
            .await
            .is_err()
        {
            return;
        }
    }
    let final_status = program_status.current();
    if socket
        .frame(session, program_status_frame(session, final_status))
        .await
        .is_err()
    {
        return;
    }
    #[cfg(all(test, unix))]
    program_status_tests::observe_status_send(session.id());
    let _ = socket
        .frame(
            session,
            ServerFrame::Exit {
                code: exit.wire_code(),
            },
        )
        .await;
}

async fn terminal_ws(
    mut socket: WebSocket,
    state: Arc<AppState>,
    opts: TerminalWsOptions,
    client: chan_library::client_sessions::ClientConnection,
) {
    state
        .last_activity
        .store(now_unix_secs(), Ordering::Relaxed);

    let create_opts = CreateOptions {
        size: opts.size,
        tab_name: opts.tab_name,
        tab_group: opts.tab_group,
        window_id: opts.window_id,
        mcp_env: opts.mcp_env,
        cwd: opts.cwd,
        command: opts.command,
        env: opts.env,
        profile: opts.profile,
    };
    let mut session = match state.terminal_sessions.get_or_create_for_ws(
        opts.session_id.as_deref(),
        opts.since,
        create_opts,
        TerminalPlacement {
            pane_id: opts.pane_id,
            side: opts.side,
            tab_id: opts.tab_id,
        },
        opts.generation,
        Some(opts.flow),
    ) {
        Ok(session) => session,
        Err(CreateError::Capped) => {
            let _ = send_frame(
                &mut socket,
                ServerFrame::Error {
                    message: "terminal session cap reached".into(),
                    reason: Some(CloseReason::Capped.as_str()),
                },
            )
            .await;
            finish_socket(socket, 1013, "terminal session cap reached".into()).await;
            return;
        }
        Err(CreateError::FdPressure(e)) => {
            let message = e.to_string();
            let _ = send_frame(
                &mut socket,
                ServerFrame::Error {
                    message: message.clone(),
                    reason: Some("fd_pressure"),
                },
            )
            .await;
            finish_socket(socket, 1013, message.into()).await;
            return;
        }
        Err(CreateError::Spawn(e)) => {
            let _ = send_frame(
                &mut socket,
                ServerFrame::Error {
                    message: format!("failed to start terminal: {e}"),
                    reason: None,
                },
            )
            .await;
            finish_socket(socket, 1011, "failed to start terminal".into()).await;
            return;
        }
        // The tab this socket reattaches was closed while its window was not
        // attached. Tell it so, as an attached socket would have heard, so the
        // window drops the tab instead of reopening it on a fresh shell.
        Err(CreateError::Closed) => {
            let _ = send_frame(
                &mut socket,
                ServerFrame::Closed {
                    reason: CloseReason::Explicit,
                },
            )
            .await;
            finish_socket(socket, 1000, "closed".into()).await;
            return;
        }
        // The session this socket reattaches exited and was removed while
        // its window was not attached: it gets the exit an attached socket
        // would have heard, with no replay, instead of a fresh shell.
        Err(CreateError::Exited(exit)) => {
            let _ = send_frame(
                &mut socket,
                ServerFrame::Exit {
                    code: exit.wire_code(),
                },
            )
            .await;
            finish_socket(socket, 1000, "exit".into()).await;
            return;
        }
    };
    let mut shutdown_rx = state.shutdown_rx.clone();
    let mut socket = TerminalSocket::new(
        socket,
        state.clone(),
        client,
        opts.declared_size,
        opts.size_if_unset,
    );
    // A kept view that cannot continue this answer needs a clean replay
    // destination: reset before the session frame, outside raw accounting.
    if session.replaces_view
        && socket
            .send(&session, Message::binary(RESET_TERMINAL))
            .await
            .is_err()
    {
        socket.end(None).await;
        return;
    }
    if socket.input.size_conditional {
        if let Some(size) = socket.input.size {
            session.fit_if_unsized(size);
        }
    } else {
        fit_pty_to_client(&session, socket.input.size);
    }
    let size = socket.input.size.unwrap_or(opts.size);
    let Ok(attached_at) = send_attach_prelude(&mut socket, &session, size, false).await else {
        socket.end(None).await;
        return;
    };
    socket.observe(&session);
    let mut program_status = ProgramStatusFeed::new(&session, attached_at);
    let mut program = ProgramFeed::new(&session, attached_at);
    let mut tmux_consent_rx = session.tmux_consent_rx.clone();
    if let Some(exit) = &session.exit {
        send_exit(
            &mut socket,
            &state,
            &session,
            &mut program_status,
            &mut program,
            exit,
        )
        .await;
        socket.finish(1000, "exit".into()).await;
        return;
    }
    let mut lifecycle_rx = session.lifecycle_rx.clone();
    let mut recover = false;
    let mut finish: Option<(u16, &'static str)> = None;

    loop {
        // A prompt accepted during a blocked send is acknowledged before its
        // delivery event or a replay's authoritative queue snapshot.
        if socket.flush_replies(&session).await.is_err() {
            break;
        }
        let lifecycle = lifecycle_rx.borrow_and_update().clone();
        if let Some(SessionLifecycle::Closed(reason)) = lifecycle {
            let _ = socket.frame(&session, ServerFrame::Closed { reason }).await;
            finish = Some((1000, "closed"));
            break;
        }
        let restarting = matches!(lifecycle, Some(SessionLifecycle::Restarted));
        let exited = matches!(lifecycle, Some(SessionLifecycle::Exit(_)));
        let progress = session
            .output_progress()
            .expect("terminal socket has output progress");
        // A view that fell behind recovers once its client has parsed what
        // it was sent, so the replay never stacks on a stopped page's queue.
        if restarting || ((recover || progress.needs_replay()) && progress.drained()) {
            let next = if restarting {
                let Some(next) =
                    state
                        .terminal_sessions
                        .attach_for_ws(session.id(), None, Some(opts.flow))
                else {
                    break;
                };
                let focused = socket
                    .input
                    .focus
                    .is_some_and(|epoch| session.withdraw_focus(epoch));
                socket.input.cancel_cwd();
                socket.input.focus = if focused {
                    next.set_focused(true)
                } else {
                    None
                };
                next
            } else {
                session.replay_from(progress.seq())
            };
            drop(progress);
            session = next;
            // A wait belongs to the view it started for. The new view's
            // starts at its own release, also inside the prelude below.
            socket.input.stall = None;
            // The subscription precedes this barrier: replies accepted before
            // the snapshot arrive before its queue reproof; newer requests are
            // represented on the new receiver.
            if socket.flush_replies(&session).await.is_err() {
                break;
            }
            if restarting {
                if socket
                    .send(&session, Message::binary(RESET_TERMINAL))
                    .await
                    .is_err()
                {
                    break;
                }
                if socket.input.size_conditional {
                    if let Some(size) = socket.input.size {
                        session.fit_if_unsized(size);
                    }
                } else {
                    fit_pty_to_client(&session, socket.input.size);
                }
            }
            let size = if restarting {
                socket.input.size.unwrap_or(opts.size)
            } else {
                session.size()
            };
            let Ok(attached_at) =
                send_attach_prelude(&mut socket, &session, size, !restarting).await
            else {
                break;
            };
            if restarting {
                program_status = ProgramStatusFeed::new(&session, attached_at);
                program = ProgramFeed::new(&session, attached_at);
            } else {
                // The prelude replaced the displayed pair, even when the
                // watch has since returned to the pair sent before recovery.
                program.last_sent = session.initial_program.clone();
            }
            tmux_consent_rx = session.tmux_consent_rx.clone();
            lifecycle_rx = session.lifecycle_rx.clone();
            recover = false;
        }
        if let Some(exit) = &session.exit {
            send_exit(
                &mut socket,
                &state,
                &session,
                &mut program_status,
                &mut program,
                exit,
            )
            .await;
            finish = Some((1000, "exit"));
            break;
        }
        let progress = session
            .output_progress()
            .expect("terminal socket has output progress");
        let behind = recover || progress.needs_replay();
        // The reader can release this view after the recovery check above.
        // A drained client sends no further ack, so nothing would wake the
        // select below to run the recovery.
        if behind && progress.drained() {
            continue;
        }
        // An exit ends the reader's waits, so a view whose window is full
        // when its program exits is never released, and only its client's
        // ack lets the rest of the output and the exit reach it.
        let waiting = behind || (exited && progress.send_credit() == Some(0));
        let stall_deadline = if waiting {
            let (acked, frames) = (progress.acked(), socket.input.frames);
            socket
                .input
                .stall
                .get_or_insert_with(|| Stall::new(acked, frames))
                .update(acked, frames)
        } else {
            // Room in its window ends an exited view's wait, so a frame
            // read while it can send starts no clock for the next one.
            socket.input.stall = None;
            None
        };
        let may_send = !behind && progress.send_credit() != Some(0);
        #[cfg(all(test, unix))]
        program_status_tests::loop_gate(session.id()).await;
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                finish = Some((1001, "server shutdown"));
                break;
            }
            changed = lifecycle_rx.changed() => {
                if changed.is_err() { break; }
            }
            // Above the client's frames, so a client whose frames are ready
            // at every poll cannot hold the close off.
            () = tokio::time::sleep_until(
                stall_deadline.unwrap_or_else(tokio::time::Instant::now)
            ), if stall_deadline.is_some() => {
                finish = Some(STALL_CLOSE);
                break;
            }
            update = program_status.next() => {
                let Ok(snapshot) = update else { break };
                if socket.frame(&session, program_status_frame(&session, snapshot)).await.is_err() {
                    break;
                }
                program_status.sent();
                #[cfg(all(test, unix))]
                program_status_tests::observe_status_send(session.id());
            }
            update = program.next() => {
                let Ok(reading) = update else { break };
                if socket.frame(&session, program_frame(&session, reading)).await.is_err() {
                    break;
                }
                program.sent();
            }
            changed = tmux_consent_rx.changed() => {
                let Ok(()) = changed else { break };
                let snapshot = tmux_consent_rx.borrow_and_update().clone();
                if socket.frame(&session, tmux_consent_frame(&session, snapshot)).await.is_err() {
                    break;
                }
            }
            result = socket.input.next_cwd() => {
                if socket.input.complete_cwd(result).is_err() { break; }
            }
            message = futures::StreamExt::next(&mut socket.stream) => {
                if socket.receive(&session, message).is_err() { break; }
            }
            event = session.rx.recv(), if may_send => {
                match event {
                    Ok(event) => {
                        // A request received during the earlier reply batch
                        // can already have produced the selected event.
                        if socket.flush_replies(&session).await.is_err() { break; }
                        match event {
                            SessionEvent::Output(data) => {
                                let bytes = data.len();
                                if socket.send(&session, Message::binary(data)).await.is_err() { break; }
                                progress.sent_output(bytes);
                                state.last_activity.store(now_unix_secs(), Ordering::Relaxed);
                            }
                            SessionEvent::Activity { bytes_since_focus } => {
                                if socket.frame(&session, ServerFrame::Activity { bytes_since_focus }).await.is_err() { break; }
                            }
                            SessionEvent::QueueDepth(depth) => {
                                if socket.frame(&session, ServerFrame::Queue { depth }).await.is_err() { break; }
                                if socket.input.queue_details && socket.frame(&session, ServerFrame::QueueDetails {
                                    messages: session.queued_message_previews(),
                                }).await.is_err() { break; }
                            }
                            SessionEvent::PromptDelivered { id, depth } => {
                                if socket.frame(&session, ServerFrame::PromptDelivered { id, depth }).await.is_err() { break; }
                            }
                            SessionEvent::Resize(size) => {
                                if socket.frame(&session, ServerFrame::Resize { cols: size.cols, rows: size.rows }).await.is_err() { break; }
                            }
                            SessionEvent::Error(message) => {
                                if socket.frame(&session, ServerFrame::Error { message, reason: None }).await.is_err() { break; }
                            }
                            SessionEvent::Exit(exit) => {
                                send_exit(&mut socket, &state, &session, &mut program_status, &mut program, &exit).await;
                                finish = Some((1000, "exit"));
                                break;
                            }
                            SessionEvent::Closed(_) | SessionEvent::Restarted => {
                                // Their retained value survives output eviction.
                                continue;
                            }
                        }
                        progress.sent_event();
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => recover = true,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    if let Some(epoch) = socket.input.focus {
        session.withdraw_focus(epoch);
    }
    socket.end(finish).await;
}

/// The close of a view whose stall ran out: 1013, try again later, which
/// the client answers by redialing. A redial that echoes its parsed cursor
/// continues its view.
const STALL_CLOSE: (u16, &str) = (1013, "terminal view stalled");

/// A view waiting for its client to report having parsed what it was
/// sent: one that needs recovery, or one whose window is full after its
/// program exited. The wait starts at a lag or an exit, when the socket
/// loop sees it, or at the reader's release, when the loop next passes or
/// the socket reads its first client frame after it, wherever it reads
/// it, so that frame starts the clock. A client that runs (it sends
/// frames) and still reports no progress for [`NO_PROGRESS_LIMIT`] is
/// wedged: its socket closes, from the loop or from a replay's wait for
/// send credit, and the client redials. A stopped page sends nothing and
/// keeps waiting, and its view goes on over this socket when it wakes.
struct Stall {
    /// The parsed position the wait started at; an advance restarts it.
    acked: Option<u64>,
    /// The client frames read when the wait started.
    frames: u64,
    /// Set by the client's first frame after the start.
    deadline: Option<tokio::time::Instant>,
}

impl Stall {
    fn new(acked: Option<u64>, frames: u64) -> Self {
        Self {
            acked,
            frames,
            deadline: None,
        }
    }

    /// Bring the wait to the client's parsed position and frame count, and
    /// return when it ends, once a frame has started its clock.
    fn update(&mut self, acked: Option<u64>, frames: u64) -> Option<tokio::time::Instant> {
        if acked != self.acked {
            *self = Self::new(acked, frames);
        } else if self.deadline.is_none() && frames > self.frames {
            self.deadline = Some(tokio::time::Instant::now() + NO_PROGRESS_LIMIT);
        }
        self.deadline
    }
}

/// Give the PTY the size the client declared before the attach prelude, so
/// a redraw the prelude asks for repaints at that size, not at the size an
/// earlier client left. The SPA also sends a Resize frame when its
/// socket opens; the prelude pumps that frame while sending, with the declared
/// grid already applied before its first byte.
///
/// Only a declared size is applied, and only when its cells differ from the
/// size last requested of the PTY (a resize to the same size would still echo
/// a `resize` frame to every attached client). Comparing with the last
/// request rather than the applied size is what makes the later of two
/// fitting sockets, such as two windows re-attaching after a restart, the one
/// whose size the PTY ends at.
///
/// The server applies what the client declares and cannot tell a measured
/// grid from a provisional one: a client whose fitter could not measure its
/// host yet and dials with its defaults gets the PTY fitted to those defaults
/// here, then back when its measured Resize frame arrives.
fn fit_pty_to_client(session: &AttachHandle, client_size: Option<PtySize>) {
    if let Some(size) = client_size {
        session.fit(size);
    }
}

/// Send one coherent replay window, from Session through Ready. A replay
/// that continues its view, a live recovery's or a redial's of the live
/// generation, appends retained bytes without clearing the screen, and a
/// live recovery does not apply the client's older fit either. Only raw
/// replay bytes advance progress; mode reconciliation stays inside the
/// window without advancing the cursor. The returned time anchors status
/// pacing before a potentially slow replay.
async fn send_attach_prelude(
    socket: &mut TerminalSocket,
    session: &AttachHandle,
    size: PtySize,
    recovering: bool,
) -> Result<tokio::time::Instant, ()> {
    if socket.frame(session, session_frame(session)).await.is_err() {
        return Err(());
    }
    let attached_at = tokio::time::Instant::now();
    // Recovery restores a missed resize before replay. A tmux pane always
    // uses the grid owned by tmux, including on its first attach.
    let sends_grid = recovering || session.tmux_pane().is_some();
    let size = if sends_grid {
        let size = session.size();
        if socket
            .frame(
                session,
                ServerFrame::Resize {
                    cols: size.cols,
                    rows: size.rows,
                },
            )
            .await
            .is_err()
        {
            return Err(());
        }
        size
    } else {
        size
    };
    for chunk in &session.replay {
        let mut rest = chunk.as_slice();
        while !rest.is_empty() {
            let credit = socket.output_credit(session).await?;
            let (head, tail) = rest.split_at(rest.len().min(credit));
            socket.send(session, Message::binary(head.to_vec())).await?;
            if let Some(progress) = session.output_progress() {
                progress.sent_output(head.len());
            }
            rest = tail;
        }
    }
    // A view whose alternate-screen replay was skipped enters a cleared
    // alternate screen, which the redraw nudge has its program paint.
    if !session.continues_view
        && session.alt_screen
        && socket
            .send(session, Message::binary(ALT_SCREEN_ATTACH_PRELUDE))
            .await
            .is_err()
    {
        return Err(());
    }
    // A fresh view needs the modes the program enabled before it attached.
    // After actual loss, this suffix also disables modes whose reset bytes
    // were lost and reconciles the alternate screen without a full reset.
    if !session.mode_reassert.is_empty()
        && socket
            .send(session, Message::binary(session.mode_reassert.clone()))
            .await
            .is_err()
    {
        return Err(());
    }
    // A view that continues its screen and missed nothing shows what its
    // program drew, so the program is not asked to repaint it, unless the
    // view may not hold the PTY's grid: the resize a redraw broadcasts is
    // what tells it the grid when it was not sent above and its dial did
    // not size the PTY, as a hidden view's dial sizes only an unsized one.
    let holds_grid = sends_grid
        || match socket.input.size {
            None => false,
            Some(_) if !socket.input.size_conditional => true,
            Some(declared) => {
                let grid = session.size();
                (declared.cols, declared.rows) == (grid.cols, grid.rows)
            }
        };
    if !session.continues_view || session.missed_bytes > 0 || !holds_grid {
        session.request_redraw();
    }
    let (cwd, cwd_rel) = socket.cwd(session).await?;
    if socket
        .frame(
            session,
            ServerFrame::Ready {
                cols: size.cols,
                rows: size.rows,
                cwd,
                cwd_rel,
            },
        )
        .await
        .is_err()
    {
        return Err(());
    }
    if socket.input.queue_details {
        socket
            .frame(
                session,
                ServerFrame::QueueDetails {
                    messages: session.queued_message_previews(),
                },
            )
            .await?;
    }
    Ok(attached_at)
}

fn session_frame(session: &AttachHandle) -> ServerFrame {
    session_frame_with_pty(session, host_pty())
}

fn session_frame_with_pty(session: &AttachHandle, pty: Option<SessionPty>) -> ServerFrame {
    let submit_agent = SubmitAgent::derive(
        session.spawn_command().unwrap_or_default(),
        session.spawn_env("CHAN_AGENT"),
    )
    .map(SubmitAgent::name);
    let metadata = session.live_metadata();
    ServerFrame::Session {
        id: session.id().to_owned(),
        pty: pty.filter(|_| session.tmux_pane().is_none()),
        name: metadata.name,
        group: metadata.group,
        spawn_name: session.spawn_name().map(str::to_string),
        spawn_group: session.spawn_group().map(str::to_string),
        seq: session.seq,
        generation: session.generation,
        missed_bytes: session.missed_bytes,
        replay_bytes: session.replay.iter().map(Vec::len).sum(),
        replay_screen: session.replay_screen,
        ack_window: session
            .output_progress()
            .and_then(|progress| progress.ack_window()),
        bytes_since_focus: session.bytes_since_focus(),
        queue_depth: session.queue_depth(),
        queued_prompt_ids: session.queued_prompt_ids(),
        program: Box::new(session.initial_program.clone()),
        program_status: session.initial_program_status.clone(),
        tmux_consent: session.initial_tmux_consent.clone(),
        tmux_pane: session
            .tmux_pane()
            .map(|pane| Box::new(TmuxPaneWire::from(pane))),
        submit_agent,
    }
}

fn rename_terminal_session(
    registry: &crate::terminal_sessions::Registry,
    session_id: &str,
    name: &str,
    group: Option<&str>,
) -> Result<crate::terminal_sessions::LiveTerminalMetadata, String> {
    let Some(name) = normalize_label(name, MAX_NAME_CHARS) else {
        return Err("terminal name is required".to_string());
    };
    let group = group.and_then(normalize_tab_group);
    registry
        .update_live_metadata(session_id, name, group)
        .ok_or_else(|| "terminal session is no longer live".to_string())
}

fn frame_message(frame: ServerFrame) -> Message {
    Message::text(
        serde_json::to_string(&frame)
            .unwrap_or_else(|e| format!(r#"{{"type":"error","message":"serialize failed: {e}"}}"#)),
    )
}

async fn send_frame(socket: &mut WebSocket, frame: ServerFrame) -> Result<(), axum::Error> {
    socket.send(frame_message(frame)).await
}

fn path_to_wire(path: PathBuf) -> String {
    path.to_string_lossy().into_owned()
}

fn terminal_cwd_payload(
    workspace: Option<&chan_workspace::Workspace>,
    cwd: Option<PathBuf>,
) -> (Option<String>, Option<String>) {
    match cwd {
        Some(path) => {
            // Workspace-relative display path only when a workspace is bound;
            // a standalone terminal window has none, so it shows the absolute
            // cwd with no virtual rel.
            let rel = workspace.and_then(|w| w.physical_path_to_virtual(&path));
            (Some(path_to_wire(path)), rel)
        }
        None => (None, None),
    }
}

async fn terminal_cwd_payload_blocking<C>(
    workspace: Option<Arc<chan_workspace::Workspace>>,
    cwd_probe: C,
) -> (Option<String>, Option<String>)
where
    C: FnOnce() -> Option<PathBuf> + Send + 'static,
{
    terminal_cwd_payload_blocking_with_hook(workspace, cwd_probe, || {}).await
}

async fn terminal_cwd_payload_blocking_with_hook<C, H>(
    workspace: Option<Arc<chan_workspace::Workspace>>,
    cwd_probe: C,
    before_mapping: H,
) -> (Option<String>, Option<String>)
where
    C: FnOnce() -> Option<PathBuf> + Send + 'static,
    H: FnOnce() + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let cwd = cwd_probe();
        before_mapping();
        terminal_cwd_payload(workspace.as_deref(), cwd)
    })
    .await
    .unwrap_or((None, None))
}

fn pty_size(cols: Option<u16>, rows: Option<u16>) -> PtySize {
    PtySize {
        cols: cols.unwrap_or(DEFAULT_COLS).clamp(1, MAX_COLS),
        rows: rows.unwrap_or(DEFAULT_ROWS).clamp(1, MAX_ROWS),
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// Normalize a broadcast group. Blank / "default" resolve to `None` so the
/// server treats the default group as the absence of an explicit group
/// (mirrors the SPA wire, which omits the default).
fn normalize_tab_group(group: &str) -> Option<String> {
    let trimmed = group.trim();
    if trimmed.is_empty() || trimmed == DEFAULT_TERMINAL_GROUP {
        return None;
    }
    Some(trimmed.chars().take(128).collect())
}

fn resolve_terminal_cwd(
    workspace: &chan_workspace::Workspace,
    cwd: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    workspace
        .ensure_root_available()
        .map_err(|error| format!("invalid terminal cwd: {error}"))?;
    let Some(raw) = cwd else {
        return Ok(None);
    };
    let rel = raw.trim();
    workspace
        .resolve_physical_dir(rel)
        .map(Some)
        .map_err(|e| format!("invalid terminal cwd: {e}"))
}

/// Resolve a Files-window spawn cwd through the standalone capability
/// root. The wire form is root-relative, so an absolute path is refused
/// by `MiniWorkspace` rather than joined under the root (joining would
/// double-prefix a PTY-reported absolute cwd); every refusal falls back
/// to the canonical home so the gesture stays usable when the requested
/// directory disappeared.
fn resolve_standalone_files_cwd(fs: &chan_workspace::MiniWorkspace, cwd: Option<&str>) -> PathBuf {
    if let Some(raw) = cwd {
        if let Ok(abs) = fs.resolve_directory(raw.trim()) {
            return abs;
        }
    }
    fs.resolve_directory(fs.start_rel())
        .or_else(|_| fs.resolve_directory(""))
        .unwrap_or_else(|_| fs.root().to_path_buf())
}

/// `GET /api/terminal/next-name`: hand out the next per-tenant default
/// terminal name (`Terminal-1`, `Terminal-2`, ...). The counter lives on the
/// per-tenant terminal registry, so it does the right thing in BOTH modes:
/// every standalone terminal window shares one registry -> one global
/// sequence; each workspace has its own registry -> a per-workspace sequence
/// (a process-global static restarted at 1 for a second workspace window).
/// The SPA calls this for default terminal names in both modes. Plain-text
/// body.
pub async fn api_terminal_next_name(State(state): State<Arc<AppState>>) -> Response {
    state.terminal_sessions.next_terminal_name().into_response()
}

/// One selectable shell, as the picker sees it.
#[derive(Debug, Serialize)]
struct ShellProfileView {
    id: String,
    name: String,
    /// Absolute path to the executable, for a tooltip / disambiguating two
    /// installs of the same shell. Safe to expose: this API is tokened
    /// precisely because a PTY is already shell access.
    program: String,
    kind: chan_library::ShellKind,
    source: chan_library::ProfileSource,
}

#[derive(Debug, Serialize)]
struct TerminalShellsResponse {
    profiles: Vec<ShellProfileView>,
    /// The configured default, echoed back ONLY when it resolves to a listed
    /// profile. A stale id reads as absent here for the same reason the spawn
    /// path falls back rather than failing: the picker should show what will
    /// actually happen, not what the file wishes for.
    default_profile: Option<String>,
}

/// `GET /api/terminal/shells`: every shell this server can spawn -- discovery
/// layered with the user's declared profiles, exactly as the spawn path
/// resolves them.
///
/// Mounted on BOTH routers. A terminal-only window is served by the slim one
/// and is the likeliest place to want a profile picker, so omitting it there
/// would 404 in precisely the case that matters most.
///
/// Reads the warm discovery cache (primed at server build by
/// `prime_terminal_shell`), so this never shells out on the request path.
pub async fn api_terminal_shells(State(state): State<Arc<AppState>>) -> Response {
    let terminal = state
        .server_config
        .lock()
        .map(|config| config.terminal.clone())
        .unwrap_or_default();
    let effective = chan_library::terminal_sessions::shell_profiles::effective_profiles(
        chan_library::terminal_sessions::shell_profiles::shell_profiles(),
        &terminal.profiles,
    );
    let default_profile = chan_library::terminal_sessions::shell_profiles::resolve_default(
        &effective,
        terminal.default_profile.as_deref(),
    )
    .map(|profile| profile.id.clone());
    let profiles = effective
        .iter()
        .map(|profile| ShellProfileView {
            id: profile.id.clone(),
            name: profile.name.clone(),
            program: profile.program.display().to_string(),
            kind: profile.kind,
            source: profile.source,
        })
        .collect();
    Json(TerminalShellsResponse {
        profiles,
        default_profile,
    })
    .into_response()
}

#[derive(Debug, Serialize)]
struct RosterResponse {
    sessions: Vec<crate::terminal_sessions::RosterEntry>,
}

/// `GET /api/terminals/roster`: a one-shot snapshot of every live session in
/// this tenant, for the SPA to seed its cross-window roster on `/ws`
/// (re)connect. Live updates then arrive as `terminal_roster` frames over
/// `/ws` (see [`spawn_roster_broadcaster`]); the endpoint closes the
/// reconnect gap where a window misses the last push.
pub async fn api_terminals_roster(State(state): State<Arc<AppState>>) -> Response {
    Json(RosterResponse {
        sessions: state.terminal_sessions.roster(),
    })
    .into_response()
}

/// The `terminal_roster` `/ws` envelope: a full roster snapshot the SPA
/// applies wholesale (idempotent, no delta reconciliation). Same `sessions`
/// shape as [`RosterResponse`] so one client handler serves both the seed
/// and the live push. Each entry's `window_live` says whether a page holds
/// its window; the SPA leaves the members of windows no page holds out of
/// `Group broadcast`, since only a page can flip their broadcast.
#[derive(Debug, Serialize)]
struct RosterFrame<'a> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    sessions: &'a [crate::terminal_sessions::RosterEntry],
}

/// Republish the terminal roster onto the global `/ws` bus whenever it
/// changes. Awaits the registry's roster-change `Notify` (coalescing bursts
/// into one push), which a session change fires and, through the window
/// presence the registry has installed, a window that holds a session gaining
/// its first socket or losing its last; then sends a `terminal_roster`
/// snapshot to every connected window. A sibling of the registry's
/// pruner/drainer tasks: own task, shuts down on the same signal. A send error means no `/ws` client is
/// connected; the next connect re-seeds via `GET /api/terminals/roster`.
pub fn spawn_roster_broadcaster(
    registry: Arc<crate::terminal_sessions::Registry>,
    events_tx: tokio::sync::broadcast::Sender<String>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let notify = registry.roster_notify();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => break,
                _ = notify.notified() => {
                    let sessions = registry.roster();
                    let frame = RosterFrame {
                        frame_type: "terminal_roster",
                        sessions: &sessions,
                    };
                    if let Ok(raw) = serde_json::to_string(&frame) {
                        let _ = events_tx.send(raw);
                    }
                }
            }
        }
    })
}

#[cfg(all(test, unix))]
#[path = "terminal_program_tests.rs"]
mod terminal_program_tests;

#[cfg(all(test, unix))]
#[path = "terminal_program_status_tests.rs"]
mod program_status_tests;

#[cfg(all(test, unix))]
#[path = "terminal_queue_details_tests.rs"]
mod queue_details_tests;

#[cfg(all(test, unix))]
#[path = "terminal_streamlag_tests.rs"]
mod streamlag_tests;

#[cfg(test)]
#[path = "terminal_pty_tests.rs"]
mod pty_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TerminalConfig;
    use crate::terminal_sessions::{AttachHandle, Registry, RegistryConfig};
    use axum::body::to_bytes;
    use std::fs;
    use std::process::Command;
    use std::time::{Duration, Instant};

    async fn refusal_message(response: Response, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        assert_eq!(
            response.headers()[axum::http::header::CONTENT_TYPE],
            "application/json"
        );
        let body = to_bytes(response.into_body(), 8192).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).expect("refusal envelope");
        assert!(
            body.get("code").is_none(),
            "these refusals have no branching reader"
        );
        body["error"].as_str().expect("sentence").to_owned()
    }

    #[test]
    fn a_stall_starts_its_clock_at_a_client_frame_and_restarts_on_progress() {
        // A stopped page sends nothing, and its wait has no deadline.
        let mut stall = Stall::new(Some(100), 3);
        assert_eq!(
            stall.update(Some(100), 3),
            None,
            "a silent client keeps waiting"
        );
        let before = tokio::time::Instant::now();
        let deadline = stall
            .update(Some(100), 4)
            .expect("the client's first frame starts the clock");
        let after = tokio::time::Instant::now();
        assert!(
            before + NO_PROGRESS_LIMIT <= deadline && deadline <= after + NO_PROGRESS_LIMIT,
            "the client gets the whole limit from its first frame"
        );
        assert_eq!(
            stall.update(Some(100), 9),
            Some(deadline),
            "later frames do not extend the wait"
        );
        assert_eq!(
            stall.update(Some(150), 10),
            None,
            "an ack advance restarts the wait"
        );
        assert!(
            stall.update(Some(150), 11).is_some(),
            "the next frame starts the clock again"
        );
    }

    #[tokio::test]
    async fn terminal_validation_refusals_keep_their_sentences() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        let state = crate::state::test_support::make_test_state(false);
        let app = crate::terminal_router(state);
        for (method, path, body, status, sentence) in [
            (
                "POST",
                "/api/terminals",
                "{",
                StatusCode::BAD_REQUEST,
                "invalid terminal create:",
            ),
            (
                "POST",
                "/api/terminals",
                r#"{"name":" ","command":"sleep 5"}"#,
                StatusCode::BAD_REQUEST,
                "terminal name is required",
            ),
            (
                "POST",
                "/api/terminals",
                r#"{"name":"test","command":" "}"#,
                StatusCode::BAD_REQUEST,
                "terminal command is required",
            ),
            (
                "POST",
                "/api/terminals",
                r#"{"name":"test","command":"sleep 5","env":{"BAD=KEY":"x"}}"#,
                StatusCode::BAD_REQUEST,
                "invalid terminal env key",
            ),
            (
                "POST",
                "/api/terminals/missing/restart",
                r#"{"name":" "}"#,
                StatusCode::BAD_REQUEST,
                "terminal name is required",
            ),
            (
                "POST",
                "/api/terminals/missing/restart",
                r#"{"env":{"BAD=KEY":"x"}}"#,
                StatusCode::BAD_REQUEST,
                "invalid terminal env key",
            ),
            (
                "POST",
                "/api/terminals/missing/restart",
                r#"{"window_id":" "}"#,
                StatusCode::BAD_REQUEST,
                "terminal window id is required",
            ),
            (
                "POST",
                "/api/terminals/missing/restart",
                "{}",
                StatusCode::NOT_FOUND,
                "terminal session not found",
            ),
            (
                "DELETE",
                "/api/terminals/missing",
                "",
                StatusCode::NOT_FOUND,
                "terminal session not found",
            ),
            (
                "POST",
                "/api/terminals/missing/broadcast",
                "{",
                StatusCode::BAD_REQUEST,
                "invalid broadcast toggle:",
            ),
            (
                "POST",
                "/api/terminals/missing/broadcast",
                r#"{"on":true}"#,
                StatusCode::NOT_FOUND,
                "terminal session not found",
            ),
            (
                "POST",
                "/api/terminals/missing/tmux-request",
                "{",
                StatusCode::BAD_REQUEST,
                "the request body is not valid JSON",
            ),
            (
                "POST",
                "/api/terminals/missing/tmux-request",
                r#"{"request":"detach"}"#,
                StatusCode::NOT_FOUND,
                "terminal session not found",
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header(axum::http::header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let message = refusal_message(response, status).await;
            assert!(
                message.starts_with(sentence),
                "{method} {path}: {message:?}, expected {sentence:?}"
            );
        }
    }

    #[tokio::test]
    async fn terminal_create_error_variants_keep_status_and_sentence() {
        use crate::terminal_sessions::FdPressure;
        for (error, verb, status, sentence) in [
            (
                CreateError::Capped,
                "start",
                StatusCode::CONFLICT,
                "terminal session cap reached",
            ),
            (
                CreateError::FdPressure(FdPressure {
                    open: 60,
                    limit: 64,
                    required: 8,
                }),
                "start",
                StatusCode::SERVICE_UNAVAILABLE,
                "too many open files to start terminal: 60/64 open, need 8 fd headroom",
            ),
            (
                CreateError::Spawn(anyhow::anyhow!("spawn refused")),
                "start",
                StatusCode::BAD_REQUEST,
                "failed to start terminal: spawn refused",
            ),
            (
                CreateError::Spawn(anyhow::anyhow!("spawn refused")),
                "restart",
                StatusCode::BAD_REQUEST,
                "failed to restart terminal: spawn refused",
            ),
            (
                CreateError::Closed,
                "restart",
                StatusCode::GONE,
                "terminal session was closed",
            ),
            (
                CreateError::Exited(crate::terminal_sessions::TerminalExit::Code { code: 0 }),
                "restart",
                StatusCode::GONE,
                "terminal session exited",
            ),
        ] {
            assert_eq!(
                refusal_message(create_error_response(error, verb), status).await,
                sentence
            );
        }
    }

    #[tokio::test]
    async fn broadcast_refuses_an_unowned_session_and_an_encoding_failure() {
        let state = crate::state::test_support::make_test_state(false);
        let handle = create_quiet_terminal(&state, "sleep 5");
        let id = handle.id().to_owned();
        let response = api_set_terminal_broadcast(
            State(state.clone()),
            AxumPath(id.clone()),
            Ok(Json(SetBroadcastBody { on: true })),
        )
        .await;
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        assert_eq!(
            refusal_message(response, StatusCode::NOT_FOUND).await,
            "terminal session has no owning window"
        );
        // The encoder's current string/bool payload cannot fail. Exercise
        // the defensive HTTP mapping without substituting a fake encoder.
        assert_eq!(
            refusal_message(
                broadcast_response(&state, Err("encode window command: refused".into())),
                StatusCode::INTERNAL_SERVER_ERROR
            )
            .await,
            "encode window command: refused"
        );
    }

    #[tokio::test]
    async fn terminal_upgrade_validation_refusals_are_json() {
        let (cfg, root, workspace) = terminal_workspace_fixture();
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            workspace,
        ));
        let app = crate::router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (query, sentence) in [
            ("env=not-json", "invalid terminal env:"),
            ("cwd=../outside", "invalid terminal cwd:"),
        ] {
            let result =
                tokio_tungstenite::connect_async(format!("ws://{address}/api/terminal/ws?{query}"))
                    .await;
            let Err(tokio_tungstenite::tungstenite::Error::Http(response)) = result else {
                panic!("expected an HTTP refusal for {query}")
            };
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(
                response.headers()[axum::http::header::CONTENT_TYPE],
                "application/json"
            );
            let body: serde_json::Value =
                serde_json::from_slice(response.body().as_ref().expect("refusal body")).unwrap();
            assert!(
                body["error"]
                    .as_str()
                    .is_some_and(|s| s.starts_with(sentence)),
                "{query}: {body}"
            );
        }
        server.abort();
    }

    #[test]
    fn label_normalizers_trim_drop_blank_and_cap_by_character() {
        assert_eq!(MAX_NAME_CHARS, 128);
        assert_eq!(MAX_ID_CHARS, 256);
        // (cap in characters, oversized input length)
        for (cap, oversized) in [(MAX_NAME_CHARS, 200), (MAX_ID_CHARS, 300)] {
            let normalize = |raw: &str| normalize_label(raw, cap);
            assert_eq!(normalize(""), None);
            assert_eq!(normalize(" \t\r\n "), None);
            assert_eq!(
                normalize("  padded label  ").as_deref(),
                Some("padded label")
            );
            let ascii = "a".repeat(oversized);
            assert_eq!(normalize(&ascii).unwrap().chars().count(), cap);
            // e-acute is two bytes in UTF-8, so a byte cap would split a
            // character; the cap counts characters.
            let multibyte = "\u{e9}".repeat(oversized);
            let kept = normalize(&multibyte).unwrap();
            assert_eq!(kept.chars().count(), cap);
            assert_eq!(kept.len(), cap * 2);
            assert!(kept.chars().all(|c| c == '\u{e9}'));
        }
    }

    // The terminal heartbeat vocabulary is shared with the watcher socket
    // (routes/ws.rs): client `{"type":"ping"}` -> server `{"type":"pong"}`.
    // Old servers (no `Ping` variant) answer it with an `error` frame the SPA
    // tolerates; old clients never send it, so the skew is safe both ways.
    #[test]
    fn ping_frame_parses_to_the_heartbeat_variant() {
        assert!(matches!(
            serde_json::from_str::<ClientFrame>(r#"{"type":"ping"}"#),
            Ok(ClientFrame::Ping)
        ));
    }

    #[test]
    fn placement_frame_decodes_pane_side_and_tab() {
        let frame: ClientFrame = serde_json::from_str(
            r#"{"type":"placement","pane_id":"pane-4","side":"b","tab_id":"tab-7"}"#,
        )
        .expect("placement frame");
        match frame {
            ClientFrame::Placement {
                pane_id,
                side,
                tab_id,
            } => {
                assert_eq!(pane_id.as_deref(), Some("pane-4"));
                assert_eq!(side, Some(PaneSide::B));
                assert_eq!(tab_id.as_deref(), Some("tab-7"));
            }
            other => panic!("expected placement, got {other:?}"),
        }
        assert!(
            serde_json::from_str::<ClientFrame>(
                r#"{"type":"placement","pane_id":"pane-4","side":"c"}"#
            )
            .is_err(),
            "unknown Hybrid sides must not be accepted silently"
        );
    }

    #[test]
    fn terminal_query_parses_the_files_app_marker() {
        let uri: axum::http::Uri = "/api/terminal/ws?app=files&cwd=home/user".parse().unwrap();
        let axum::extract::Query(query) =
            axum::extract::Query::<TerminalQuery>::try_from_uri(&uri).expect("files marker");
        assert!(matches!(query.app, Some(crate::app_query::AppQuery::Files)));
        assert_eq!(query.cwd.as_deref(), Some("home/user"));

        // Absent app stays None so plain Terminal spawns keep the
        // drop-cwd behavior on workspace-less tenants.
        let uri: axum::http::Uri = "/api/terminal/ws?cols=80".parse().unwrap();
        let axum::extract::Query(query) =
            axum::extract::Query::<TerminalQuery>::try_from_uri(&uri).expect("plain terminal");
        assert!(query.app.is_none());
    }

    #[test]
    fn standalone_files_cwd_resolves_dirs_and_falls_back_to_home() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("home/user/proj")).unwrap();
        std::fs::write(root.join("home/user/f.txt"), "x").unwrap();
        let mini =
            chan_workspace::MiniWorkspace::open(root, &root.join("home/user"), 1024).unwrap();
        let canon = root.canonicalize().unwrap();

        assert_eq!(
            resolve_standalone_files_cwd(&mini, Some("home/user/proj")),
            canon.join("home/user/proj")
        );
        // Absent, missing, and non-directory cwds all land at home.
        for cwd in [None, Some("missing"), Some("home/user/f.txt")] {
            assert_eq!(
                resolve_standalone_files_cwd(&mini, cwd),
                canon.join("home/user"),
                "cwd {cwd:?} must fall back to the canonical home"
            );
        }
    }

    #[test]
    fn standalone_files_cwd_never_double_prefixes_an_absolute_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("home/user/proj")).unwrap();
        let mini =
            chan_workspace::MiniWorkspace::open(root, &root.join("home/user"), 1024).unwrap();
        let canon = root.canonicalize().unwrap();

        // A PTY reports its cwd absolute. The wire form is root-relative,
        // so the absolute form is refused and falls back to home; joining
        // it under the root would nest the root path inside itself.
        let absolute = canon.join("home/user/proj");
        let resolved = resolve_standalone_files_cwd(&mini, Some(absolute.to_str().unwrap()));
        assert_eq!(resolved, canon.join("home/user"));
        let doubled = canon.join(absolute.strip_prefix("/").expect("absolute test path"));
        assert_ne!(resolved, doubled, "no root-inside-root concatenation");
    }

    #[test]
    fn terminal_query_spawn_overrides_validate_and_ignore_reattach_metadata() {
        let query = TerminalQuery {
            command: Some("  sleep 5  ".into()),
            env: Some(r#"{"CHAN_AGENT":"codex","TOKEN":"a=b"}"#.into()),
            ..TerminalQuery::default()
        };
        let SpawnOverrides { command, env, .. } = terminal_query_spawn_overrides(&query).unwrap();
        assert_eq!(command.as_deref(), Some("sleep 5"));
        assert_eq!(env.get("CHAN_AGENT").map(String::as_str), Some("codex"));
        assert_eq!(env.get("TOKEN").map(String::as_str), Some("a=b"));

        assert!(terminal_query_spawn_overrides(&TerminalQuery {
            command: Some("   ".into()),
            ..TerminalQuery::default()
        })
        .unwrap_err()
        .contains("command is required"));
        assert!(terminal_query_spawn_overrides(&TerminalQuery {
            env: Some("not-json".into()),
            ..TerminalQuery::default()
        })
        .unwrap_err()
        .contains("invalid terminal env"));

        // A reattach carries no spawn identity: command, env AND profile are
        // all ignored, so reattaching cannot change the shell a live PTY is
        // already running. Note the deliberately invalid command/env here --
        // they must not even be validated on this path.
        let SpawnOverrides {
            command,
            env,
            profile,
        } = terminal_query_spawn_overrides(&TerminalQuery {
            session: Some("existing".into()),
            command: Some("   ".into()),
            env: Some("not-json".into()),
            profile: Some("git-bash".into()),
            ..TerminalQuery::default()
        })
        .unwrap();
        assert_eq!(command, None);
        assert!(env.is_empty());
        assert_eq!(profile, None);
    }

    #[test]
    fn profile_id_is_trimmed_and_blank_reads_as_absent() {
        let overrides = |profile: Option<&str>| {
            terminal_query_spawn_overrides(&TerminalQuery {
                profile: profile.map(str::to_string),
                ..TerminalQuery::default()
            })
            .unwrap()
            .profile
        };
        assert_eq!(overrides(Some("  git-bash  ")).as_deref(), Some("git-bash"));
        assert_eq!(overrides(Some("   ")), None);
        assert_eq!(overrides(Some("")), None);
        assert_eq!(overrides(None), None);
    }

    // Pins the server -> client `pong` bytes, mirroring ws.rs's
    // `pong_frame_is_the_pinned_wire_shape`: the SPA terminal transport's
    // read-deadline parses this exact object, so the shape must not drift.
    #[test]
    fn pong_frame_is_the_pinned_wire_shape() {
        assert_eq!(
            serde_json::to_string(&ServerFrame::Pong).unwrap(),
            r#"{"type":"pong"}"#
        );
    }

    struct TestTerminal {
        _registry: Registry,
        handle: AttachHandle,
    }

    impl TestTerminal {
        /// Run one drainer tick against this terminal's registry, the same
        /// call `Registry::spawn_drainer` makes on its interval.
        fn drain(&self) {
            self._registry.drain_writes();
        }

        fn spawn(
            cwd: std::path::PathBuf,
            size: PtySize,
            tab_name: Option<String>,
            mcp_socket_path: Option<std::path::PathBuf>,
        ) -> Self {
            Self::spawn_with_mcp_env(cwd, size, tab_name, mcp_socket_path, true)
        }

        fn spawn_with_mcp_env(
            cwd: std::path::PathBuf,
            size: PtySize,
            tab_name: Option<String>,
            mcp_socket_path: Option<std::path::PathBuf>,
            mcp_env: bool,
        ) -> Self {
            let registry = Registry::new(RegistryConfig {
                workspace_root: cwd,
                mcp_socket_path,
                control_socket: chan_library::terminal_sessions::ControlSocketEnv::Bound(
                    std::path::PathBuf::from("/tmp/chan-control-test.sock"),
                ),
                terminal: TerminalConfig::default(),
            });
            let handle = registry
                .create(CreateOptions {
                    size,
                    tab_name,
                    tab_group: None,
                    window_id: Some("window-test".into()),
                    mcp_env,
                    cwd: None,
                    command: None,
                    env: Default::default(),
                    profile: None,
                })
                .expect("spawn pty");
            Self {
                _registry: registry,
                handle,
            }
        }
    }

    // The Rich Prompt wire contract: an omitted agent means claude, a tagged
    // enqueue acks immediately with its queue position, and `prompt-delivered`
    // fires only once the drainer hands the message to the PTY.
    #[tokio::test]
    async fn prompt_frame_defaults_to_claude_and_delivers_only_on_drain() {
        let frame: ClientFrame =
            serde_json::from_str(r#"{"type":"prompt","data":"hi","id":"m1"}"#).expect("prompt");
        let ClientFrame::Prompt { data, agent, id } = frame else {
            panic!("expected a prompt frame");
        };
        assert_eq!(data, "hi");
        assert_eq!(agent, None, "the SPA may omit the agent");
        assert_eq!(id.as_deref(), Some("m1"));
        // The route's default: an omitted agent resolves to claude.
        let submit = SubmitAgent::from_agent_name(agent.as_deref().unwrap_or("claude"))
            .map(ResolvedSubmit::resolve)
            .expect("claude is a known agent");
        assert_eq!(submit.agent, SubmitAgent::Claude);

        let root = tempfile::TempDir::new().expect("temp workspace");
        let mut terminal = TestTerminal::spawn(
            root.path().to_path_buf(),
            PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
            Some("prompt-drain".into()),
            None,
        );

        assert_eq!(
            terminal
                .handle
                .enqueue_prompt(data, Some(submit), Some("m1".into())),
            Some(1),
            "a tagged enqueue acks with its 1-based message position"
        );
        assert_eq!(terminal.handle.queued_prompt_ids(), vec!["m1".to_string()]);
        assert_eq!(terminal.handle.queue_depth(), 1);
        // The shell has just rendered its prompt, so the agent is not idle and
        // a drain tick delivers nothing.
        terminal.drain();
        assert_eq!(
            terminal.handle.queue_depth(),
            1,
            "a busy session holds the message"
        );

        // Tick until the output goes quiet and the drainer delivers.
        let deadline = Instant::now() + PROBE_BUDGET;
        let mut delivered = None;
        while Instant::now() < deadline && delivered.is_none() {
            terminal.drain();
            while let Ok(event) = terminal.handle.rx.try_recv() {
                if let SessionEvent::PromptDelivered { id, depth } = event {
                    delivered = Some((id, depth));
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            delivered,
            Some(("m1".to_string(), 0)),
            "prompt-delivered fires on the drain, with the remaining depth"
        );
        assert_eq!(terminal.handle.queue_depth(), 0);
        assert!(
            terminal.handle.queued_prompt_ids().is_empty(),
            "a delivered message is no longer cancellable"
        );
        assert!(
            !terminal.handle.cancel_prompt("m1"),
            "recall after delivery is honestly refused"
        );
    }

    fn command_available(name: &str) -> bool {
        Command::new("sh")
            .arg("-lc")
            .arg(format!("command -v {name} >/dev/null 2>&1"))
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Well-known lock-file name (under the OS temp dir) for the
    /// cross-process FS-timing test gate. MUST stay identical to
    /// `chan_workspace::test_gate::GATE_FILE` and the copy in the indexer
    /// test module so every FS-timing test across both crates' separate
    /// test binaries contends on the same OS advisory lock.
    const FS_TIMING_GATE: &str = "chan-fs-timing-test.gate";

    /// Cross-process serial gate for the real-PTY shell-probe tests.
    /// Each spawns a real shell on a PTY, sends commands, and asserts on
    /// the shell's output. Correctness under load comes from the
    /// marker-window harvest (collect_marker_window: runtime-built
    /// markers, echo excluded); this gate keeps the probes from
    /// stacking real-shell load on each other and on the FS-timing
    /// tests, so they finish well inside PROBE_BUDGET.
    ///
    /// WHY a FILE lock and not a `static`/`tokio` Mutex: a `static` lock
    /// serializes only tests WITHIN this test binary, but `cargo test`
    /// runs each crate's test binary as a SEPARATE PROCESS concurrently,
    /// so these PTY tests still race chan-workspace's FS-watcher tests and
    /// this crate's indexer boot-walk tests for the CPU. An OS advisory
    /// lock on a well-known temp path spans process boundaries; opening
    /// the SAME `FS_TIMING_GATE` path here, in the indexer test module,
    /// and in chan-workspace (`crate::test_gate`) makes one named gate
    /// serialize the entire FS-timing class workspace-wide. The
    /// `std::fs::File` guard is `Send` (held across `.await` on the
    /// multi-thread runtime is fine) and releases on drop / process
    /// exit.
    pub(super) fn pty_test_lock() -> std::fs::File {
        let path = std::env::temp_dir().join(FS_TIMING_GATE);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .expect("open FS-timing test gate file");
        file.lock().expect("acquire FS-timing test gate");
        file
    }

    /// Wait budget for a real-PTY shell probe to emit its end marker. On
    /// an idle host the shell echoes the marker in well under a second,
    /// so this ceiling is never approached; it only governs the worst
    /// case under the full parallel suite, where shell scheduling slips
    /// by seconds. The cross-process `pty_test_lock` gate is the primary
    /// fix (it removes the competing FS-timing load); this budget is the
    /// backstop and should rarely be approached now.
    pub(super) const PROBE_BUDGET: Duration = Duration::from_secs(30);

    fn terminal_workspace_fixture() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<chan_workspace::Workspace>,
    ) {
        let cfg = tempfile::TempDir::new().expect("temp config");
        let root = tempfile::TempDir::new().expect("temp workspace");
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        (cfg, root, workspace)
    }

    #[test]
    fn client_frame_prompt_decodes_with_optional_agent_and_id() {
        // The Rich Prompt contract: { type: "prompt", data, agent?, id? }.
        // A Rust rename of the tag / fields would break the bubble's wire at
        // runtime with a green build, so pin the decode.
        let tagged: ClientFrame =
            serde_json::from_str(r#"{"type":"prompt","data":"hi","agent":"codex","id":"u-1"}"#)
                .unwrap();
        match tagged {
            ClientFrame::Prompt { data, agent, id } => {
                assert_eq!(data, "hi");
                assert_eq!(agent.as_deref(), Some("codex"));
                assert_eq!(id.as_deref(), Some("u-1"));
            }
            other => panic!("expected Prompt, got {other:?}"),
        }
        // agent and id omitted -> None (chord defaults to claude; no id
        // means legacy fire-and-forget: no ack, no delivered event -- the
        // team orchestrator's lead-identity prompt depends on this).
        let bare: ClientFrame = serde_json::from_str(r#"{"type":"prompt","data":"yo"}"#).unwrap();
        match bare {
            ClientFrame::Prompt { data, agent, id } => {
                assert_eq!(data, "yo");
                assert!(agent.is_none());
                assert!(id.is_none());
            }
            other => panic!("expected Prompt, got {other:?}"),
        }
    }

    #[test]
    fn server_frame_queue_wire_shapes() {
        // The SPA's frame handler switches on these exact tags + field
        // names; a Rust rename would break the wire at runtime with a green
        // build, so pin the serialized JSON byte-for-byte.
        let ack_queued = ServerFrame::PromptAck {
            id: "u-1".into(),
            queued: true,
            depth: 2,
        };
        assert_eq!(
            serde_json::to_string(&ack_queued).unwrap(),
            r#"{"type":"prompt-ack","id":"u-1","queued":true,"depth":2}"#
        );
        let ack_rejected = ServerFrame::PromptAck {
            id: "u-2".into(),
            queued: false,
            depth: 100,
        };
        assert_eq!(
            serde_json::to_string(&ack_rejected).unwrap(),
            r#"{"type":"prompt-ack","id":"u-2","queued":false,"depth":100}"#
        );
        let delivered = ServerFrame::PromptDelivered {
            id: "u-1".into(),
            depth: 1,
        };
        assert_eq!(
            serde_json::to_string(&delivered).unwrap(),
            r#"{"type":"prompt-delivered","id":"u-1","depth":1}"#
        );
        let queue = ServerFrame::Queue { depth: 3 };
        assert_eq!(
            serde_json::to_string(&queue).unwrap(),
            r#"{"type":"queue","depth":3}"#
        );
        let session = ServerFrame::Session {
            id: "abc".into(),
            pty: None,
            name: Some("live".into()),
            group: "group".into(),
            spawn_name: Some("spawn".into()),
            spawn_group: Some("spawn-group".into()),
            seq: 7,
            generation: 3,
            missed_bytes: 2,
            replay_bytes: 7,
            replay_screen: Some(TerminalScreen::Alternate),
            ack_window: None,
            bytes_since_focus: 0,
            queue_depth: 2,
            queued_prompt_ids: vec!["u-1".into(), "u-2".into()],
            program: Box::default(),
            program_status: Arc::new(ProgramStatusSnapshot::default()),
            tmux_consent: Arc::new(TmuxConsentSnapshot::default()),
            tmux_pane: None,
            submit_agent: Some("opencode"),
        };
        assert_eq!(
            serde_json::to_string(&session).unwrap(),
            r#"{"type":"session","id":"abc","name":"live","group":"group","spawn_name":"spawn","spawn_group":"spawn-group","seq":7,"generation":3,"missed_bytes":2,"replay_bytes":7,"replay_screen":"alternate","bytes_since_focus":0,"queue_depth":2,"queued_prompt_ids":["u-1","u-2"],"program":{"title":null,"command":null},"program_status":{"revision":0,"records":[]},"tmux_consent":{"revision":0},"submit_agent":"opencode"}"#
        );
        // Empty list still serializes as `[]` (always present; the SPA can
        // assume the field exists -- pre-release, no back-compat).
        let session_empty = ServerFrame::Session {
            id: "abc".into(),
            pty: None,
            name: None,
            group: "default".into(),
            spawn_name: None,
            spawn_group: None,
            seq: 0,
            generation: 0,
            missed_bytes: 0,
            replay_bytes: 0,
            replay_screen: None,
            ack_window: None,
            bytes_since_focus: 0,
            queue_depth: 0,
            queued_prompt_ids: vec![],
            program: Box::default(),
            program_status: Arc::new(ProgramStatusSnapshot::default()),
            tmux_consent: Arc::new(TmuxConsentSnapshot::default()),
            tmux_pane: None,
            submit_agent: None,
        };
        assert_eq!(
            serde_json::to_string(&session_empty).unwrap(),
            r#"{"type":"session","id":"abc","name":null,"group":"default","spawn_name":null,"spawn_group":null,"seq":0,"generation":0,"missed_bytes":0,"replay_bytes":0,"bytes_since_focus":0,"queue_depth":0,"queued_prompt_ids":[],"program":{"title":null,"command":null},"program_status":{"revision":0,"records":[]},"tmux_consent":{"revision":0}}"#
        );
        // cancel-prompt decode (client→server) -- pin the tag + field so a
        // rename can't silently break the SPA wire with a green build.
        let cancel: ClientFrame =
            serde_json::from_str(r#"{"type":"cancel-prompt","id":"u-1"}"#).unwrap();
        match cancel {
            ClientFrame::CancelPrompt { id } => assert_eq!(id, "u-1"),
            other => panic!("expected CancelPrompt, got {other:?}"),
        }
        // prompt-cancelled serialize (server→client ack).
        let cancelled = ServerFrame::PromptCancelled {
            id: "u-1".into(),
            removed: true,
        };
        assert_eq!(
            serde_json::to_string(&cancelled).unwrap(),
            r#"{"type":"prompt-cancelled","id":"u-1","removed":true}"#
        );
    }

    fn create_identity_session(
        command: &str,
        chan_agent: Option<&str>,
    ) -> (Arc<crate::state::AppState>, AttachHandle) {
        let state = crate::state::test_support::make_test_state(false);
        let mut env = BTreeMap::new();
        if let Some(agent) = chan_agent {
            env.insert("CHAN_AGENT".into(), agent.into());
        }
        let handle = state
            .terminal_sessions
            .create(CreateOptions {
                size: PtySize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: Some("@@Identity".into()),
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some(command.into()),
                env,
                profile: None,
            })
            .expect("spawn identity session");
        (state, handle)
    }

    fn frame_submit_agent(handle: &AttachHandle) -> Option<String> {
        serde_json::to_value(session_frame(handle))
            .expect("serialize session frame")
            .get("submit_agent")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    }

    #[test]
    fn session_frame_reports_command_and_environment_derived_opencode() {
        let (command_state, command_handle) =
            create_identity_session("sleep 5 # opencode-ai", None);
        assert_eq!(
            frame_submit_agent(&command_handle).as_deref(),
            Some("opencode")
        );
        command_state
            .terminal_sessions
            .close(command_handle.id(), CloseReason::Explicit);

        let (env_state, env_handle) = create_identity_session("sleep 5", Some("OpenCode"));
        assert_eq!(frame_submit_agent(&env_handle).as_deref(), Some("opencode"));
        env_state
            .terminal_sessions
            .close(env_handle.id(), CloseReason::Explicit);
    }

    #[test]
    fn websocket_spawn_overrides_derive_agent_for_an_unrecognised_launcher() {
        let query = TerminalQuery {
            command: Some("sleep 5".into()),
            env: Some(r#"{"CHAN_AGENT":"codex"}"#.into()),
            ..TerminalQuery::default()
        };
        let SpawnOverrides { command, env, .. } = terminal_query_spawn_overrides(&query).unwrap();
        let state = crate::state::test_support::make_test_state(false);
        let forced = state
            .terminal_sessions
            .create(CreateOptions {
                size: pty_size(None, None),
                tab_name: Some("forced".into()),
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command,
                env,
                profile: None,
            })
            .unwrap();
        assert_eq!(frame_submit_agent(&forced).as_deref(), Some("codex"));
        let summary = state
            .terminal_sessions
            .session_summaries()
            .into_iter()
            .find(|summary| summary.session_id == forced.id())
            .unwrap();
        assert_eq!(summary.agent, Some(SubmitAgent::Codex));
        let submitted = state.terminal_sessions.enqueue_write_matching(
            Some("forced"),
            None,
            "poke",
            Some(SubmitAgent::Codex),
        );
        assert_eq!(submitted.queued, 1);
        assert_eq!(submitted.position, Some(1));
        assert!(
            submitted.diverged.is_empty(),
            "matching submit must apply its chord"
        );

        let command_query = TerminalQuery {
            command: Some("sleep 5 # claude".into()),
            ..TerminalQuery::default()
        };
        let SpawnOverrides { command, env, .. } =
            terminal_query_spawn_overrides(&command_query).unwrap();
        let command_derived = state
            .terminal_sessions
            .create(CreateOptions {
                size: pty_size(None, None),
                tab_name: Some("command-derived".into()),
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command,
                env,
                profile: None,
            })
            .unwrap();
        assert_eq!(
            frame_submit_agent(&command_derived).as_deref(),
            Some("claude")
        );

        let plain = state
            .terminal_sessions
            .create(CreateOptions {
                size: pty_size(None, None),
                tab_name: Some("plain".into()),
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: None,
                env: BTreeMap::new(),
                profile: None,
            })
            .unwrap();
        assert_eq!(frame_submit_agent(&plain), None);
        let summary = state
            .terminal_sessions
            .session_summaries()
            .into_iter()
            .find(|summary| summary.session_id == plain.id())
            .unwrap();
        assert_eq!(summary.agent, None);
        let refused = state.terminal_sessions.enqueue_write_matching(
            Some("plain"),
            None,
            "poke",
            Some(SubmitAgent::Codex),
        );
        assert_eq!(refused.queued, 1);
        assert_eq!(refused.diverged.len(), 1, "a shell gets no forced chord");
        state.terminal_sessions.close_all(CloseReason::Explicit);
    }

    #[test]
    fn session_frame_omits_unknown_agent_and_resyncs_restarted_identity() {
        let (state, shell_handle) = create_identity_session("sleep 5", None);
        assert_eq!(frame_submit_agent(&shell_handle), None);
        state
            .terminal_sessions
            .close(shell_handle.id(), CloseReason::Explicit);

        let (state, initial) = create_identity_session("sleep 5 # claude", None);
        let id = initial.id().to_string();
        assert_eq!(frame_submit_agent(&initial).as_deref(), Some("claude"));
        state
            .terminal_sessions
            .restart(
                &id,
                RestartOverrides {
                    command: Some("sleep 5 # opencode".into()),
                    ..RestartOverrides::default()
                },
            )
            .expect("restart identity session");
        let restarted = state
            .terminal_sessions
            .attach(&id, Some(0))
            .expect("attach restarted session");
        assert_eq!(frame_submit_agent(&restarted).as_deref(), Some("opencode"));
        let reattached = state
            .terminal_sessions
            .attach(&id, Some(0))
            .expect("reattach restarted session");
        assert_eq!(frame_submit_agent(&reattached).as_deref(), Some("opencode"));
        state.terminal_sessions.close(&id, CloseReason::Explicit);
    }

    #[test]
    fn client_frame_set_broadcast_decodes() {
        // The broadcast toggle-sync contract: { type: "set-broadcast", on }.
        // A Rust rename of the tag / field would break the SPA's wire at
        // runtime with a green build, so pin the decode.
        let on: ClientFrame =
            serde_json::from_str(r#"{"type":"set-broadcast","on":true}"#).unwrap();
        match on {
            ClientFrame::SetBroadcast { on } => assert!(on),
            other => panic!("expected SetBroadcast, got {other:?}"),
        }
        let off: ClientFrame =
            serde_json::from_str(r#"{"type":"set-broadcast","on":false}"#).unwrap();
        match off {
            ClientFrame::SetBroadcast { on } => assert!(!on),
            other => panic!("expected SetBroadcast, got {other:?}"),
        }
    }

    fn assert_binary_input_encoding(kind: &str) {
        for (binary, expected) in [
            (None, &b"\x1b[M \xc2\xbf\xc3\xa4"[..]),
            (Some(false), &b"\x1b[M \xc2\xbf\xc3\xa4"[..]),
            (Some(true), &b"\x1b[M \xbf\xe4"[..]),
        ] {
            let mut wire = serde_json::json!({ "type": kind, "data": "\u{1b}[M \u{bf}\u{e4}" });
            if let Some(binary) = binary {
                wire["binary"] = serde_json::json!(binary);
            }
            let frame: ClientFrame = serde_json::from_value(wire).expect("decode input frame");
            let bytes = client_input_bytes(&frame).expect("byte-valued input is accepted");
            assert_eq!(bytes.as_ref(), expected, "{kind} binary={binary:?} bytes");
        }
    }

    #[test]
    fn client_binary_input_bytes() {
        assert_binary_input_encoding("input");
    }

    #[test]
    fn client_binary_broadcast_bytes() {
        assert_binary_input_encoding("broadcast-input");
    }

    #[test]
    fn client_binary_input_rejects_non_byte_characters() {
        for kind in ["input", "broadcast-input"] {
            let frame: ClientFrame = serde_json::from_value(serde_json::json!({
                "type": kind, "data": "A\u{100}", "binary": true,
            }))
            .unwrap();
            assert!(
                client_input_bytes(&frame).is_none(),
                "{kind} refuses U+0100"
            );
            let text: ClientFrame = serde_json::from_value(serde_json::json!({
                "type": kind, "data": "A\u{100}", "binary": false,
            }))
            .unwrap();
            assert_eq!(client_input_bytes(&text).unwrap().as_ref(), b"A\xc4\x80");
        }
    }

    #[test]
    fn terminal_rename_frames_pin_the_atomic_wire_contract() {
        let proposed: ClientFrame =
            serde_json::from_str(r#"{"type":"rename","name":"requested","group":"workers"}"#)
                .unwrap();
        match proposed {
            ClientFrame::Rename { name, group } => {
                assert_eq!(name, "requested");
                assert_eq!(group.as_deref(), Some("workers"));
            }
            other => panic!("expected Rename, got {other:?}"),
        }
        assert_eq!(
            serde_json::to_string(&ServerFrame::Renamed {
                name: "settled-2".into(),
                group: "workers".into(),
            })
            .unwrap(),
            r#"{"type":"renamed","name":"settled-2","group":"workers"}"#
        );
        assert_eq!(
            serde_json::to_string(&ServerFrame::RenameFailed {
                message: "terminal name is required".into(),
            })
            .unwrap(),
            r#"{"type":"rename_failed","message":"terminal name is required"}"#
        );
    }

    #[test]
    fn terminal_rename_ack_uses_settled_pair_and_failure_preserves_live_metadata() {
        let state = crate::state::test_support::make_test_state(false);
        let create = |name: &str| CreateOptions {
            size: pty_size(None, None),
            tab_name: Some(name.into()),
            tab_group: None,
            window_id: None,
            mcp_env: false,
            cwd: None,
            command: Some("sleep 5".into()),
            env: Default::default(),
            profile: None,
        };
        let first = state.terminal_sessions.create(create("taken")).unwrap();
        let second = state.terminal_sessions.create(create("other")).unwrap();

        let settled = rename_terminal_session(
            &state.terminal_sessions,
            second.id(),
            " taken ",
            Some(" workers "),
        )
        .unwrap();
        assert_eq!(settled.name.as_deref(), Some("taken-2"));
        assert_eq!(settled.group, "workers");
        let roster = state.terminal_sessions.roster();
        let entry = roster.iter().find(|entry| entry.id == second.id()).unwrap();
        assert_eq!(entry.tab_name.as_deref(), Some("taken-2"));
        assert_eq!(entry.tab_group, "workers");

        assert_eq!(
            rename_terminal_session(&state.terminal_sessions, second.id(), " ", None),
            Err("terminal name is required".to_string())
        );
        assert_eq!(second.live_metadata(), settled);
        assert_eq!(
            rename_terminal_session(&state.terminal_sessions, "missing", "name", None),
            Err("terminal session is no longer live".to_string())
        );
        state.terminal_sessions.close_all(CloseReason::Shutdown);
        drop(first);
    }

    #[test]
    fn reattach_prelude_ignores_query_metadata_and_returns_live_and_spawn_pairs() {
        let (state, initial) = create_identity_session("sleep 5", None);
        let id = initial.id().to_string();
        state
            .terminal_sessions
            .update_live_metadata(&id, "live-name".into(), Some("live-group".into()))
            .unwrap();
        let attached = state
            .terminal_sessions
            .get_or_create_for_ws(
                Some(&id),
                Some(0),
                CreateOptions {
                    size: pty_size(None, None),
                    tab_name: Some("query-must-not-win".into()),
                    tab_group: Some("query-group".into()),
                    window_id: None,
                    mcp_env: false,
                    cwd: None,
                    command: None,
                    env: Default::default(),
                    profile: None,
                },
                TerminalPlacement::default(),
                None,
                None,
            )
            .unwrap();
        let frame = serde_json::to_value(session_frame(&attached)).unwrap();
        assert_eq!(frame["name"], "live-name");
        assert_eq!(frame["group"], "live-group");
        assert_eq!(frame["spawn_name"], "@@Identity");
        assert_eq!(frame["spawn_group"], "default");
        state.terminal_sessions.close(&id, CloseReason::Explicit);
    }

    #[tokio::test]
    async fn set_terminal_broadcast_emits_window_command_to_owning_window() {
        // The cross-window toggle routes a `terminal_broadcast` window-command
        // to the session's owning window over the `/ws` bus. Pin the wire
        // shape the SPA's handleWindowCommand decodes.
        let state = crate::state::test_support::make_test_state(false);
        let handle = state
            .terminal_sessions
            .create(CreateOptions {
                size: pty_size(None, None),
                tab_name: Some("Term".into()),
                tab_group: None,
                window_id: Some("win-7".into()),
                mcp_env: false,
                cwd: None,
                command: Some("sleep 5".into()),
                env: Default::default(),
                profile: None,
            })
            .expect("spawn");
        let session = handle.id().to_string();
        let mut rx = state.events_tx.subscribe();

        let resp = api_set_terminal_broadcast(
            State(state.clone()),
            AxumPath(session.clone()),
            Ok(Json(SetBroadcastBody { on: true })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let raw = rx.try_recv().expect("window_command frame emitted");
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["type"], "window_command");
        assert_eq!(v["window_id"], "win-7");
        assert_eq!(v["command"], "terminal_broadcast");
        assert_eq!(v["session_id"], session);
        assert_eq!(v["on"], true);
        // The pump reads the target off the frame's fixed prefix; a frame it
        // cannot address goes to every socket instead of the owning window.
        assert_eq!(
            crate::routes::ws::window_command_target(&raw),
            Some("win-7"),
            "frame is not addressed to the owning window: {raw}"
        );

        state
            .terminal_sessions
            .close(&session, CloseReason::Explicit);
    }

    #[tokio::test]
    async fn set_terminal_broadcast_404_for_missing_session() {
        let state = crate::state::test_support::make_test_state(false);
        let resp = api_set_terminal_broadcast(
            State(state),
            AxumPath("nope".into()),
            Ok(Json(SetBroadcastBody { on: true })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn resolve_terminal_cwd_allows_workspace_relative_directory() {
        let (_cfg, root, workspace) = terminal_workspace_fixture();
        fs::create_dir_all(root.path().join("notes/work")).expect("create dir");

        let cwd = resolve_terminal_cwd(&workspace, Some("notes/work"))
            .expect("valid cwd")
            .expect("cwd set");

        assert_eq!(cwd, root.path().canonicalize().unwrap().join("notes/work"));
    }

    #[test]
    fn resolve_terminal_cwd_does_not_alias_a_sidecar_draft() {
        let (_cfg, root, workspace) = terminal_workspace_fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        assert!(resolve_terminal_cwd(&workspace, Some(".Drafts/untitled-1")).is_err());
        fs::create_dir_all(root.path().join(".Drafts/untitled-1")).unwrap();

        let cwd = resolve_terminal_cwd(&workspace, Some(".Drafts/untitled-1"))
            .expect("valid cwd")
            .expect("cwd set");

        assert_eq!(
            cwd,
            root.path()
                .canonicalize()
                .unwrap()
                .join(".Drafts/untitled-1")
        );
        assert_ne!(cwd, workspace.drafts_dir().join("untitled-1"));
        assert_eq!(
            workspace.physical_path_to_virtual(&cwd),
            Some(".Drafts/untitled-1".to_string())
        );

        let (cwd_abs, cwd_rel) = terminal_cwd_payload(Some(&workspace), Some(cwd.clone()));
        assert!(cwd_abs
            .as_deref()
            .is_some_and(|path| path.ends_with("untitled-1")));
        assert_eq!(cwd_rel.as_deref(), Some(".Drafts/untitled-1"));

        // Workspace-less tenant: absolute cwd, no virtual rel.
        let (cwd_abs_nw, cwd_rel_nw) = terminal_cwd_payload(None, Some(cwd));
        assert!(cwd_abs_nw.is_some());
        assert_eq!(cwd_rel_nw, None);
    }

    #[test]
    fn terminal_cwd_payload_preserves_root_outside_and_missing_cases() {
        let (_cfg, root, workspace) = terminal_workspace_fixture();
        let root_canon = root.path().canonicalize().expect("canonical root");
        let outside = tempfile::TempDir::new().expect("outside directory");
        let outside_canon = outside.path().canonicalize().expect("canonical outside");

        let (root_abs, root_rel) = terminal_cwd_payload(Some(&workspace), Some(root_canon.clone()));
        let root_wire = path_to_wire(root_canon);
        assert_eq!(root_abs.as_deref(), Some(root_wire.as_str()));
        assert_eq!(root_rel.as_deref(), Some(""));

        let (outside_abs, outside_rel) =
            terminal_cwd_payload(Some(&workspace), Some(outside_canon.clone()));
        let outside_wire = path_to_wire(outside_canon);
        assert_eq!(outside_abs.as_deref(), Some(outside_wire.as_str()));
        assert_eq!(outside_rel, None);

        let missing = workspace.root().join("removed-cwd");
        assert!(!missing.exists());
        let (missing_abs, missing_rel) =
            terminal_cwd_payload(Some(&workspace), Some(missing.clone()));
        let missing_wire = path_to_wire(missing);
        assert_eq!(missing_abs.as_deref(), Some(missing_wire.as_str()));
        assert_eq!(missing_rel.as_deref(), Some("removed-cwd"));

        assert_eq!(terminal_cwd_payload(Some(&workspace), None), (None, None));
    }

    #[test]
    fn terminal_cwd_frames_preserve_wire_shape() {
        let ready = ServerFrame::Ready {
            cols: 80,
            rows: 24,
            cwd: Some("/workspace".into()),
            cwd_rel: Some(String::new()),
        };
        assert_eq!(
            serde_json::to_string(&ready).unwrap(),
            r#"{"type":"ready","cols":80,"rows":24,"cwd":"/workspace","cwd_rel":""}"#
        );

        let missing = ServerFrame::Cwd {
            cwd: None,
            cwd_rel: None,
        };
        assert_eq!(
            serde_json::to_string(&missing).unwrap(),
            r#"{"type":"cwd"}"#
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cwd_lookup_and_mapping_do_not_block_the_async_worker() {
        let (_cfg, root, workspace) = terminal_workspace_fixture();
        let cwd = root.path().canonicalize().expect("canonical root");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (progress_tx, progress_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mapping_entered = Arc::new(tokio::sync::Notify::new());
        let mapping_entered_for_hook = Arc::clone(&mapping_entered);

        let observer = std::thread::spawn(move || {
            entered_rx.recv().expect("mapping hook entered");
            let progressed = progress_rx.recv_timeout(Duration::from_secs(2)).is_ok();
            release_tx.send(()).expect("release mapping hook");
            progressed
        });

        let (payload, ()) = tokio::join!(
            terminal_cwd_payload_blocking_with_hook(
                Some(workspace),
                move || Some(cwd),
                move || {
                    entered_tx.send(()).expect("announce mapping hook");
                    mapping_entered_for_hook.notify_one();
                    release_rx.recv().expect("mapping hook release");
                },
            ),
            async move {
                mapping_entered.notified().await;
                let _ = progress_tx.send(());
            }
        );

        assert_eq!(payload.1.as_deref(), Some(""));
        assert!(
            observer.join().expect("observer thread"),
            "the async worker stalled while cwd mapping ran"
        );
    }

    #[test]
    fn resolve_terminal_cwd_rejects_escape_and_files() {
        let (_cfg, root, workspace) = terminal_workspace_fixture();
        fs::create_dir_all(root.path().join("notes")).expect("create dir");
        fs::write(root.path().join("notes/today.md"), "x").expect("create file");

        assert!(resolve_terminal_cwd(&workspace, Some("../outside")).is_err());
        assert!(resolve_terminal_cwd(&workspace, Some("notes/today.md")).is_err());
    }

    #[test]
    fn resolve_terminal_cwd_refuses_a_missing_workspace_root() {
        let (_cfg, root, workspace) = terminal_workspace_fixture();
        let root_path = root.path().to_path_buf();
        fs::remove_dir_all(&root_path).expect("remove harness-owned workspace");

        let error = resolve_terminal_cwd(&workspace, None)
            .expect_err("a new terminal must not start after root deletion");
        assert!(
            error.contains("workspace root does not exist"),
            "unexpected terminal error: {error}"
        );
        assert!(!root_path.exists(), "terminal cwd check recreated the root");
    }

    async fn response_json(response: Response) -> serde_json::Value {
        let (parts, body) = response.into_parts();
        assert!(
            parts.status.is_success(),
            "response was not success: {}",
            parts.status
        );
        let bytes = to_bytes(body, 8192).await.expect("read body");
        serde_json::from_slice(&bytes).expect("response json")
    }

    fn create_terminal_body(command: &str) -> CreateTerminalBody {
        CreateTerminalBody {
            name: "@@Spawned".into(),
            command: command.into(),
            env: BTreeMap::new(),
            group: None,
            window_id: None,
            profile: None,
        }
    }

    #[test]
    fn validate_terminal_env_rejects_bad_keys_and_values() {
        let mut env = BTreeMap::new();
        env.insert("OK".into(), "1".into());
        assert!(validate_terminal_env(&env, None).is_ok());
        env.insert("BAD=KEY".into(), "x".into());
        assert!(validate_terminal_env(&env, None).is_err());

        let mut env = BTreeMap::new();
        env.insert("BAD_VALUE".into(), "x\0y".into());
        assert!(validate_terminal_env(&env, None).is_err());

        // A key chan sets for itself at spawn would be overwritten, so a
        // request that sets one is refused, naming it.
        for key in [
            "CHAN",
            "CHAN_TERMINAL",
            "CHAN_TAB_NAME",
            "CHAN_TAB_GROUP",
            "CHAN_WINDOW_ID",
            "CHAN_CONTROL_SOCKET",
            "CHAN_WORKSPACE_PATH",
            "CHAN_WORKSPACE_NAME",
            "CHAN_MCP_SERVER_NAME",
            "CHAN_MCP_SOCKET",
            "CHAN_MCP_COMMAND",
            "CHAN_MCP_COMMAND_JSON",
            "CHAN_MCP_SERVER_JSON",
        ] {
            let env = BTreeMap::from([(key.to_string(), "caller".to_string())]);
            let refused = validate_terminal_env(&env, Some("@@Lead"))
                .expect_err(&format!("{key} is chan's own and must be refused"));
            assert!(refused.contains(key), "{key}: {refused}");
            assert!(refused.contains("chan's own"), "{key}: {refused}");
            let flag = match key {
                "CHAN_TAB_NAME" => Some("--tab-name"),
                "CHAN_TAB_GROUP" => Some("--tab-group"),
                _ => None,
            };
            assert_eq!(
                flag.is_some_and(|flag| refused.contains(flag)),
                flag.is_some(),
                "{key}: {refused}"
            );
        }
        // Every other key reaches the child, a caller-set CHAN_ key included.
        let env = BTreeMap::from([
            ("CHAN_AGENT".to_string(), "codex".to_string()),
            ("CHAN_HOME".to_string(), "/tmp/chan-home".to_string()),
            ("TERM".to_string(), "dumb".to_string()),
            ("NO_COLOR".to_string(), "1".to_string()),
        ]);
        assert!(validate_terminal_env(&env, None).is_ok());

        // The SPA's team launch restates the member's handle as
        // CHAN_TAB_NAME beside the same `name`: chan sets that very value,
        // so it is accepted. Any other value is refused like the rest.
        let spa = BTreeMap::from([("CHAN_TAB_NAME".to_string(), "@@Lead".to_string())]);
        assert!(validate_terminal_env(&spa, Some("@@Lead")).is_ok());
        let refused = validate_terminal_env(&spa, Some("@@Worker"))
            .expect_err("a CHAN_TAB_NAME other than the tab name is refused");
        assert!(refused.contains("CHAN_TAB_NAME"), "{refused}");
        assert!(validate_terminal_env(&spa, None).is_err());
    }

    // A restatement compares as chan exports the name, trimmed: the SPA does
    // not trim a member's handle, the create route passes the trimmed name
    // and a team config the handle as typed.
    #[test]
    fn a_restated_tab_name_compares_as_chan_exports_it() {
        let spaced = BTreeMap::from([("CHAN_TAB_NAME".to_string(), "@@Lead ".to_string())]);
        assert!(validate_terminal_env(&spaced, Some("@@Lead")).is_ok());
        assert!(validate_terminal_env(&spaced, Some("@@Lead ")).is_ok());
        let trimmed = BTreeMap::from([("CHAN_TAB_NAME".to_string(), "@@Lead".to_string())]);
        assert!(validate_terminal_env(&trimmed, Some(" @@Lead")).is_ok());
        assert!(validate_terminal_env(&spaced, Some("@@Worker")).is_err());
    }

    #[tokio::test]
    async fn api_create_terminal_spawns_command_and_returns_session() {
        let state = crate::state::test_support::make_test_state(false);
        let response = api_create_terminal(
            State(state.clone()),
            Ok(Json(create_terminal_body("printf 'hi from spawn\\n'"))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);

        let body = response_json(response).await;
        assert_eq!(body["tab_label"], "@@Spawned");
        let session = body["session"].as_str().expect("session id");
        let mut handle = state
            .terminal_sessions
            .attach(session, Some(0))
            .expect("spawned session");
        let out = collect_until(&mut handle, "hi from spawn", PROBE_BUDGET).await;
        assert!(out.contains("hi from spawn"), "missing output: {out:?}");
        state
            .terminal_sessions
            .close(session, CloseReason::Explicit);
    }

    #[tokio::test]
    async fn api_create_terminal_returns_the_registry_settled_name() {
        let state = crate::state::test_support::make_test_state(false);
        let first = api_create_terminal(
            State(state.clone()),
            Ok(Json(create_terminal_body("sleep 5"))),
        )
        .await;
        let first = response_json(first).await;
        assert_eq!(first["tab_label"], "@@Spawned");

        let second = api_create_terminal(
            State(state.clone()),
            Ok(Json(create_terminal_body("sleep 5"))),
        )
        .await;
        let second = response_json(second).await;
        assert_eq!(second["tab_label"], "@@Spawned-2");
        state.terminal_sessions.close_all(CloseReason::Shutdown);
    }

    #[tokio::test]
    async fn api_create_terminal_joins_the_requested_group() {
        // The Team Work bootstrap spawns each team terminal with a group;
        // it must land on the session's registry tab_group (and so
        // $CHAN_TAB_GROUP + cs terminal list grouping).
        let state = crate::state::test_support::make_test_state(false);
        let mut body = create_terminal_body("sleep 1");
        body.group = Some("team-x".into());
        let response = api_create_terminal(State(state.clone()), Ok(Json(body))).await;
        assert_eq!(response.status(), StatusCode::CREATED);

        let summaries = state.terminal_sessions.session_summaries();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].tab_group, "team-x");
        state
            .terminal_sessions
            .close(&summaries[0].session_id, CloseReason::Explicit);
    }

    #[tokio::test]
    async fn api_create_terminal_rejects_missing_command() {
        let state = crate::state::test_support::make_test_state(false);
        let response = api_create_terminal(
            State(state),
            Ok(Json(CreateTerminalBody {
                name: "@@Spawned".into(),
                command: " ".into(),
                env: BTreeMap::new(),
                group: None,
                window_id: None,
                profile: None,
            })),
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn terminal_control_endpoints_return_not_found_for_missing_session() {
        let state = crate::state::test_support::make_test_state(false);

        let restart =
            api_restart_terminal(State(state.clone()), AxumPath("missing".into()), None).await;
        let delete = api_delete_terminal(State(state), AxumPath("missing".into())).await;

        assert_eq!(restart.status(), StatusCode::NOT_FOUND);
        assert_eq!(delete.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn api_restart_terminal_respawns_same_session_command() {
        let state = crate::state::test_support::make_test_state(false);
        let mut body = create_terminal_body("printf \"restart-$CHAN_TEST_RESTART\\n\"; sleep 1");
        body.env.insert("CHAN_TEST_RESTART".into(), "one".into());
        let response = api_create_terminal(State(state.clone()), Ok(Json(body))).await;
        let json = response_json(response).await;
        let session = json["session"].as_str().expect("session id").to_string();
        let mut handle = state
            .terminal_sessions
            .attach(&session, Some(0))
            .expect("spawned session");
        let out = collect_until(&mut handle, "restart-one", PROBE_BUDGET).await;
        assert!(out.contains("restart-one"), "missing first output: {out:?}");

        let response =
            api_restart_terminal(State(state.clone()), AxumPath(session.clone()), None).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let mut restarted = state
            .terminal_sessions
            .attach(&session, Some(0))
            .expect("restarted session");
        let out = collect_until(&mut restarted, "restart-one", PROBE_BUDGET).await;
        assert!(
            out.contains("restart-one"),
            "missing restarted output: {out:?}"
        );
        state
            .terminal_sessions
            .close(&session, CloseReason::Explicit);
    }

    // A restart's env reaches the same spawn as a create's, so a key chan
    // sets for itself is refused there too, while a CHAN_TAB_NAME that
    // restates the restart's name is accepted.
    #[tokio::test]
    async fn api_restart_terminal_refuses_a_chan_key_in_its_env() {
        let state = crate::state::test_support::make_test_state(false);
        let response = api_create_terminal(
            State(state.clone()),
            Ok(Json(create_terminal_body("sleep 5"))),
        )
        .await;
        let json = response_json(response).await;
        let session = json["session"].as_str().expect("session id").to_string();
        let restart = |value: &str| RestartTerminalBody {
            name: Some("@@Second".into()),
            group: None,
            window_id: None,
            command: None,
            env: Some(BTreeMap::from([(
                "CHAN_TAB_NAME".to_string(),
                value.to_string(),
            )])),
            profile: None,
        };

        let response = api_restart_terminal(
            State(state.clone()),
            AxumPath(session.clone()),
            Some(Json(restart("@@Other"))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = api_restart_terminal(
            State(state.clone()),
            AxumPath(session.clone()),
            Some(Json(restart("@@Second"))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        state
            .terminal_sessions
            .close(&session, CloseReason::Explicit);
    }

    #[tokio::test]
    async fn api_restart_terminal_updates_chan_tab_name_env() {
        let state = crate::state::test_support::make_test_state(false);
        let mut body =
            create_terminal_body("printf '<CHAN_TAB_NAME=%s>\\n' \"$CHAN_TAB_NAME\"; sleep 1");
        body.name = "@@First".into();
        let response = api_create_terminal(State(state.clone()), Ok(Json(body))).await;
        let json = response_json(response).await;
        let session = json["session"].as_str().expect("session id").to_string();
        let mut handle = state
            .terminal_sessions
            .attach(&session, Some(0))
            .expect("spawned session");
        let out = collect_until(&mut handle, "<CHAN_TAB_NAME=@@First>", PROBE_BUDGET).await;
        assert!(
            out.contains("<CHAN_TAB_NAME=@@First>"),
            "missing first tab name: {out:?}"
        );

        let response = api_restart_terminal(
            State(state.clone()),
            AxumPath(session.clone()),
            Some(Json(RestartTerminalBody {
                name: Some("@@Second".into()),
                group: None,
                window_id: None,
                command: None,
                env: None,
                profile: None,
            })),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let mut restarted = state
            .terminal_sessions
            .attach(&session, Some(0))
            .expect("restarted session");
        let out = collect_until(&mut restarted, "<CHAN_TAB_NAME=@@Second>", PROBE_BUDGET).await;
        assert!(
            out.contains("<CHAN_TAB_NAME=@@Second>"),
            "missing restarted tab name: {out:?}"
        );
        state
            .terminal_sessions
            .close(&session, CloseReason::Explicit);
    }

    #[tokio::test]
    async fn api_delete_terminal_closes_session() {
        let state = crate::state::test_support::make_test_state(false);
        let response = api_create_terminal(
            State(state.clone()),
            Ok(Json(create_terminal_body("sleep 5"))),
        )
        .await;
        let json = response_json(response).await;
        let session = json["session"].as_str().expect("session id").to_string();

        let response = api_delete_terminal(State(state.clone()), AxumPath(session.clone())).await;

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(state.terminal_sessions.attach(&session, None).is_none());
    }

    /// Bytes this attach already captured, from before its broadcast
    /// subscription existed.
    ///
    /// An attach delivers output in TWO halves: `replay`, holding
    /// everything the PTY had already printed, and `rx`, subscribed at
    /// attach time and carrying only what follows. A collector that
    /// drains `rx` alone silently loses whatever beat the attach --
    /// which, when the shell wins that race, is the ENTIRE output, so
    /// the caller gets `""` rather than something short.
    ///
    /// Production honours both halves: `send_attach_prelude` sends
    /// `session.replay` to the client before streaming live events. A
    /// test collector that reads one half is asserting against less
    /// than a real client receives.
    ///
    /// TAKEN, not copied, so a second collector on the same handle
    /// cannot re-deliver bytes an earlier one already returned.
    fn take_replay(session: &mut AttachHandle) -> String {
        let replay = std::mem::take(&mut session.replay);
        String::from_utf8_lossy(&replay.concat()).into_owned()
    }

    async fn collect_until(session: &mut AttachHandle, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let mut out = take_replay(session);
        loop {
            if out.contains(needle) || Instant::now() >= deadline {
                return out;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, session.rx.recv()).await {
                Ok(Ok(SessionEvent::Output(data))) => out.push_str(&String::from_utf8_lossy(&data)),
                Ok(Ok(SessionEvent::Error(message))) => {
                    out.push_str(&format!("\n__ERROR__{message}\n"));
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => return out,
            }
        }
    }

    async fn collect_until_idle(
        session: &mut AttachHandle,
        timeout: Duration,
        idle: Duration,
    ) -> String {
        let deadline = Instant::now() + timeout;
        // Same two-half attach contract as collect_until: the banner this
        // is here to drain may already be in `replay` rather than still
        // in flight on `rx`.
        let mut out = take_replay(session);
        let mut last_output = Instant::now();
        loop {
            if !out.is_empty() && Instant::now().duration_since(last_output) >= idle {
                return out;
            }
            if Instant::now() >= deadline {
                return out;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = remaining.min(Duration::from_millis(100));
            match tokio::time::timeout(wait, session.rx.recv()).await {
                Ok(Ok(SessionEvent::Output(data))) => {
                    out.push_str(&String::from_utf8_lossy(&data));
                    last_output = Instant::now();
                }
                Ok(Ok(SessionEvent::Error(message))) => {
                    out.push_str(&format!("\n__ERROR__{message}\n"));
                    last_output = Instant::now();
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) => return out,
                Err(_) => {}
            }
        }
    }

    #[cfg(unix)]
    fn collector_with_replay_and_closed_stream() -> (Arc<AppState>, AttachHandle) {
        let state = crate::state::test_support::make_test_state(false);
        let spawned = create_quiet_terminal(&state, "sleep 600");
        let id = spawned.id();
        assert!(state
            .terminal_sessions
            .inject_output(id, b"before attach\n"));
        let mut attached = state
            .terminal_sessions
            .attach(id, None)
            .expect("attach captures the retained output");
        state.terminal_sessions.close(id, CloseReason::Explicit);

        // A short-lived command can close its live stream before a collector
        // starts; its retained output must still be consumed exactly once.
        let (sender, receiver) = tokio::sync::broadcast::channel(1);
        drop(sender);
        attached.rx = receiver;
        (state, attached)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn collect_until_keeps_replay_when_the_live_stream_is_closed() {
        let _gate = pty_test_lock();
        let (_state, mut session) = collector_with_replay_and_closed_stream();

        let output = collect_until(&mut session, "not emitted", PROBE_BUDGET).await;

        assert_eq!(output, "before attach\n");
        assert!(session.replay.is_empty(), "replay is consumed, not copied");
        assert_eq!(
            collect_until(&mut session, "not emitted", PROBE_BUDGET).await,
            "",
            "a second collector must not deliver the same replay again"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn collect_until_idle_keeps_replay_when_the_live_stream_is_closed() {
        let _gate = pty_test_lock();
        let (_state, mut session) = collector_with_replay_and_closed_stream();

        let output = collect_until_idle(&mut session, PROBE_BUDGET, Duration::from_secs(1)).await;

        assert_eq!(output, "before attach\n");
        assert!(session.replay.is_empty(), "replay is consumed, not copied");
        assert_eq!(
            collect_until_idle(&mut session, PROBE_BUDGET, Duration::from_secs(1)).await,
            "",
            "a second collector must not deliver the same replay again"
        );
    }

    /// Type `script` into an already-spawned test terminal and return
    /// ONLY the output between its `__<family>_BEGIN__` and
    /// `__<family>_END__` markers (PROBE_BUDGET cap).
    ///
    /// INVARIANT (enforced): neither marker may appear literally in
    /// `script` -- the script must build them at runtime
    /// (`printf '__X_%s__' BEGIN` / `... END`). A typed line ECHOES on
    /// the PTY (there is no reliable way to settle `stty -echo` on a
    /// loaded host before typing), so a literal end marker matches
    /// inside the echo and the harvest returns the echo alone, before
    /// the script ever ran. Slicing to the marker window drops the
    /// echoed line, the prompt, and any shell banner, so assertions
    /// (negative ones included) only ever see the script's real
    /// output.
    async fn collect_marker_window(
        session: &mut AttachHandle,
        script: &str,
        family: &str,
    ) -> String {
        let begin = format!("__{family}_BEGIN__");
        let end = format!("__{family}_END__");
        assert!(
            !script.contains(&begin) && !script.contains(&end),
            "probe markers {begin:?}/{end:?} must not appear literally in the typed script \
             (they would match the script's own echo); build them with printf '%s'"
        );
        session.send_input(format!("{script}\r").as_bytes());
        let out = collect_until(session, &end, PROBE_BUDGET).await;
        let Some(begin_at) = out.find(&begin) else {
            panic!("probe never printed {begin:?} within {PROBE_BUDGET:?}; buffer: {out:?}");
        };
        let after_begin = &out[begin_at + begin.len()..];
        let Some(end_at) = after_begin.find(&end) else {
            panic!("probe never printed {end:?} within {PROBE_BUDGET:?}; buffer: {out:?}");
        };
        after_begin[..end_at].to_string()
    }

    /// Spawn a fresh real shell in a temp workspace, type `script`, and
    /// return its marker window (see collect_marker_window for the
    /// marker discipline).
    async fn run_shell_probe(script: &str, family: &str) -> String {
        let tmp = tempfile::tempdir().expect("temp workspace");
        let mut terminal = TestTerminal::spawn(
            tmp.path().to_path_buf(),
            pty_size(Some(100), Some(31)),
            None,
            None,
        );
        // Drain the shell banner/prompt burst; correctness does not
        // depend on this (the marker window excludes anything typed or
        // printed before BEGIN), it just keeps harvested buffers small.
        let _ = collect_until_idle(
            &mut terminal.handle,
            Duration::from_millis(300),
            Duration::from_millis(100),
        )
        .await;
        collect_marker_window(&mut terminal.handle, script, family).await
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn terminal_session_reports_live_cwd() {
        // Serialize against the sibling real-PTY tests so they do not
        // stack real-shell load on each other under the full parallel run.
        let _serial = pty_test_lock();
        let tmp = tempfile::tempdir().expect("temp workspace");
        let subdir = tmp.path().join("work");
        fs::create_dir_all(&subdir).expect("create subdir");
        let root = tmp.path().canonicalize().expect("canonical root");
        let subdir = subdir.canonicalize().expect("canonical subdir");
        let mut terminal =
            TestTerminal::spawn(root.clone(), pty_size(Some(100), Some(31)), None, None);
        let _ = collect_until_idle(
            &mut terminal.handle,
            Duration::from_millis(300),
            Duration::from_millis(100),
        )
        .await;

        assert_eq!(
            terminal
                .handle
                .cwd()
                .as_ref()
                .and_then(|p| p.canonicalize().ok()),
            Some(root),
            "fresh terminal should report workspace root cwd"
        );

        terminal.handle.send_input(b"cd work\r");
        let deadline = Instant::now() + PROBE_BUDGET;
        loop {
            if terminal.handle.cwd().and_then(|p| p.canonicalize().ok()) == Some(subdir.clone()) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "terminal cwd did not update to {}",
                subdir.display()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn conditional_pty_programs_validate_real_terminal() {
        // Serialize against the sibling real-PTY tests so they do not
        // stack real-shell load on each other under the full parallel run.
        let _serial = pty_test_lock();
        let mut ran = 0usize;
        let mut passed = 0usize;

        if command_available("tty") {
            ran += 1;
            let out = run_shell_probe(
                "printf '\\n__TTY_%s__\\n' BEGIN; tty; printf '\\n__TTY_%s__\\n' END",
                "TTY",
            )
            .await;
            // A real PTY makes `tty` report a /dev/ttys… device path,
            // which is the property we want to validate. But the GitHub
            // macOS runner's spawned PTY slave does not always present a
            // device path; there `tty` prints its documented "not a tty"
            // result instead. That is a runner limitation, not a product
            // regression, and it must NOT gate CI.
            // So assert the device path ONLY when one is present, accept
            // the "not a tty" headless case as a skip, and still fail on
            // a probe that produced neither (a genuinely broken harness).
            let has_device = out.contains("/dev/");
            let headless = out.to_ascii_lowercase().contains("not a tty");
            assert!(
                has_device || headless,
                "tty probe reported neither a /dev/ device path nor 'not a tty', got {out:?}"
            );
            if has_device {
                passed += 1;
            }
        }

        if command_available("stty") {
            ran += 1;
            let out = run_shell_probe(
                "printf '\\n__STTY_%s__\\n' BEGIN; stty size; printf '\\n__STTY_%s__\\n' END",
                "STTY",
            )
            .await;
            assert!(
                out.contains("31 100"),
                "stty should see resized PTY as 31x100, got {out:?}"
            );
            passed += 1;
        }

        if command_available("tput") {
            ran += 1;
            let out = run_shell_probe(
                "printf '\\n__TPUT_%s__\\n' BEGIN; tput cols; tput lines; printf '\\n__TPUT_%s__\\n' END",
                "TPUT",
            )
            .await;
            assert!(
                out.contains("100") && out.contains("31"),
                "tput should see resized PTY dimensions, got {out:?}"
            );
            passed += 1;
        }

        if command_available("pwd") {
            ran += 1;
            let tmp = tempfile::tempdir().expect("temp workspace");
            let cwd = tmp.path().to_path_buf();
            let mut terminal = TestTerminal::spawn(
                cwd.clone(),
                pty_size(Some(100), Some(31)),
                Some("build".to_string()),
                Some(std::path::PathBuf::from("/tmp/chan-test.sock")),
            );
            let _ = collect_until_idle(
                &mut terminal.handle,
                Duration::from_millis(300),
                Duration::from_millis(100),
            )
            .await;
            let out = collect_marker_window(
                &mut terminal.handle,
                "printf '\\n__CWD_HOME_%s__\\n' BEGIN; pwd; printf '<HOME=%s>\\n' \"$HOME\"; printf '<CHAN_TAB_NAME=%s>\\n' \"$CHAN_TAB_NAME\"; printf '<CHAN_TAB_GROUP=%s>\\n' \"$CHAN_TAB_GROUP\"; printf '<CHAN_WINDOW_ID=%s>\\n' \"$CHAN_WINDOW_ID\"; printf '<CHAN_CONTROL_SOCKET=%s>\\n' \"$CHAN_CONTROL_SOCKET\"; printf '<CHAN_WORKSPACE_NAME=%s>\\n' \"$CHAN_WORKSPACE_NAME\"; printf '<CHAN_WORKSPACE_PATH=%s>\\n' \"$CHAN_WORKSPACE_PATH\"; env | grep -E '^(CHAN|CLAUDE|CODEX|GEMINI|OPENCODE)_MCP_' | sort; printf '\\n__CWD_HOME_%s__\\n' END",
                "CWD_HOME",
            )
            .await;
            let canonical_cwd = cwd.canonicalize().expect("canonical start directory");
            assert_eq!(
                out.lines().find(|line| !line.is_empty()),
                Some(canonical_cwd.to_str().expect("UTF-8 start directory")),
                "terminal pwd should print its canonical start directory, got {out:?}"
            );
            assert!(
                !out.contains(&format!("<HOME={}>", cwd.display())),
                "terminal HOME should not be rewritten to workspace root, got {out:?}"
            );
            assert!(
                out.contains("<CHAN_TAB_NAME=build>"),
                "terminal should expose the tab name env var, got {out:?}"
            );
            assert!(
                out.contains("<CHAN_TAB_GROUP=default>"),
                "terminal with no group should expose CHAN_TAB_GROUP=default, got {out:?}"
            );
            assert!(
                out.contains("<CHAN_WINDOW_ID=window-test>"),
                "terminal should expose the window id env var, got {out:?}"
            );
            assert!(
                out.contains("<CHAN_CONTROL_SOCKET=/tmp/chan-control-test.sock>"),
                "terminal should expose the control socket env var, got {out:?}"
            );
            assert!(
                out.contains(&format!("<CHAN_WORKSPACE_PATH={}>", cwd.display())),
                "terminal should expose the workspace path env var, got {out:?}"
            );
            let ws_name = cwd
                .file_name()
                .expect("temp workspace has a basename")
                .to_string_lossy();
            assert!(
                out.contains(&format!("<CHAN_WORKSPACE_NAME={ws_name}>")),
                "terminal should expose the workspace name env var, got {out:?}"
            );
            assert!(
                out.contains("CHAN_MCP_SOCKET=/tmp/chan-test.sock"),
                "terminal should expose the MCP socket env var, got {out:?}"
            );
            assert!(
                out.contains("CHAN_MCP_SERVER_NAME=chan"),
                "terminal should expose the MCP server name env var, got {out:?}"
            );
            assert!(
                out.contains("CHAN_MCP_SERVER_JSON=")
                    && out.contains("CHAN_MCP_COMMAND=")
                    && out.contains("CHAN_MCP_COMMAND_JSON="),
                "terminal should expose only chan MCP discovery env vars, got {out:?}"
            );
            assert!(
                !out.contains("CLAUDE_MCP_SERVER_JSON=")
                    && !out.contains("CODEX_MCP_SERVER_JSON=")
                    && !out.contains("GEMINI_MCP_SERVER_JSON=")
                    && !out.contains("OPENCODE_MCP_SERVER_JSON="),
                "terminal should not expose third-party MCP aliases, got {out:?}"
            );
            passed += 1;
        }

        if command_available("sh") {
            ran += 1;
            let out = run_shell_probe("printf '\\n__READ_%s__\\n' BEGIN; sh -lc 'read x; printf \"<%s>\\\\n\" \"$x\"' <<'EOF'\nchan-term\nEOF\nprintf '\\n__READ_%s__\\n' END", "READ").await;
            assert!(
                out.contains("<chan-term>"),
                "shell read/write probe should roundtrip input, got {out:?}"
            );
            passed += 1;
        }

        if command_available("less") {
            ran += 1;
            let tmp = tempfile::tempdir().expect("temp workspace");
            let mut terminal = TestTerminal::spawn(
                tmp.path().to_path_buf(),
                pty_size(Some(100), Some(31)),
                None,
                None,
            );
            let _ = collect_until_idle(
                &mut terminal.handle,
                Duration::from_millis(300),
                Duration::from_millis(100),
            )
            .await;
            // The needle must differ from the TYPED text (the line
            // echoes): `al%s` in the input, `alpha` only in less's
            // rendered output.
            terminal
                .handle
                .send_input(b"printf 'al%s\\nbeta\\n' pha | less\r");
            let out = collect_until(&mut terminal.handle, "alpha", PROBE_BUDGET).await;
            assert!(
                out.contains("alpha"),
                "less should render piped text, got {out:?}"
            );
            terminal.handle.send_input(b"q");
            terminal
                .handle
                .send_input(b"printf '\\n__LESS_%s__\\n' END\r");
            let out = collect_until(&mut terminal.handle, "__LESS_END__", PROBE_BUDGET).await;
            assert!(
                out.contains("__LESS_END__"),
                "shell should remain usable after quitting less, got {out:?}"
            );
            passed += 1;
        }

        assert!(
            ran > 0,
            "no conditional PTY validation commands were available"
        );
        assert!(passed > 0, "no conditional PTY validation passed");
    }

    #[tokio::test]
    async fn mcp_env_off_omits_chan_mcp_vars() {
        if !command_available("env") {
            return;
        }
        // Serialize against the sibling real-PTY tests so they do not
        // stack real-shell load on each other under the full parallel run.
        let _serial = pty_test_lock();
        let tmp = tempfile::tempdir().expect("temp workspace");
        let mut terminal = TestTerminal::spawn_with_mcp_env(
            tmp.path().to_path_buf(),
            pty_size(Some(100), Some(31)),
            Some("plain".to_string()),
            Some(std::path::PathBuf::from("/tmp/chan-test.sock")),
            false,
        );
        let _ = collect_until_idle(
            &mut terminal.handle,
            Duration::from_millis(300),
            Duration::from_millis(100),
        )
        .await;
        // The marker window is load-bearing for the NEGATIVE assert
        // below: the typed script itself contains `CHAN_MCP_` (the
        // grep pattern), so the echoed line outside the window would
        // false-fail it.
        let out = collect_marker_window(
            &mut terminal.handle,
            "printf '\\n__MCP_ENV_OFF_%s__\\n' BEGIN; env | grep '^CHAN_MCP_' || true; printf '<CHAN_TAB_NAME=%s>\\n' \"$CHAN_TAB_NAME\"; printf '<CHAN_WINDOW_ID=%s>\\n' \"$CHAN_WINDOW_ID\"; printf '<CHAN_CONTROL_SOCKET=%s>\\n' \"$CHAN_CONTROL_SOCKET\"; printf '\\n__MCP_ENV_OFF_%s__\\n' END",
            "MCP_ENV_OFF",
        )
        .await;
        assert!(
            !out.contains("CHAN_MCP_"),
            "mcp_env=false should omit CHAN_MCP_* env vars, got {out:?}"
        );
        assert!(
            out.contains("<CHAN_TAB_NAME=plain>"),
            "mcp_env=false should not affect CHAN_TAB_NAME, got {out:?}"
        );
        assert!(
            out.contains("<CHAN_WINDOW_ID=window-test>")
                && out.contains("<CHAN_CONTROL_SOCKET=/tmp/chan-control-test.sock>"),
            "mcp_env=false should not affect chan control env vars, got {out:?}"
        );
    }

    type TerminalClient = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// One terminal socket seen the way the SPA sees it: `rendered` is every
    /// terminal byte written to the screen, and `cursor` is the resume cursor
    /// it keeps, the prelude `seq` plus the live bytes after `ready` (replay
    /// bytes are history already inside `seq`, so they are not counted).
    struct AttachedClient {
        socket: TerminalClient,
        rendered: Vec<u8>,
        cursor: u64,
        generation: u64,
    }

    impl AttachedClient {
        async fn connect(address: std::net::SocketAddr, query: &str) -> Self {
            use futures::StreamExt;
            let (mut socket, _) = tokio_tungstenite::connect_async(format!(
                "ws://{address}/api/terminal/ws?cols=80&rows=24&{query}"
            ))
            .await
            .expect("connect terminal socket");
            let mut rendered = Vec::new();
            let mut session = None;
            loop {
                let message = tokio::time::timeout(PROBE_BUDGET, socket.next())
                    .await
                    .expect("attach prelude arrives")
                    .expect("socket stays open through the prelude")
                    .expect("prelude frame");
                match message {
                    tokio_tungstenite::tungstenite::Message::Binary(data) => {
                        rendered.extend_from_slice(&data);
                    }
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        let frame: serde_json::Value =
                            serde_json::from_str(&text).expect("json control frame");
                        match frame["type"].as_str() {
                            Some("session") => session = Some(frame),
                            Some("ready") => break,
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            let session = session.expect("a session frame precedes ready");
            Self {
                socket,
                rendered,
                cursor: session["seq"].as_u64().expect("seq"),
                generation: session["generation"].as_u64().expect("generation"),
            }
        }

        async fn read_live_until(&mut self, needle: &[u8]) {
            use futures::StreamExt;
            while !self
                .rendered
                .windows(needle.len())
                .any(|window| window == needle)
            {
                let message = tokio::time::timeout(PROBE_BUDGET, self.socket.next())
                    .await
                    .expect("live output arrives")
                    .expect("socket stays open")
                    .expect("live frame");
                if let tokio_tungstenite::tungstenite::Message::Binary(data) = message {
                    self.rendered.extend_from_slice(&data);
                    self.cursor += data.len() as u64;
                }
            }
        }
    }

    #[cfg(unix)]
    async fn binary_input_pty_probe(refuse_first: bool) {
        use futures::{SinkExt, StreamExt};
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let id = create_quiet_terminal(&state, "sh").id().to_owned();
        let mut client = AttachedClient::connect(address, &format!("session={id}&since=0")).await;
        // Split the markers so the echoed command cannot satisfy either wait.
        let command =
            "stty raw -echo; printf 'RE%sDY\\n' A; head -c 6 | od -An -tx1; printf 'DO%sE\\n' N\r";
        client
            .socket
            .send(tokio_tungstenite::tungstenite::Message::text(
                serde_json::json!({ "type": "input", "data": command }).to_string(),
            ))
            .await
            .expect("send byte reader command");
        client.read_live_until(b"READY\n").await;
        if refuse_first {
            client
                .socket
                .send(tokio_tungstenite::tungstenite::Message::text(
                    serde_json::json!({ "type": "input", "data": "A\u{100}", "binary": true })
                        .to_string(),
                ))
                .await
                .expect("send invalid binary input");
            loop {
                let message = tokio::time::timeout(PROBE_BUDGET, client.socket.next())
                    .await
                    .expect("binary input refusal arrives")
                    .expect("socket stays open after refusal")
                    .expect("refusal frame");
                match message {
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                        if frame["type"] == "error" {
                            assert_eq!(
                                frame,
                                serde_json::json!({
                                    "type": "error",
                                    "message": "invalid terminal frame: binary input holds a character above U+00FF"
                                })
                            );
                            break;
                        }
                    }
                    tokio_tungstenite::tungstenite::Message::Binary(data) => {
                        client.rendered.extend_from_slice(&data);
                    }
                    other => panic!("unexpected frame before refusal: {other:?}"),
                }
            }
        }
        client
            .socket
            .send(tokio_tungstenite::tungstenite::Message::text(
                r#"{"type":"input","data":"\u001b[M \u00bf\u00e4","binary":true}"#,
            ))
            .await
            .expect("send binary input");
        client.read_live_until(b"DONE\n").await;
        let output = String::from_utf8_lossy(&client.rendered).into_owned();
        drop(client);
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
        let (_, output) = output.split_once("READY\n").expect("reader is ready");
        let (bytes, _) = output.split_once("DONE\n").expect("reader is done");
        assert_eq!(
            bytes.split_whitespace().collect::<Vec<_>>(),
            ["1b", "5b", "4d", "20", "bf", "e4"],
            "binary input PTY bytes"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn binary_input_reaches_the_pty_as_single_bytes() {
        binary_input_pty_probe(false).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn binary_input_refusal_writes_nothing_and_keeps_the_socket_open() {
        binary_input_pty_probe(true).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn binary_broadcast_reaches_the_other_window_without_writing_to_the_source() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let spawn = |window: &str| {
            state
                .terminal_sessions
                .create(CreateOptions {
                    size: pty_size(Some(80), Some(24)),
                    tab_name: None,
                    tab_group: Some("binary-group".into()),
                    window_id: Some(window.into()),
                    mcp_env: false,
                    cwd: None,
                    command: Some("sh".into()),
                    env: BTreeMap::new(),
                    profile: None,
                })
                .expect("spawn broadcast terminal")
        };
        let source = spawn("binary-source");
        let member = spawn("binary-member");
        let mut source_client = AttachedClient::connect(
            address,
            &format!(
                "session={}&since=0&window_id=binary-source&tab_group=binary-group",
                source.id()
            ),
        )
        .await;
        let mut member_client = AttachedClient::connect(
            address,
            &format!(
                "session={}&since=0&window_id=binary-member&tab_group=binary-group",
                member.id()
            ),
        )
        .await;
        for client in [&mut source_client, &mut member_client] {
            client
                .socket
                .send(Message::text(r#"{"type":"set-broadcast","on":true}"#))
                .await
                .expect("enable broadcast");
            // Split the markers so the echoed command cannot satisfy either wait.
            let command =
                "stty raw -echo; printf 'RE%sDY\\n' A; head -c 6 | od -An -tx1; printf 'DO%sE\\n' N\r";
            client
                .socket
                .send(Message::text(
                    serde_json::json!({ "type": "input", "data": command }).to_string(),
                ))
                .await
                .expect("send broadcast byte reader command");
            client.read_live_until(b"READY\n").await;
        }
        source_client
            .socket
            .send(Message::text(
                r#"{"type":"broadcast-input","data":"\u001b[M \u00bf\u00e4","binary":true}"#,
            ))
            .await
            .expect("send binary broadcast input");
        // The pong orders both local sentinels after the cross-window fan.
        source_client
            .socket
            .send(Message::text(r#"{"type":"ping"}"#))
            .await
            .expect("send broadcast barrier");
        loop {
            let message = tokio::time::timeout(PROBE_BUDGET, source_client.socket.next())
                .await
                .expect("broadcast barrier arrives")
                .expect("source socket stays open")
                .expect("broadcast barrier frame");
            match message {
                Message::Text(text) => {
                    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if frame["type"] == "pong" {
                        break;
                    }
                }
                Message::Binary(data) => {
                    source_client.rendered.extend_from_slice(&data);
                    source_client.cursor += data.len() as u64;
                }
                other => panic!("unexpected frame before broadcast barrier: {other:?}"),
            }
        }
        // Complete each reader even when the broadcast reaches the wrong PTY,
        // so misrouting fails on bytes rather than an output timeout.
        for client in [&mut source_client, &mut member_client] {
            client
                .socket
                .send(Message::text(r#"{"type":"input","data":"ABCDEF"}"#))
                .await
                .expect("send local sentinel");
            client.read_live_until(b"DONE\n").await;
        }
        let source_output = String::from_utf8_lossy(&source_client.rendered).into_owned();
        let member_output = String::from_utf8_lossy(&member_client.rendered).into_owned();
        drop(source_client);
        drop(member_client);
        state
            .terminal_sessions
            .close(source.id(), CloseReason::Explicit);
        state
            .terminal_sessions
            .close(member.id(), CloseReason::Explicit);
        server.abort();
        for (output, expected, label) in [
            (
                member_output,
                "1b 5b 4d 20 bf e4",
                "member binary broadcast PTY bytes",
            ),
            (
                source_output,
                "41 42 43 44 45 46",
                "source receives only its local sentinel",
            ),
        ] {
            let (_, output) = output.split_once("READY\n").expect("reader is ready");
            let (bytes, _) = output.split_once("DONE\n").expect("reader is done");
            assert_eq!(
                bytes.split_whitespace().collect::<Vec<_>>(),
                expected.split_whitespace().collect::<Vec<_>>(),
                "{label}"
            );
        }
    }

    fn occurrences(haystack: &[u8], needle: &[u8]) -> usize {
        haystack
            .windows(needle.len())
            .filter(|window| *window == needle)
            .count()
    }

    // End to end through `/api/terminal/ws`: output landing while a client
    // attaches is rendered once, and the cursor that client resumes from after
    // a disconnect replays exactly the bytes it has not seen, so the screen
    // across both sockets is the session's output with nothing doubled or
    // skipped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconnect_after_an_attach_raced_by_output_loses_no_bytes() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let spawned = state
            .terminal_sessions
            .create(CreateOptions {
                size: pty_size(Some(80), Some(24)),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some("sleep 600".into()),
                env: BTreeMap::new(),
                profile: None,
            })
            .expect("spawn quiet terminal");
        let id = spawned.id().to_owned();
        drop(spawned);
        assert!(state.terminal_sessions.inject_output(&id, b"__BEFORE__\n"));
        {
            let state = state.clone();
            let raced_id = id.clone();
            crate::terminal_sessions::arm_attach_seam(
                &id,
                crate::terminal_sessions::AttachSeam::AttachBeforeRingLock,
                move || {
                    state
                        .terminal_sessions
                        .inject_output(&raced_id, b"__RACED__\n");
                },
            );
        }
        let app = axum::Router::new()
            .route("/api/terminal/ws", axum::routing::get(api_terminal_ws))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind terminal route");
        let address = listener.local_addr().expect("terminal route address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve terminal route");
        });

        let mut first = AttachedClient::connect(address, &format!("session={id}&since=0")).await;
        assert!(state.terminal_sessions.inject_output(&id, b"__LIVE__\n"));
        first.read_live_until(b"__LIVE__\n").await;
        let AttachedClient {
            socket,
            mut rendered,
            cursor,
            generation,
        } = first;
        drop(socket);

        assert!(state
            .terminal_sessions
            .inject_output(&id, b"__WHILE_AWAY__\n"));
        let second = AttachedClient::connect(
            address,
            &format!("session={id}&since={cursor}&generation={generation}"),
        )
        .await;
        rendered.extend_from_slice(&second.rendered);

        let full = state
            .terminal_sessions
            .attach(&id, Some(0))
            .expect("session is live");
        let ring = full.replay.concat();
        let screen = String::from_utf8_lossy(&rendered);
        for marker in [
            &b"__BEFORE__\n"[..],
            b"__RACED__\n",
            b"__LIVE__\n",
            b"__WHILE_AWAY__\n",
        ] {
            assert_eq!(
                occurrences(&rendered, marker),
                1,
                "{} must be rendered exactly once across both sockets: {screen:?}",
                String::from_utf8_lossy(marker).trim_end()
            );
        }
        assert_eq!(
            second.cursor as usize,
            rendered.len(),
            "the resumed cursor counts exactly the bytes rendered: {screen:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&rendered),
            String::from_utf8_lossy(&ring[..rendered.len().min(ring.len())]),
            "the screen is the session's output, nothing doubled or skipped"
        );

        drop(full);
        drop(second);
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
    }

    // A page that goes away while its terminal is focused says nothing more
    // of focus: a closed socket sends no `focus` frame. If the session stayed
    // focused for it, output written while no page is attached would go
    // uncounted, and the tab that returns unfocused would show no dot for
    // output nobody saw.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_socket_that_ends_focused_leaves_the_session_counting_unseen_output() {
        use futures::{SinkExt, StreamExt};
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let spawned = state
            .terminal_sessions
            .create(CreateOptions {
                size: pty_size(Some(80), Some(24)),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some("sleep 600".into()),
                env: BTreeMap::new(),
                profile: None,
            })
            .expect("spawn quiet terminal");
        let id = spawned.id().to_owned();
        drop(spawned);
        let (address, server) = serve_terminal_route(state.clone()).await;

        let query = format!("cols=80&rows=24&session={id}&since=0");
        let mut focused = dial_terminal(address, &query).await;
        read_prelude(&mut focused).await;
        focused
            .send(tokio_tungstenite::tungstenite::Message::text(
                serde_json::json!({ "type": "focus", "focused": true }).to_string(),
            ))
            .await
            .expect("send a Focus frame");
        // The route answers a focus with the reset count. Reading it proves
        // the session took this socket's word before the socket goes away.
        loop {
            let message = tokio::time::timeout(PROBE_BUDGET, focused.next())
                .await
                .expect("the focus is answered")
                .expect("socket stays open")
                .expect("frame");
            if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                let frame: serde_json::Value =
                    serde_json::from_str(&text).expect("json control frame");
                if frame["type"] == "activity" {
                    assert_eq!(frame["bytes_since_focus"], 0);
                    break;
                }
            }
        }
        drop(focused);

        // The route learns of the close in its own time, and output written
        // before it has is rightly uncounted: the page was focused until
        // then. So write until the count moves, within the budget.
        let watch = state
            .terminal_sessions
            .attach(&id, Some(0))
            .expect("session is live");
        let deadline = Instant::now() + PROBE_BUDGET;
        while watch.bytes_since_focus() == 0 {
            assert!(
                Instant::now() < deadline,
                "output written after the focused socket closed was never counted"
            );
            assert!(state.terminal_sessions.inject_output(&id, b"unseen\n"));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(watch);

        let mut returning = dial_terminal(address, &query).await;
        let prelude = read_prelude(&mut returning).await;
        let session = prelude
            .iter()
            .find_map(|frame| match frame {
                WireFrame::Control(frame) if frame["type"] == "session" => Some(frame.clone()),
                _ => None,
            })
            .expect("a session frame in the prelude");
        assert!(
            session["bytes_since_focus"].as_u64().expect("a count") > 0,
            "the returning attach reads the count of what nobody saw: {session}"
        );

        drop(returning);
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
    }

    // One page holds two sockets across a redial: it gives up on a socket
    // that went quiet and says its focus again on the new one, and the old
    // socket's route ends later, when the server notices. That end must not
    // take back what the new socket said since. The session would be
    // unfocused under a focused page, counting output that is being watched,
    // and the page's next blur would raise no dot for what follows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_older_sockets_end_leaves_a_newer_sockets_focus_standing() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let spawned = state
            .terminal_sessions
            .create(CreateOptions {
                size: pty_size(Some(80), Some(24)),
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some("sleep 600".into()),
                env: BTreeMap::new(),
                profile: None,
            })
            .expect("spawn quiet terminal");
        let id = spawned.id().to_owned();
        drop(spawned);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let watch = state
            .terminal_sessions
            .attach(&id, Some(0))
            .expect("session is live");

        let query = format!("cols=80&rows=24&session={id}&since=0");
        let mut older = dial_terminal(address, &query).await;
        read_prelude(&mut older).await;
        say_focused(&mut older).await;
        let mut newer = dial_terminal(address, &query).await;
        read_prelude(&mut newer).await;
        say_focused(&mut newer).await;

        // A route holds one attach handle and drops it as it returns, after
        // everything it does at its socket's end. So the count falling by one
        // says the older socket's route is over.
        wait_for_attach_count(&state, &id, 3).await;
        drop(older);
        wait_for_attach_count(&state, &id, 2).await;
        assert!(state.terminal_sessions.inject_output(&id, b"watched\n"));
        assert_eq!(
            watch.bytes_since_focus(),
            0,
            "the older socket's end took back the focus the newer socket said after it"
        );

        // The newer socket's word is the standing one, so its end withdraws it.
        drop(newer);
        wait_for_attach_count(&state, &id, 1).await;
        assert!(state.terminal_sessions.inject_output(&id, b"unseen\n"));
        assert!(
            watch.bytes_since_focus() > 0,
            "output written after the last focused socket ended was not counted"
        );

        drop(watch);
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
    }

    // A restart in place builds a new session, and a new session starts
    // unfocused. The page says nothing of focus at a restart: its socket
    // stays open, and it speaks of focus only when that changes or a socket
    // opens. So the route has to carry its socket's word over. Left unfocused
    // under a focused page, the relaunched session would count output that is
    // being watched, and the page's next blur would raise no dot for what
    // follows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_in_place_keeps_a_focused_sockets_focus() {
        use futures::StreamExt;
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let id = create_quiet_terminal(&state, "sleep 600").id().to_owned();
        let mut socket =
            dial_terminal(address, &format!("cols=80&rows=24&session={id}&since=0")).await;
        read_prelude(&mut socket).await;
        say_focused(&mut socket).await;

        assert_eq!(
            state
                .terminal_sessions
                .restart(&id, RestartOverrides::default())
                .ok(),
            Some(true),
            "the session restarts in place"
        );
        // The route re-attaches to the relaunched session and sends a new
        // prelude. Whatever it says of focus there, it has said by `ready`.
        read_prelude(&mut socket).await;
        let relaunched = state
            .terminal_sessions
            .attach(&id, Some(0))
            .expect("relaunched session is live");
        assert!(state.terminal_sessions.inject_output(&id, b"watched\n"));
        assert_eq!(
            relaunched.bytes_since_focus(),
            0,
            "the restart left the relaunched session unfocused under a focused socket"
        );

        // The page's next blur is then heard: output after it is counted, and
        // the count's first step is announced, which is what raises the dot.
        say_unfocused(&mut socket).await;
        write_until_counted(&state, &id, &relaunched).await;
        loop {
            let message = tokio::time::timeout(PROBE_BUDGET, socket.next())
                .await
                .expect("the count's first step is announced")
                .expect("socket stays open")
                .expect("frame");
            if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                let frame: serde_json::Value =
                    serde_json::from_str(&text).expect("json control frame");
                if frame["type"] == "activity" && frame["bytes_since_focus"] != 0 {
                    break;
                }
            }
        }

        drop(relaunched);
        drop(socket);
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
    }

    // Only a word of focus that still stands moves to the relaunched session.
    // A socket whose word another socket's has replaced still holds its old
    // epoch, and the route cannot tell that from what it holds. Said again at
    // a restart, it would focus the new session for a socket nobody may be
    // looking through: the older of a page's two sockets across a redial.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_in_place_does_not_revive_a_replaced_word_of_focus() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let id = create_quiet_terminal(&state, "sleep 600").id().to_owned();
        let watch = state
            .terminal_sessions
            .attach(&id, Some(0))
            .expect("session is live");

        let query = format!("cols=80&rows=24&session={id}&since=0");
        let mut older = dial_terminal(address, &query).await;
        read_prelude(&mut older).await;
        say_focused(&mut older).await;
        let mut newer = dial_terminal(address, &query).await;
        read_prelude(&mut newer).await;
        say_focused(&mut newer).await;
        // The newer socket's `focus false` is now the session's last word,
        // and the older socket still holds the epoch of its own.
        say_unfocused(&mut newer).await;
        write_until_counted(&state, &id, &watch).await;
        drop(watch);

        assert_eq!(
            state
                .terminal_sessions
                .restart(&id, RestartOverrides::default())
                .ok(),
            Some(true),
            "the session restarts in place"
        );
        read_prelude(&mut older).await;
        read_prelude(&mut newer).await;
        let relaunched = state
            .terminal_sessions
            .attach(&id, Some(0))
            .expect("relaunched session is live");
        assert!(state.terminal_sessions.inject_output(&id, b"unseen\n"));
        assert!(
            relaunched.bytes_since_focus() > 0,
            "the restart said again a word of focus that another socket's had replaced"
        );

        drop(relaunched);
        drop(older);
        drop(newer);
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
    }

    /// Say `focus true` on a socket and read the reset count the route
    /// answers with, which proves the session took this socket's word.
    async fn say_focused(socket: &mut TerminalClient) {
        use futures::{SinkExt, StreamExt};
        socket
            .send(tokio_tungstenite::tungstenite::Message::text(
                serde_json::json!({ "type": "focus", "focused": true }).to_string(),
            ))
            .await
            .expect("send a Focus frame");
        loop {
            let message = tokio::time::timeout(PROBE_BUDGET, socket.next())
                .await
                .expect("the focus is answered")
                .expect("socket stays open")
                .expect("frame");
            if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                let frame: serde_json::Value =
                    serde_json::from_str(&text).expect("json control frame");
                if frame["type"] == "activity" {
                    assert_eq!(frame["bytes_since_focus"], 0);
                    return;
                }
            }
        }
    }

    /// Say `focus false` on a socket. The route answers nothing, so a test
    /// that needs the word taken writes output until the count moves.
    async fn say_unfocused(socket: &mut TerminalClient) {
        use futures::SinkExt;
        socket
            .send(tokio_tungstenite::tungstenite::Message::text(
                serde_json::json!({ "type": "focus", "focused": false }).to_string(),
            ))
            .await
            .expect("send a Focus frame");
    }

    /// Write output to session `id` until the count `watch` reads moves.
    /// Output the session takes ahead of a `focus false` is rightly
    /// uncounted, so one write does not show that the word was taken.
    async fn write_until_counted(state: &AppState, id: &str, watch: &AttachHandle) {
        let deadline = Instant::now() + PROBE_BUDGET;
        while watch.bytes_since_focus() == 0 {
            assert!(
                Instant::now() < deadline,
                "output written after `focus false` was never counted"
            );
            assert!(state.terminal_sessions.inject_output(id, b"unseen\n"));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Wait for a session's attach handles to number `want`.
    async fn wait_for_attach_count(state: &AppState, id: &str, want: usize) {
        let deadline = Instant::now() + PROBE_BUDGET;
        loop {
            let count = state.terminal_sessions.attach_count(id);
            if count == Some(want) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "attach handles on the session: {count:?}, waiting for {want}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Serve `/api/terminal/ws` for `state` on a loopback port.
    async fn serve_terminal_route(
        state: Arc<AppState>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let app = axum::Router::new()
            .route("/api/terminal/ws", axum::routing::get(api_terminal_ws))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind terminal route");
        let address = listener.local_addr().expect("terminal route address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve terminal route");
        });
        (address, server)
    }

    async fn dial_terminal(address: std::net::SocketAddr, query: &str) -> TerminalClient {
        let (socket, _) =
            tokio_tungstenite::connect_async(format!("ws://{address}/api/terminal/ws?{query}"))
                .await
                .expect("connect terminal socket");
        socket
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn client_session_detach_preserves_shared_pty_and_refuses_reconnect() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as ClientMessage;
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let program = r#"stty -echo; printf 'READY\n'; while IFS= read -r line; do printf 'reply:%s\n' "$line"; done"#;
        let mut spawned = create_quiet_terminal(&state, program);
        let id = spawned.id().to_owned();
        assert!(collect_until(&mut spawned, "READY", PROBE_BUDGET)
            .await
            .contains("READY"));
        drop(spawned);
        state
            .ephemeral_sessions
            .lock()
            .unwrap()
            .insert("w-shared".into(), b"saved layout".to_vec());
        let query = format!("session={id}&window_id=w-shared&cols=80&rows=24");
        let mut work = dial_terminal(address, &format!("{query}&h=work")).await;
        read_prelude(&mut work).await;
        let mut home = dial_terminal(address, &format!("{query}&h=home")).await;
        read_prelude(&mut home).await;
        say_focused(&mut work).await;
        let work_id = state
            .client_sessions
            .registry
            .list()
            .into_iter()
            .find(|c| c.holder == "work")
            .unwrap()
            .id;
        state.client_sessions.registry.detach(&work_id).unwrap();
        wait_for_attach_count(&state, &id, 1).await;
        assert_eq!(state.terminal_sessions.len(), 1, "detach preserves the PTY");
        assert_eq!(
            state
                .ephemeral_sessions
                .lock()
                .unwrap()
                .get("w-shared")
                .unwrap(),
            b"saved layout"
        );
        home.send(ClientMessage::text(
            serde_json::json!({"type":"input","data":"after-detach\n"}).to_string(),
        ))
        .await
        .unwrap();
        LiveFrames::default()
            .read_until(&mut home, "the shared process still answers", |live| {
                String::from_utf8_lossy(&live.bytes).contains("reply:after-detach")
            })
            .await;
        let mut rejected = dial_terminal(address, &format!("{query}&h=work")).await;
        let reply = tokio::time::timeout(PROBE_BUDGET, rejected.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(reply, ClientMessage::Close(Some(frame)) if u16::from(frame.code) == chan_library::client_sessions::DETACHED_CLOSE_CODE)
        );
        assert_eq!(
            state.terminal_sessions.len(),
            1,
            "a revoked reattach must not spawn a replacement"
        );
        state.client_sessions.registry.resume("work").unwrap();
        let mut resumed = dial_terminal(address, &format!("{query}&h=work")).await;
        read_prelude(&mut resumed).await;
        wait_for_attach_count(&state, &id, 2).await;
        drop(work);
        drop(home);
        drop(resumed);
        state.terminal_sessions.remove(&id);
        server.abort();
    }

    async fn send_resize(socket: &mut TerminalClient, (cols, rows): (u64, u64)) {
        use futures::SinkExt;
        socket
            .send(tokio_tungstenite::tungstenite::Message::text(
                serde_json::json!({ "type": "resize", "cols": cols, "rows": rows }).to_string(),
            ))
            .await
            .expect("send a Resize frame");
    }

    /// One frame off a terminal socket: a control frame, or terminal bytes.
    #[derive(Debug, PartialEq)]
    enum WireFrame {
        Control(serde_json::Value),
        Bytes(Vec<u8>),
    }

    impl WireFrame {
        fn control_type(&self) -> Option<&str> {
            match self {
                Self::Control(frame) => frame["type"].as_str(),
                Self::Bytes(_) => None,
            }
        }
    }

    /// A frame list as an assertion reads it: control frames by type, terminal
    /// bytes by content.
    fn wire_shape(frames: &[WireFrame]) -> Vec<String> {
        frames
            .iter()
            .map(|frame| match frame {
                WireFrame::Control(frame) => frame["type"].as_str().unwrap_or("?").to_string(),
                WireFrame::Bytes(bytes) => format!("bytes {:?}", String::from_utf8_lossy(bytes)),
            })
            .collect()
    }

    fn prelude_frame(message: tokio_tungstenite::tungstenite::Message) -> Option<WireFrame> {
        use tokio_tungstenite::tungstenite::Message;
        let frame = match message {
            Message::Binary(data) => WireFrame::Bytes(data.to_vec()),
            Message::Text(text) => {
                WireFrame::Control(serde_json::from_str(&text).expect("json control frame"))
            }
            _ => return None,
        };
        // Independently tested program updates can precede a restart prelude.
        (frame.control_type() != Some("program")).then_some(frame)
    }

    #[test]
    fn prelude_reader_ignores_program_frames_in_a_restart_sequence() {
        use tokio_tungstenite::tungstenite::Message;
        let session = serde_json::json!({ "type": "session", "generation": 2 });
        let ready = serde_json::json!({ "type": "ready" });
        let replay = b"__RESTARTED__\xc3\xa9\x1b[?1h";
        let frames: Vec<_> = [
            Message::text(
                serde_json::json!({
                    "type": "program", "generation": 1,
                    "program": { "title": null, "command": null }
                })
                .to_string(),
            ),
            Message::binary(RESET_TERMINAL),
            Message::text(session.to_string()),
            Message::binary(replay.as_slice()),
            Message::binary(b"\x1b[?1h".as_slice()),
            Message::text(ready.to_string()),
        ]
        .into_iter()
        .filter_map(prelude_frame)
        .collect();
        assert_eq!(
            wire_shape(&frames),
            wire_shape(&[
                WireFrame::Bytes(RESET_TERMINAL.to_vec()),
                WireFrame::Control(session),
                WireFrame::Bytes(replay.to_vec()),
                WireFrame::Bytes(b"\x1b[?1h".to_vec()),
                WireFrame::Control(ready),
            ]),
            "an old program reading must not enter the restart prelude assertion"
        );
    }

    #[test]
    fn prelude_reader_keeps_other_controls_and_binary_bytes() {
        use tokio_tungstenite::tungstenite::Message;
        let status = serde_json::json!({ "type": "program-status", "program_status": {} });
        let unknown = serde_json::json!({ "type": "future-control", "value": 42 });
        let bytes = b"\x00program\xff\x1b[?1h";
        let frames: Vec<_> = [
            Message::text(status.to_string()),
            Message::binary(bytes.as_slice()),
            Message::text(unknown.to_string()),
        ]
        .into_iter()
        .filter_map(prelude_frame)
        .collect();
        assert_eq!(
            frames,
            [
                WireFrame::Control(status),
                WireFrame::Bytes(bytes.to_vec()),
                WireFrame::Control(unknown),
            ],
            "the prelude reader must preserve every non-program data frame"
        );
    }

    /// Attach frames through `ready`, in wire order, excluding program updates.
    async fn read_prelude(socket: &mut TerminalClient) -> Vec<WireFrame> {
        use futures::StreamExt;
        let mut frames = Vec::new();
        loop {
            let message = tokio::time::timeout(PROBE_BUDGET, socket.next())
                .await
                .expect("attach prelude arrives")
                .expect("socket stays open through the prelude")
                .expect("prelude frame");
            let Some(frame) = prelude_frame(message) else {
                continue;
            };
            let ready = frame.control_type() == Some("ready");
            frames.push(frame);
            if ready {
                return frames;
            }
        }
    }

    fn ready_size(frames: &[WireFrame]) -> (u64, u64) {
        let Some(WireFrame::Control(ready)) = frames.last() else {
            panic!("a prelude ends with ready: {:?}", wire_shape(frames));
        };
        (
            ready["cols"].as_u64().expect("ready cols"),
            ready["rows"].as_u64().expect("ready rows"),
        )
    }

    /// What a socket reads after `ready`: each `resize` echo's size in order,
    /// and the terminal bytes.
    #[derive(Default)]
    struct LiveFrames {
        resizes: Vec<(u64, u64)>,
        bytes: Vec<u8>,
    }

    impl LiveFrames {
        /// Read live frames until `done` holds. A wait that runs out fails
        /// naming `what` and everything read so far.
        async fn read_until(
            &mut self,
            socket: &mut TerminalClient,
            what: &str,
            done: impl Fn(&Self) -> bool,
        ) {
            use futures::StreamExt;
            let deadline = Instant::now() + PROBE_BUDGET;
            while !done(self) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let message = match tokio::time::timeout(remaining, socket.next()).await {
                    Ok(Some(Ok(message))) => message,
                    Ok(Some(Err(error))) => self.fail(what, &format!("the socket failed: {error}")),
                    Ok(None) => self.fail(what, "the socket closed"),
                    Err(_) => self.fail(what, &format!("nothing more within {PROBE_BUDGET:?}")),
                };
                match message {
                    tokio_tungstenite::tungstenite::Message::Binary(data) => {
                        self.bytes.extend_from_slice(&data);
                    }
                    tokio_tungstenite::tungstenite::Message::Text(text) => {
                        let frame: serde_json::Value =
                            serde_json::from_str(&text).expect("json control frame");
                        if frame["type"] == "resize" {
                            self.resizes.push((
                                frame["cols"].as_u64().expect("resize cols"),
                                frame["rows"].as_u64().expect("resize rows"),
                            ));
                        }
                    }
                    _ => {}
                }
            }
        }

        fn fail(&self, what: &str, why: &str) -> ! {
            panic!(
                "{what}: {why}; resize echoes {:?}, terminal output {:?}",
                self.resizes,
                String::from_utf8_lossy(&self.bytes)
            );
        }

        /// Send a Resize frame to `size` (distinct from every size the test
        /// expects before it) and read until its echo; return the echoes read
        /// before that one. The session's one PTY controller runs its commands
        /// in order and the socket reads client frames only after the prelude,
        /// so those are exactly the attach's: its resize, when it makes one,
        /// then the redraw nudge's.
        async fn resizes_before(
            &mut self,
            socket: &mut TerminalClient,
            size: (u64, u64),
        ) -> Vec<(u64, u64)> {
            send_resize(socket, size).await;
            self.read_until(
                socket,
                &format!("the Resize frame to {}x{} echoes", size.0, size.1),
                |live| live.resizes.last() == Some(&size),
            )
            .await;
            self.resizes[..self.resizes.len() - 1].to_vec()
        }

        /// What the WINCH reporter printed, in order: `stty size`, rows then
        /// columns.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        fn winch_reports(&self) -> Vec<String> {
            String::from_utf8_lossy(&self.bytes)
                .split("<WINCH ")
                .skip(1)
                .filter_map(|rest| rest.split_once('>').map(|(size, _)| size.to_string()))
                .collect()
        }
    }

    /// A foreground program that repaints the way a full-screen one does: its
    /// SIGWINCH handler only sets a flag, and its loop, seeing the flag,
    /// prints the size `stty` reads then, so a test sees the size the program
    /// repaints at. The handler does nothing else because, driven on a bare
    /// PTY through the controller's resize sequence pinned to one CPU with the
    /// gap between signals swept, a reporter whose trap ran `stty` itself went
    /// silent in some trials and this one in none: a signal during this loop's
    /// report sets the flag again, and the next report reads the latest size.
    /// The report pipes `stty` into `sed` rather than using a command
    /// substitution: under a burst of WINCH signals, bash 5.2 (Ubuntu 24.04's)
    /// with a `"$(stty size)"` report exits with "unexpected EOF while looking
    /// for matching `)'" in about half of trials, and this form in none.
    /// `<ARMED>` says the trap is in place.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    const WINCH_REPORTER: &str = r#"trap 'w=1' WINCH; printf '<ARMED>\n'; while :; do if [ -n "$w" ]; then w=; stty size | sed 's/.*/<WINCH &>/'; fi; sleep 0.05; done"#;

    pub(super) fn create_quiet_terminal(state: &AppState, command: &str) -> AttachHandle {
        create_terminal_at(state, command, pty_size(Some(80), Some(24)))
    }

    fn create_terminal_at(state: &AppState, command: &str, size: PtySize) -> AttachHandle {
        state
            .terminal_sessions
            .create(CreateOptions {
                size,
                tab_name: None,
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some(command.into()),
                env: BTreeMap::new(),
                profile: None,
            })
            .expect("spawn terminal")
    }

    /// Spawn the WINCH reporter at 80x24 with nobody attached, once its trap
    /// is armed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn spawn_winch_reporter(state: &AppState) -> String {
        let mut spawned = create_quiet_terminal(state, WINCH_REPORTER);
        let out = collect_until(&mut spawned, "<ARMED>", PROBE_BUDGET).await;
        assert!(
            out.contains("<ARMED>"),
            "the WINCH reporter never armed its trap: {out:?}"
        );
        spawned.id().to_owned()
    }

    // The attach prelude on the wire: the session frame, the retained replay,
    // the alt-screen prelude, the private-mode re-assert, then `ready`, and
    // the redraw nudge's repaint after it (the socket reads session events only
    // once the prelude is sent). The replay is empty in the alt screen, so one
    // session carries the replay and another the alt-screen prelude. A socket
    // declaring the size the PTY already has resizes nothing.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_attach_prelude_sends_its_frames_in_order_then_redraws() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;

        let shell = spawn_winch_reporter(&state).await;
        assert!(state.terminal_sessions.inject_output(&shell, b"\x1b[?1h"));
        assert!(state
            .terminal_sessions
            .inject_output(&shell, b"__RETAINED__\n"));
        let mut socket =
            dial_terminal(address, &format!("cols=80&rows=24&session={shell}&since=0")).await;
        let frames = read_prelude(&mut socket).await;
        let shape = wire_shape(&frames);
        let Some(WireFrame::Control(session)) = frames.first() else {
            panic!("the prelude opens with the session frame: {shape:?}");
        };
        assert_eq!(
            session["type"], "session",
            "the prelude opens with the session frame: {shape:?}"
        );
        let bytes: Vec<&[u8]> = frames[1..frames.len() - 1]
            .iter()
            .map(|frame| match frame {
                WireFrame::Bytes(bytes) => bytes.as_slice(),
                WireFrame::Control(_) => {
                    panic!("only terminal bytes sit between the session frame and ready: {shape:?}")
                }
            })
            .collect();
        assert_eq!(
            bytes.last().copied(),
            Some(&b"\x1b[?1h"[..]),
            "the private-mode re-assert follows the replay as the last bytes before ready: {shape:?}"
        );
        let seq = usize::try_from(session["seq"].as_u64().expect("session seq")).expect("seq");
        let whole = state
            .terminal_sessions
            .attach(&shell, Some(0))
            .expect("session is live");
        let ring = whole.replay.concat();
        assert_eq!(
            String::from_utf8_lossy(&bytes[..bytes.len() - 1].concat()),
            String::from_utf8_lossy(&ring[..seq]),
            "the replay after the session frame is everything the session printed: {shape:?}"
        );
        assert_eq!(ready_size(&frames), (80, 24));
        let mut live = LiveFrames::default();
        assert_eq!(
            live.resizes_before(&mut socket, (81, 25)).await,
            vec![(80, 24)],
            "a socket declaring the PTY's own size resizes nothing: the one echo is the redraw's"
        );

        let alt = create_quiet_terminal(&state, "sleep 600").id().to_owned();
        assert!(state
            .terminal_sessions
            .inject_output(&alt, b"__HISTORY__\n"));
        assert!(state
            .terminal_sessions
            .inject_output(&alt, b"\x1b[?1049h\x1b[?1000h"));
        let mut alt_socket =
            dial_terminal(address, &format!("cols=80&rows=24&session={alt}&since=0")).await;
        let alt_frames = read_prelude(&mut alt_socket).await;
        assert_eq!(
            wire_shape(&alt_frames),
            wire_shape(&[
                WireFrame::Control(serde_json::json!({ "type": "session" })),
                WireFrame::Bytes(ALT_SCREEN_ATTACH_PRELUDE.to_vec()),
                WireFrame::Bytes(b"\x1b[?1000h".to_vec()),
                WireFrame::Control(serde_json::json!({ "type": "ready" })),
            ]),
            "in the alt screen the prelude is the session frame, the alt-screen prelude, then the re-assert"
        );

        drop(whole);
        state.terminal_sessions.close(&shell, CloseReason::Explicit);
        state.terminal_sessions.close(&alt, CloseReason::Explicit);
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_replay_bytes_counts_only_the_replayed_ring_chunks() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let terminal = create_quiet_terminal(&state, "sleep 600");
        let id = terminal.id();
        let prefix = b"__OLDER__\x1b[?1h";
        assert!(state.terminal_sessions.inject_output(id, prefix));
        let chunks: &[&[u8]] = &[b"__FIRST__", b"\xc3\xa9\n", b"__LAST__\n"];
        for chunk in chunks {
            assert!(state.terminal_sessions.inject_output(id, chunk));
        }
        let mut socket = dial_terminal(
            address,
            &format!(
                "cols=80&rows=24&session={id}&since={}&generation={}",
                prefix.len(),
                terminal.generation
            ),
        )
        .await;
        let frames = read_prelude(&mut socket).await;
        let WireFrame::Control(session) = &frames[0] else {
            panic!("session frame comes first: {:?}", wire_shape(&frames));
        };
        assert_eq!(session["type"], "session");
        let mut replay = Vec::new();
        for frame in &frames[1..frames.len() - 1] {
            let WireFrame::Bytes(bytes) = frame else {
                panic!("only replay bytes follow the session frame");
            };
            replay.extend_from_slice(bytes);
        }
        assert_eq!(
            String::from_utf8_lossy(&replay),
            String::from_utf8_lossy(&chunks.concat()),
            "a resume of the live generation gets its delta and, as a live recovery, no mode \
             reassert after it"
        );
        assert_eq!(
            wire_shape(&frames[frames.len() - 1..]),
            wire_shape(&[WireFrame::Control(serde_json::json!({ "type": "ready" }))])
        );
        assert_eq!(
            session["replay_bytes"].as_u64(),
            Some(replay.len() as u64),
            "replay_bytes counts the ring bytes on the socket"
        );
        state.terminal_sessions.close(id, CloseReason::Explicit);
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_replay_bytes_is_zero_for_an_alternate_screen_prelude() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let terminal = create_quiet_terminal(&state, "sleep 600");
        let id = terminal.id();
        assert!(state.terminal_sessions.inject_output(id, b"__HISTORY__\n"));
        assert!(state
            .terminal_sessions
            .inject_output(id, b"\x1b[?1049h\x1b[?1000h"));
        let mut socket =
            dial_terminal(address, &format!("cols=80&rows=24&session={id}&since=0")).await;
        let frames = read_prelude(&mut socket).await;
        assert_eq!(
            wire_shape(&frames),
            wire_shape(&[
                WireFrame::Control(serde_json::json!({ "type": "session" })),
                WireFrame::Bytes(ALT_SCREEN_ATTACH_PRELUDE.to_vec()),
                WireFrame::Bytes(b"\x1b[?1000h".to_vec()),
                WireFrame::Control(serde_json::json!({ "type": "ready" })),
            ])
        );
        let WireFrame::Control(session) = &frames[0] else {
            unreachable!();
        };
        assert_eq!(
            session["replay_bytes"].as_u64(),
            Some(0),
            "replay_bytes excludes the alternate-screen prelude and mode reassert"
        );
        state.terminal_sessions.close(id, CloseReason::Explicit);
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_replay_bytes_is_zero_at_the_ring_end() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let terminal = create_quiet_terminal(&state, "sleep 600");
        let id = terminal.id();
        let history = b"__HISTORY__\n\x1b[?1h";
        assert!(state.terminal_sessions.inject_output(id, history));
        let mut socket = dial_terminal(
            address,
            &format!(
                "cols=80&rows=24&session={id}&since={}&generation={}",
                history.len(),
                terminal.generation
            ),
        )
        .await;
        let frames = read_prelude(&mut socket).await;
        assert_eq!(
            wire_shape(&frames),
            wire_shape(&[
                WireFrame::Control(serde_json::json!({ "type": "session" })),
                WireFrame::Control(serde_json::json!({ "type": "ready" })),
            ]),
            "a resume of the live generation at the ring end gets, as a live recovery, no \
             mode reassert"
        );
        let WireFrame::Control(session) = &frames[0] else {
            unreachable!();
        };
        assert_eq!(session["seq"].as_u64(), Some(history.len() as u64));
        assert_eq!(
            session["replay_bytes"].as_u64(),
            Some(0),
            "replay_bytes is zero when the cursor already names the ring end"
        );
        state.terminal_sessions.close(id, CloseReason::Explicit);
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_replay_bytes_after_restart_excludes_reset_and_modes() {
        use chan_library::terminal_sessions::{arm_attach_seam, AttachSeam};

        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let terminal = create_quiet_terminal(&state, "sleep 600");
        let id = terminal.id().to_owned();
        let mut socket =
            dial_terminal(address, &format!("cols=80&rows=24&session={id}&since=0")).await;
        let initial = read_prelude(&mut socket).await;
        let WireFrame::Control(initial_session) = &initial[0] else {
            panic!("initial attach starts with session");
        };
        let mut first_live = LiveFrames::default();
        first_live
            .read_until(&mut socket, "the first attach's redraw resize", |live| {
                !live.resizes.is_empty()
            })
            .await;
        let replay = b"__RESTARTED__\xc3\xa9\x1b[?1h";
        let registry = state.terminal_sessions.clone();
        let inject_id = id.clone();
        arm_attach_seam(&id, AttachSeam::AttachBeforeRingLock, move || {
            assert!(registry.inject_output(&inject_id, replay));
        });
        assert!(state
            .terminal_sessions
            .restart(&id, Default::default())
            .expect("restart quiet terminal"));
        let frames = read_prelude(&mut socket).await;
        assert_eq!(
            wire_shape(&frames),
            wire_shape(&[
                WireFrame::Bytes(RESET_TERMINAL.to_vec()),
                WireFrame::Control(serde_json::json!({ "type": "session" })),
                WireFrame::Bytes(replay.to_vec()),
                WireFrame::Bytes(b"\x1b[?1h".to_vec()),
                WireFrame::Control(serde_json::json!({ "type": "ready" })),
            ]),
            "reset bytes precede the new session and its replay on the same socket"
        );
        let WireFrame::Control(session) = &frames[1] else {
            unreachable!();
        };
        assert_eq!(session["id"], initial_session["id"]);
        assert_ne!(session["generation"], initial_session["generation"]);
        assert_eq!(session["replay_bytes"].as_u64(), Some(replay.len() as u64));
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_close_reason_from_detach_is_parked() {
        use chan_library::terminal_sessions::{
            current_boot_id, FdStorePark, FdStoreParker, RecordedChildIdentity,
        };
        use futures::StreamExt;
        use std::os::fd::{BorrowedFd, OwnedFd};

        #[derive(Clone, Default)]
        struct Store(Arc<std::sync::Mutex<BTreeMap<String, OwnedFd>>>);
        impl FdStorePark for Store {
            fn park(&self, fds: &[(&str, BorrowedFd<'_>)]) -> bool {
                let mut stored = self.0.lock().unwrap();
                for (name, fd) in fds {
                    stored.insert((*name).into(), fd.try_clone_to_owned().unwrap());
                }
                true
            }
            fn unpark(&self, names: &[&str]) {
                let mut stored = self.0.lock().unwrap();
                for name in names {
                    stored.remove(*name);
                }
            }
            fn adopt(&self, _name: &str) -> bool {
                true
            }
            fn changed(&self) {}
        }
        struct ChildCleanup(OwnedFd);
        impl Drop for ChildCleanup {
            fn drop(&mut self) {
                let _ = rustix::process::pidfd_send_signal(&self.0, rustix::process::Signal::KILL);
            }
        }

        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let store = Store::default();
        state
            .terminal_sessions
            .install_fd_parker(FdStoreParker::new(store.clone()));
        let terminal = state
            .terminal_sessions
            .create(CreateOptions {
                size: pty_size(Some(80), Some(24)),
                tab_name: None,
                tab_group: None,
                window_id: Some("parked-close-window".into()),
                mcp_env: false,
                cwd: None,
                command: Some("sleep 600".into()),
                env: BTreeMap::new(),
                profile: None,
            })
            .expect("spawn parked terminal");
        let entries = state.terminal_sessions.fdstore_manifest_sessions("test");
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        let _child = ChildCleanup(
            RecordedChildIdentity {
                boot_id: current_boot_id(),
                start_time: entry.child_start_time,
            }
            .pin(
                entry.meta.child_pid.expect("owned child"),
                current_boot_id().as_deref(),
            )
            .unwrap(),
        );
        state
            .terminal_sessions
            .fdstore_manifest_committed("test", &entries);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let mut socket =
            dial_terminal(address, &format!("session={}&since=0", terminal.id())).await;
        read_prelude(&mut socket).await;
        assert_eq!(state.terminal_sessions.detach_parked_sessions(), 1);
        let closed = tokio::time::timeout(PROBE_BUDGET, async {
            while let Some(message) = socket.next().await {
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message.unwrap() {
                    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if frame["type"] == "closed" {
                        return frame;
                    }
                }
            }
            panic!("socket ended without a closed frame");
        })
        .await;
        server.abort();
        assert_eq!(
            closed.expect("detach sends a closed frame")["reason"],
            "parked",
            "a detach preserves the attached PTY for restore"
        );
    }

    #[cfg(target_os = "linux")]
    fn restored_replay_fixture(replay: &[u8], exact: bool) -> (Arc<AppState>, String, u64) {
        use chan_library::terminal_sessions::{FdStorePark, FdStoreParker, FdStoreSessionImport};
        use std::os::fd::{BorrowedFd, OwnedFd};

        #[derive(Clone, Default)]
        struct Store(Arc<std::sync::Mutex<BTreeMap<String, OwnedFd>>>);
        impl FdStorePark for Store {
            fn park(&self, fds: &[(&str, BorrowedFd<'_>)]) -> bool {
                let mut stored = self.0.lock().expect("stored descriptors");
                for (name, fd) in fds {
                    stored.insert(
                        (*name).into(),
                        fd.try_clone_to_owned().expect("duplicate fd"),
                    );
                }
                true
            }
            fn unpark(&self, names: &[&str]) {
                let mut stored = self.0.lock().expect("stored descriptors");
                for name in names {
                    stored.remove(*name);
                }
            }
            fn adopt(&self, _name: &str) -> bool {
                true
            }
            fn changed(&self) {}
        }

        let original = crate::state::test_support::make_test_state(false);
        let store = Store::default();
        original
            .terminal_sessions
            .install_fd_parker(FdStoreParker::new(store.clone()));
        let terminal = original
            .terminal_sessions
            .create(CreateOptions {
                size: pty_size(Some(80), Some(24)),
                tab_name: None,
                tab_group: None,
                window_id: Some("ring-import-window".into()),
                mcp_env: false,
                cwd: None,
                command: Some("sleep 600".into()),
                env: BTreeMap::new(),
                profile: None,
            })
            .expect("spawn parked terminal");
        let id = terminal.id().to_owned();
        assert!(original.terminal_sessions.inject_output(&id, replay));
        let mut entries = original.terminal_sessions.fdstore_manifest_sessions("test");
        assert_eq!(entries.len(), 1);
        original
            .terminal_sessions
            .fdstore_manifest_committed("test", &entries);
        assert_eq!(original.terminal_sessions.detach_parked_sessions(), 1);
        let entry = entries.pop().expect("parked manifest entry");
        let import = {
            let mut fds = store.0.lock().expect("stored descriptors");
            FdStoreSessionImport {
                child_identity: chan_library::terminal_sessions::RecordedChildIdentity {
                    boot_id: chan_library::terminal_sessions::current_boot_id(),
                    start_time: entry.child_start_time,
                },
                master_fd: fds.remove(&entry.fd_name).expect("parked PTY"),
                ring_fd: exact.then(|| {
                    fds.remove(entry.ring_fd_name.as_ref().expect("ring name"))
                        .expect("parked ring")
                }),
                meta: entry.meta,
                // An exact import reads the usable ring; a lossy import uses this tail.
                replay: if exact { Vec::new() } else { replay.to_vec() },
                sealed_manifest: exact,
            }
        };
        let state = crate::state::test_support::make_test_state(false);
        let restored = state
            .terminal_sessions
            .restore_fdstore_sessions(vec![import]);
        assert_eq!(restored.restored, 1, "skipped: {:?}", restored.skipped);
        assert!(restored.abandoned_ring_fds.is_empty());
        (state, id, terminal.generation)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_replay_bytes_after_import_counts_the_usable_ring() {
        let _gate = pty_test_lock();
        let replay = b"__IMPORTED__\xc3\xa9\x1b[?1h";
        let (state, id, generation) = restored_replay_fixture(replay, true);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let mut socket =
            dial_terminal(address, &format!("cols=80&rows=24&session={id}&since=0")).await;
        let frames = read_prelude(&mut socket).await;
        assert_eq!(
            wire_shape(&frames),
            wire_shape(&[
                WireFrame::Control(serde_json::json!({ "type": "session" })),
                WireFrame::Bytes(replay.to_vec()),
                WireFrame::Bytes(b"\x1b[?1h".to_vec()),
                WireFrame::Control(serde_json::json!({ "type": "ready" })),
            ])
        );
        let WireFrame::Control(session) = &frames[0] else {
            unreachable!();
        };
        assert_eq!(session["generation"].as_u64(), Some(generation));
        assert_eq!(session["seq"].as_u64(), Some(replay.len() as u64));
        assert_eq!(session["missed_bytes"].as_u64(), Some(0));
        assert_eq!(session["replay_bytes"].as_u64(), Some(replay.len() as u64));
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
    }

    #[cfg(target_os = "linux")]
    async fn assert_lossy_restore_prelude(replay: &[u8], since: u64) {
        let (state, id, generation) = restored_replay_fixture(replay, false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let mut socket = dial_terminal(
            address,
            &format!("cols=80&rows=24&session={id}&since={since}&generation={generation}"),
        )
        .await;
        let frames = read_prelude(&mut socket).await;
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();

        let session_at = frames
            .iter()
            .position(|frame| frame.control_type() == Some("session"))
            .expect("session frame");
        let WireFrame::Control(session) = &frames[session_at] else {
            unreachable!();
        };
        assert_ne!(session["generation"].as_u64(), Some(generation));
        assert_eq!(session["seq"].as_u64(), Some(replay.len() as u64));
        assert_eq!(session["replay_bytes"].as_u64(), Some(replay.len() as u64));
        assert_eq!(
            session["missed_bytes"].as_u64(),
            Some(since.saturating_sub(replay.len() as u64))
        );
        let mut expected = Vec::new();
        if !replay.is_empty() {
            expected.push(WireFrame::Bytes(RESET_TERMINAL.to_vec()));
        }
        expected.push(WireFrame::Control(serde_json::json!({ "type": "session" })));
        if !replay.is_empty() {
            expected.push(WireFrame::Bytes(replay.to_vec()));
        }
        if since > replay.len() as u64 {
            expected.push(WireFrame::Bytes(
                concat!(
                    "\x18\x1b7\x1b[?1049;1047;47l\x1b[?1l\x1b[?9l",
                    "\x1b[?1000l\x1b[?1001l\x1b[?1002l\x1b[?1003l\x1b[?1004l",
                    "\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l\x1b[?2004l"
                )
                .as_bytes()
                .to_vec(),
            ));
        }
        expected.push(WireFrame::Control(serde_json::json!({ "type": "ready" })));
        assert_eq!(
            wire_shape(&frames),
            wire_shape(&expected),
            "only a nonempty whole-ring replacement resets, exactly once before session"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restore_view_reset_preserves_a_skipped_alternate_screen_replay() {
        let _gate = pty_test_lock();
        let replay = b"history row\r\n\x1b[?1049h\x1b[>8utui\x1b[?1h";
        let (state, id, generation) = restored_replay_fixture(replay, false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let mut socket = dial_terminal(
            address,
            &format!("cols=80&rows=24&session={id}&since=80&generation={generation}"),
        )
        .await;
        let frames = read_prelude(&mut socket).await;
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();

        assert_eq!(
            wire_shape(&frames),
            wire_shape(&[
                WireFrame::Control(serde_json::json!({ "type": "session" })),
                WireFrame::Bytes(ALT_SCREEN_ATTACH_PRELUDE.to_vec()),
                WireFrame::Bytes(b"\x1b[?1h".to_vec()),
                WireFrame::Control(serde_json::json!({ "type": "ready" })),
            ])
        );
        let WireFrame::Control(session) = &frames[0] else {
            unreachable!();
        };
        assert_ne!(session["generation"].as_u64(), Some(generation));
        assert_eq!(session["seq"].as_u64(), Some(replay.len() as u64));
        assert_eq!(session["replay_bytes"].as_u64(), Some(0));
        assert_eq!(session["missed_bytes"].as_u64(), Some(0));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restore_view_reset_precedes_a_lossy_replacement() {
        let _gate = pty_test_lock();
        assert_lossy_restore_prelude(b"\x1b[>8uretained row\r\n", 40).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restore_view_reset_precedes_a_zero_missed_replacement() {
        let _gate = pty_test_lock();
        let replay = b"\x1b[>8uretained row\r\n";
        assert_lossy_restore_prelude(replay, replay.len() as u64).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restore_view_reset_preserves_an_empty_replay() {
        let _gate = pty_test_lock();
        assert_lossy_restore_prelude(b"", 0).await;
        assert_lossy_restore_prelude(b"", 8).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restore_view_reset_preserves_an_exact_restore_redial() {
        let _gate = pty_test_lock();
        let replay = b"\x1b[>8uretained row\r\n";
        let (state, id, generation) = restored_replay_fixture(replay, true);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let mut socket = dial_terminal(
            address,
            &format!(
                "cols=80&rows=24&session={id}&since={}&generation={generation}",
                replay.len()
            ),
        )
        .await;
        let frames = read_prelude(&mut socket).await;
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
        assert_eq!(wire_shape(&frames), vec!["session", "ready"]);
        let WireFrame::Control(session) = &frames[0] else {
            unreachable!();
        };
        assert_eq!(session["generation"].as_u64(), Some(generation));
        assert_eq!(session["missed_bytes"].as_u64(), Some(0));
        assert_eq!(session["replay_bytes"].as_u64(), Some(0));
    }

    // A Resize frame resizes the PTY: the session echoes the new size and the
    // foreground program reads it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resize_frame_resizes_the_pty() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let shell = spawn_winch_reporter(&state).await;
        let mut socket =
            dial_terminal(address, &format!("cols=80&rows=24&session={shell}&since=0")).await;
        read_prelude(&mut socket).await;

        let mut live = LiveFrames::default();
        live.resizes_before(&mut socket, (132, 43)).await;
        live.read_until(
            &mut socket,
            "the program reads the Resize frame's 132x43",
            |live| live.winch_reports().iter().any(|size| size == "43 132"),
        )
        .await;

        state.terminal_sessions.close(&shell, CloseReason::Explicit);
        server.abort();
    }

    // A reattach at a size other than the PTY's gives the PTY the client's
    // size before the prelude's redraw nudge, so the program's first repaint
    // after the attach lands at the size the renderer has, and `ready` carries
    // that size. The PTY was created at 80x24 and nobody attached since, so
    // nothing earlier is still repainting.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reattach_at_a_new_size_resizes_the_pty_before_the_redraw() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let shell = spawn_winch_reporter(&state).await;
        let mut socket = dial_terminal(
            address,
            &format!("cols=120&rows=40&session={shell}&since=0"),
        )
        .await;
        let frames = read_prelude(&mut socket).await;
        assert_eq!(
            ready_size(&frames),
            (120, 40),
            "ready carries the size the client declared"
        );

        let mut live = LiveFrames::default();
        live.read_until(
            &mut socket,
            "the program repaints after the attach",
            |live| !live.winch_reports().is_empty(),
        )
        .await;
        assert_eq!(
            live.resizes_before(&mut socket, (100, 30)).await,
            vec![(120, 40), (120, 40)],
            "the attach resizes the 80x24 PTY to the client's 120x40, then the redraw repaints at it"
        );
        let first = live.winch_reports()[0].clone();
        assert!(
            first.ends_with(" 120"),
            "the program's first repaint after the attach reads the client's 120 columns, got {first:?}"
        );

        state.terminal_sessions.close(&shell, CloseReason::Explicit);
        server.abort();
    }

    // An in-place restart re-attaches the socket to a PTY relaunched at the
    // size the old one had last. The re-attach resizes it to the size this
    // socket declared last, the query's or a later Resize frame's, before the
    // redraw nudge, and `ready` carries that size.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_reattach_resizes_the_pty_to_the_sockets_last_size() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let id = create_quiet_terminal(&state, "sleep 600").id().to_owned();
        let mut socket =
            dial_terminal(address, &format!("cols=120&rows=40&session={id}&since=0")).await;
        read_prelude(&mut socket).await;
        let mut live = LiveFrames::default();
        live.resizes_before(&mut socket, (110, 35)).await;
        // Another client resizes the PTY after this socket's last Resize frame.
        state
            .terminal_sessions
            .attach(&id, None)
            .expect("session is live")
            .resize(pty_size(Some(90), Some(30)));
        live.read_until(&mut socket, "the other client's 90x30 echoes", |live| {
            live.resizes.last() == Some(&(90, 30))
        })
        .await;

        assert_eq!(
            state
                .terminal_sessions
                .restart(&id, RestartOverrides::default())
                .ok(),
            Some(true),
            "the session restarts in place"
        );
        let frames = read_prelude(&mut socket).await;
        assert_eq!(
            ready_size(&frames),
            (110, 35),
            "the re-attach's ready carries the size the socket declared last: {:?}",
            wire_shape(&frames)
        );
        assert_eq!(
            LiveFrames::default()
                .resizes_before(&mut socket, (100, 30))
                .await,
            vec![(110, 35), (110, 35)],
            "the re-attach resizes the relaunched 90x30 PTY to the socket's 110x35, then redraws"
        );

        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
    }

    // The pane-split shape: a window re-attaching narrower than the PTY
    // shrinks it before the redraw nudge, so the repaint lands at the size
    // the narrower renderer has.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reattach_at_a_smaller_size_shrinks_the_pty_before_the_redraw() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let id = create_terminal_at(&state, "sleep 600", pty_size(Some(120), Some(40)))
            .id()
            .to_owned();
        let mut socket =
            dial_terminal(address, &format!("cols=60&rows=20&session={id}&since=0")).await;
        let frames = read_prelude(&mut socket).await;
        assert_eq!(
            ready_size(&frames),
            (60, 20),
            "ready carries the size the client declared"
        );
        assert_eq!(
            LiveFrames::default()
                .resizes_before(&mut socket, (100, 30))
                .await,
            vec![(60, 20), (60, 20)],
            "the attach shrinks the 120x40 PTY to the client's 60x20, then the redraw repaints at it"
        );

        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
    }

    /// Each side's socket buffer in the restart race test, small and fixed
    /// (setting it turns the kernel's autotuning off), so an output much larger
    /// than both cannot be written until the client reads it.
    const SMALL_SOCKET_BUFFER: u32 = 64 * 1024;

    /// Serve `/api/terminal/ws` from a listener whose accepted sockets inherit
    /// a [`SMALL_SOCKET_BUFFER`] send buffer.
    pub(super) async fn serve_terminal_route_with_small_buffers(
        state: Arc<AppState>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let socket = tokio::net::TcpSocket::new_v4().expect("tcp socket");
        socket
            .set_send_buffer_size(SMALL_SOCKET_BUFFER)
            .expect("small send buffer");
        socket
            .bind("127.0.0.1:0".parse().expect("loopback address"))
            .expect("bind terminal route");
        let listener = socket.listen(16).expect("listen terminal route");
        let address = listener.local_addr().expect("terminal route address");
        let app = axum::Router::new()
            .route("/api/terminal/ws", axum::routing::get(api_terminal_ws))
            .with_state(state);
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve terminal route");
        });
        (address, server)
    }

    /// Dial a terminal socket over a connection whose receive buffer is
    /// [`SMALL_SOCKET_BUFFER`].
    pub(super) async fn dial_terminal_with_small_buffer(
        address: std::net::SocketAddr,
        query: &str,
    ) -> TerminalClient {
        let socket = tokio::net::TcpSocket::new_v4().expect("tcp socket");
        socket
            .set_recv_buffer_size(SMALL_SOCKET_BUFFER)
            .expect("small receive buffer");
        let stream = socket
            .connect(address)
            .await
            .expect("connect terminal route");
        tokio_tungstenite::client_async(
            format!("ws://{address}/api/terminal/ws?{query}"),
            tokio_tungstenite::MaybeTlsStream::Plain(stream),
        )
        .await
        .expect("connect terminal socket")
        .0
    }

    // Two windows co-view a terminal and an in-place restart re-attaches both.
    // Each re-attach fits the relaunched PTY to its own size, so the PTY must
    // end at the size of the socket that fitted last, the size its `ready`
    // names. The test fixes the order: both sockets are blocked sending an
    // output their clients have not read, and each is released only when the
    // test reads it, the first before the second. It also holds the PTY
    // controller busy with redraws, so the first socket's resize is still
    // queued, not applied, when the second socket fits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_last_socket_to_fit_after_a_restart_sets_the_pty_size() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route_with_small_buffers(state.clone()).await;
        let id = create_quiet_terminal(&state, "sleep 600").id().to_owned();
        let mut first = dial_terminal_with_small_buffer(
            address,
            &format!("cols=100&rows=30&session={id}&since=0"),
        )
        .await;
        read_prelude(&mut first).await;
        let mut second = dial_terminal_with_small_buffer(
            address,
            &format!("cols=120&rows=40&session={id}&since=0"),
        )
        .await;
        read_prelude(&mut second).await;
        // The second socket's resize and redraw both echo 120x40 once the
        // controller has run them, so the PTY is at 120x40 for the restart.
        LiveFrames::default()
            .read_until(&mut second, "the second socket's 120x40 settles", |live| {
                live.resizes
                    .iter()
                    .filter(|size| **size == (120, 40))
                    .count()
                    >= 2
            })
            .await;

        assert!(state
            .terminal_sessions
            .inject_output(&id, &vec![b'x'; 1024 * 1024]));
        assert_eq!(
            state
                .terminal_sessions
                .restart(&id, RestartOverrides::default())
                .ok(),
            Some(true),
            "the session restarts in place"
        );
        let mut relaunched = state
            .terminal_sessions
            .attach(&id, None)
            .expect("the relaunched session is live");
        for _ in 0..20 {
            relaunched.request_redraw();
        }

        let first_frames = read_prelude(&mut first).await;
        assert_eq!(ready_size(&first_frames), (100, 30));
        let second_frames = read_prelude(&mut second).await;
        assert_eq!(ready_size(&second_frames), (120, 40));

        // The echo of this input comes after every PTY command queued before
        // it, so the last resize event before it is the size the PTY ends at.
        relaunched.send_input(b"__FITTED__");
        let mut last_size = None;
        let mut output = String::new();
        let deadline = Instant::now() + PROBE_BUDGET;
        while !output.contains("__FITTED__") {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, relaunched.rx.recv()).await {
                Ok(Ok(SessionEvent::Resize(size))) => last_size = Some((size.cols, size.rows)),
                Ok(Ok(SessionEvent::Output(data))) => {
                    output.push_str(&String::from_utf8_lossy(&data))
                }
                Ok(Ok(_)) => {}
                other => panic!("the input's echo never came: {other:?}; output {output:?}"),
            }
        }
        assert_eq!(
            last_size,
            Some((120, 40)),
            "the PTY ends at 120x40, the size of the socket that fitted last and the size its ready names"
        );

        drop(relaunched);
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
    }

    async fn size_after_queued_commands(session: &mut AttachHandle, marker: &str) -> (u16, u16) {
        session.send_input(marker.as_bytes());
        let mut last_size = None;
        let mut output = String::new();
        let deadline = Instant::now() + PROBE_BUDGET;
        while !output.contains(marker) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, session.rx.recv()).await {
                Ok(Ok(SessionEvent::Resize(size))) => last_size = Some((size.cols, size.rows)),
                Ok(Ok(SessionEvent::Output(data))) => {
                    output.push_str(&String::from_utf8_lossy(&data))
                }
                Ok(Ok(_)) => {}
                other => panic!("the input's echo never came: {other:?}; output {output:?}"),
            }
        }
        last_size.expect("the attach redraw echoes before the queued input")
    }

    // Reading each blocked socket releases its restart re-attach in order.
    // The PTY's input echo then brackets the resizes queued by that attach.
    async fn assert_conditional_restart(hidden_first: bool, resized: bool) {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route_with_small_buffers(state.clone()).await;
        let id = create_quiet_terminal(&state, "sleep 600").id().to_owned();
        let mut shown = dial_terminal_with_small_buffer(
            address,
            &format!("cols=100&rows=30&session={id}&since=0"),
        )
        .await;
        read_prelude(&mut shown).await;
        LiveFrames::default()
            .read_until(&mut shown, "the shown attach settles at 100x30", |live| {
                live.resizes == [(100, 30), (100, 30)]
            })
            .await;
        let mut hidden = dial_terminal_with_small_buffer(
            address,
            &format!("cols=120&rows=40&size_if_unset=true&session={id}&since=0"),
        )
        .await;
        read_prelude(&mut hidden).await;
        LiveFrames::default()
            .read_until(
                &mut hidden,
                "the refused candidate redraws at 100x30",
                |live| live.resizes == [(100, 30)],
            )
            .await;
        if resized {
            send_resize(&mut hidden, (120, 40)).await;
            LiveFrames::default()
                .read_until(
                    &mut hidden,
                    "the candidate's Resize frame applies",
                    |live| live.resizes.last() == Some(&(120, 40)),
                )
                .await;
            send_resize(&mut shown, (100, 30)).await;
            LiveFrames::default()
                .read_until(&mut shown, "the shown Resize frame follows it", |live| {
                    live.resizes.ends_with(&[(120, 40), (100, 30)])
                })
                .await;
        }

        assert!(state
            .terminal_sessions
            .inject_output(&id, &vec![b'x'; 1024 * 1024]));
        assert_eq!(
            state
                .terminal_sessions
                .restart(&id, RestartOverrides::default())
                .ok(),
            Some(true),
            "the session restarts in place"
        );
        let mut relaunched = state
            .terminal_sessions
            .attach(&id, None)
            .expect("the relaunched session is live");
        let (first, second, first_size, second_size) = if hidden_first {
            (&mut hidden, &mut shown, (120, 40), (100, 30))
        } else {
            (&mut shown, &mut hidden, (100, 30), (120, 40))
        };
        assert_eq!(ready_size(&read_prelude(first).await), first_size);
        assert_eq!(
            size_after_queued_commands(&mut relaunched, "__FIRST_FITTED__").await,
            (first_size.0 as u16, first_size.1 as u16),
            "the first re-attach sizes the unclaimed restarted PTY"
        );
        assert_eq!(ready_size(&read_prelude(second).await), second_size);
        let expected = if resized && !hidden_first {
            (120, 40)
        } else {
            (100, 30)
        };
        assert_eq!(
            size_after_queued_commands(&mut relaunched, "__SECOND_FITTED__").await,
            expected,
            "the shown size wins over a candidate; a socket that sent Resize fits unconditionally"
        );

        drop(relaunched);
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_refuses_a_conditional_size_after_the_shown_socket() {
        assert_conditional_restart(false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_replaces_a_conditional_size_before_the_shown_socket() {
        assert_conditional_restart(true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_fits_a_conditional_socket_unconditionally_after_resize() {
        assert_conditional_restart(false, true).await;
    }

    async fn hidden_attach_after_sizing(first_query: &str, resize_frame: bool) {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let spawned = create_quiet_terminal(&state, "sleep 600");
        let id = spawned.id();
        let mut first = dial_terminal(address, &format!("session={id}&{first_query}")).await;
        read_prelude(&mut first).await;
        let mut live = LiveFrames::default();
        live.read_until(&mut first, "the first attach redraw completes", |live| {
            live.resizes == [(80, 24)]
        })
        .await;
        if resize_frame {
            send_resize(&mut first, (80, 24)).await;
            live.read_until(&mut first, "the unchanged Resize frame echoes", |live| {
                live.resizes.len() == 2
            })
            .await;
            assert_eq!(live.resizes, [(80, 24), (80, 24)]);
        }
        let mut hidden = dial_terminal(
            address,
            &format!("session={id}&cols=120&rows=40&size_if_unset=true"),
        )
        .await;
        read_prelude(&mut hidden).await;
        let applied = LiveFrames::default()
            .resizes_before(&mut hidden, (100, 30))
            .await;
        state.terminal_sessions.close(id, CloseReason::Explicit);
        server.abort();
        assert_eq!(
            applied,
            [(80, 24)],
            "a hidden dial must leave a sized PTY unchanged; only its redraw echoes"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hidden_dial_preserves_a_shown_pages_unchanged_size() {
        hidden_attach_after_sizing("cols=80&rows=24", false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hidden_dial_preserves_the_first_hidden_dials_unchanged_size() {
        hidden_attach_after_sizing("cols=80&rows=24&size_if_unset=true", false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hidden_dial_preserves_an_unchanged_resize_frame() {
        hidden_attach_after_sizing("", true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hidden_dial_sizes_a_pty_no_page_has_sized() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let spawned = create_quiet_terminal(&state, "sleep 600");
        let id = spawned.id();
        let mut hidden = dial_terminal(
            address,
            &format!("session={id}&cols=120&rows=40&size_if_unset=true"),
        )
        .await;
        let prelude = read_prelude(&mut hidden).await;
        let applied = LiveFrames::default()
            .resizes_before(&mut hidden, (100, 30))
            .await;
        state.terminal_sessions.close(id, CloseReason::Explicit);
        server.abort();
        assert_eq!(ready_size(&prelude), (120, 40));
        assert_eq!(
            applied,
            [(120, 40), (120, 40)],
            "a hidden first dial must size the PTY before its redraw"
        );
    }

    // A client whose query declares no size says nothing about its renderer,
    // so its attach leaves the PTY at the size it has instead of shrinking it
    // to the spawn defaults.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_attach_that_declares_no_size_leaves_the_pty_alone() {
        let _gate = pty_test_lock();
        let state = crate::state::test_support::make_test_state(false);
        let (address, server) = serve_terminal_route(state.clone()).await;
        let mut spawned = create_quiet_terminal(&state, "sleep 600");
        let id = spawned.id().to_owned();
        spawned.resize(pty_size(Some(90), Some(30)));
        // The controller echoes a resize once it has applied it.
        let deadline = Instant::now() + PROBE_BUDGET;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, spawned.rx.recv()).await {
                Ok(Ok(SessionEvent::Resize(size))) if (size.cols, size.rows) == (90, 30) => break,
                Ok(Ok(_)) => {}
                other => panic!("the PTY never took 90x30: {other:?}"),
            }
        }

        let mut socket = dial_terminal(address, &format!("session={id}&since=0")).await;
        read_prelude(&mut socket).await;
        assert_eq!(
            LiveFrames::default()
                .resizes_before(&mut socket, (100, 30))
                .await,
            vec![(90, 30)],
            "an attach with no declared size resizes nothing: the one echo is the redraw's"
        );

        drop(spawned);
        state.terminal_sessions.close(&id, CloseReason::Explicit);
        server.abort();
    }
}
