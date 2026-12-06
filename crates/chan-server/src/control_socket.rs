//! First-party control socket for local `chan` CLI helpers.
//!
//! MCP stays scoped to workspace tools for external agents. This socket is
//! for UI commands from chan-spawned terminals, such as `cs open`,
//! where the command must target one frontend window in the already
//! running server process.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock, TryLockError};

use base64::Engine;
use chan_workspace::{Position, TeamConfig, Workspace};
use portable_pty::PtySize;
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::broadcast;
use tokio::task::{JoinHandle, JoinSet};

use crate::desktop_window_ops::DesktopWindowOp;
use crate::handover_bus::{HandoverBus, HandoverReply};
use crate::session_presence::{HandoverError, ParticipantState, SessionRegistry};
use crate::state::{StateAccessError, WorkspaceCell};
use crate::terminal_sessions::Registry as TerminalRegistry;
use crate::terminal_sessions::{AttachHandle, CreateOptions, RestartOverrides};
use crate::WindowRecord;

/// Settable handle to the terminal registry. The registry is built after
/// the control socket starts (it needs the control socket path for
/// `$CHAN_CONTROL_SOCKET`), so the caller passes an empty cell here and
/// fills it once the registry exists. Category-2 requests
/// (`cs term write` / `term list`) read it.
pub type TerminalRegistryCell = Arc<OnceLock<Arc<TerminalRegistry>>>;

// The control-socket wire contract (request + response) is shared with
// the `cs` client through chan-shell, so a tag/field rename moves in
// lockstep instead of silently breaking one side. The transport module abstracts Unix sockets and Windows named pipes behind shared bind, accept, connect, and split-stream operations.
pub use chan_shell::{ControlRequest, ControlResponse};
// The survey types are part of the same shared wire module; the handler
// pushes a SurveySpec to the SPA and formats the SurveyReply for the CLI.
// TeamOp tags the `cs terminal team` op (new | load).
use crate::routes::transfer::TransferRoot;
use chan_shell::{
    submit_writes, Identity, PaneOp, PastePrefer, ServeKind, SubmitAgent, SurveyReply, SurveySpec,
    TabDestination, TeamOp, MAX_CLIPBOARD_BYTES, MAX_CONTROL_REQUEST_BYTES,
    MAX_TERMINAL_WRITE_BYTES,
};

// Each variant name is its wire tag: serde renames it to the snake_case
// command string the SPA's `handleWindowCommand` matches on.
#[derive(Debug, Serialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum WindowCommand {
    SessionIdentify {
        request_id: String,
    },
    SessionIdentifyEnd {
        request_id: String,
    },
    /// Open a WINDOW, not a tab: sent to the window that asked for something
    /// which landed elsewhere, when the surface that has to create that window
    /// is the browser. chan-desktop ignores it -- its window watcher opens the
    /// row natively -- so the SPA branches on its own surface, exactly as the
    /// launcher's own window-mint does.
    OpenWindow {
        focus: bool,
        /// The window that was minted, so the tab can be named for it and a
        /// second command for the same window finds the tab already open.
        /// Named `window`, because the frame's own `window_id` is its TARGET:
        /// the window being told to open one.
        window: String,
        /// Route prefix of the tenant serving it.
        prefix: String,
        /// That tenant's bearer.
        token: String,
        /// What the tab will show, for the message when the browser blocks it.
        path: String,
    },
    OpenFile {
        path: String,
        focus: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        destination: Option<TabDestination>,
    },
    OpenBrowser {
        path: String,
        focus: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        select: Option<String>,
        #[serde(skip_serializing_if = "is_false")]
        enter: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        destination: Option<TabDestination>,
    },
    OpenGraph {
        focus: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        is_dir: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        destination: Option<TabDestination>,
    },
    OpenGraphLink {
        link: String,
        focus: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        destination: Option<TabDestination>,
    },
    OpenTermNew {
        focus: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tab_name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tab_group: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        spawn_command: Option<String>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        destination: Option<TabDestination>,
    },
    OpenDashboard {
        focus: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        carousel_index: Option<u32>,
        #[serde(skip_serializing_if = "is_false")]
        carousel_off: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        destination: Option<TabDestination>,
    },
    // `cs upload` / `cs download`: raise the Inspector upload / download UI in
    // the originating window, reusing the SPA's fileOps (not a parallel path).
    // On a workspace tenant `path` is workspace-relative ("" = workspace root);
    // on a standalone terminal it is a filesystem-absolute path with its leading
    // `/` stripped (the terminal-tenant route re-roots it). Upload targets a
    // directory; download carries `is_dir` (resolved server-side via stat) so
    // the SPA names the download correctly. Fire-and-forget like the open_*
    // commands.
    Upload {
        path: String,
        root: TransferRoot,
    },
    Download {
        path: String,
        is_dir: bool,
        root: TransferRoot,
    },
    // Raise the `cs terminal survey` overlay. The SurveySpec nests under
    // `survey` (it is camelCase, unlike the snake_case sibling fields, so
    // nesting keeps the two conventions from mixing in one object). The SPA
    // reads `frame.survey` and POSTs a SurveyReply to the reply route.
    OpenSurvey {
        survey: SurveySpec,
        // The terminal this survey targets, so the SPA can anchor a
        // per-terminal survey instead of one window-wide modal. `cs terminal
        // survey --tab-name=X` -> Some(X); a `--tab-group` broadcast (or no
        // specific tab) -> None, where the SPA keeps its window-wide fallback.
        // camelCase `tabName` on the wire, pinned with serde(rename) so a green
        // compile can't hide a wire mismatch.
        #[serde(rename = "tabName", skip_serializing_if = "Option::is_none")]
        tab_name: Option<String>,
    },
    // Close a stale survey overlay after the blocked control call is no longer
    // awaiting this window's reply. `survey_id` lets the SPA close only the
    // matching overlay; `tabName` mirrors `OpenSurvey` so tab-targeted surveys
    // stay per-terminal and group surveys close the window-wide slot.
    CloseSurvey {
        #[serde(rename = "surveyId")]
        survey_id: String,
        reason: SurveyCloseReason,
        #[serde(rename = "tabName", skip_serializing_if = "Option::is_none")]
        tab_name: Option<String>,
    },
    // Every survey still open in the target window when the frame is built,
    // empty when none is: a survey absent from the list has no request behind
    // it, and one listed may have closed since (its reply then answers 404).
    // Sent to one socket, never broadcast: when a window's socket attaches,
    // and when its pump lagged and may have skipped an `open_survey` or
    // `close_survey`.
    SurveySync {
        surveys: Vec<SurveySyncEntry>,
    },
    // `cs pane` layout query: the server asks the window for its current
    // tab/pane layout. The SPA reads its `layout` and POSTs the snapshot to
    // `POST /api/window/reply` echoing `request_id`, which fires the parked
    // window-bus oneshot. Not an `open_*` command (it queries, it does not
    // open a tab), hence the non-`Open` name and the `pane_query` wire tag.
    PaneQuery {
        request_id: String,
    },
    // `cs pane <exec>`: the server asks the window to APPLY a layout mutation
    // (new / focus / resize / equalize / swap / close). The op nests under
    // `op` (it is internally tagged on `kind`, so the SPA reads
    // `frame.op.kind`); the SPA applies it and POSTs the result echoing
    // `request_id`.
    PaneExec {
        request_id: String,
        op: PaneOp,
    },
    // A CLI `cs terminal team new|load` spawned a team server-side; tell
    // the window that owns it to SURFACE the agents by opening a terminal tab
    // per member ATTACHED to the already-spawned `session_id` (not a fresh
    // session), grouped under `group`. Fire-and-forget (no reply / no window
    // bus), like the `open_*` commands.
    TeamSpawned {
        focus: bool,
        group: String,
        members: Vec<SpawnedMember>,
        #[serde(skip_serializing_if = "Option::is_none")]
        destination: Option<TabDestination>,
    },
    // `POST /api/terminals/{session}/broadcast`: another window asked to flip
    // the broadcast toggle of a terminal THIS window owns. The broadcast state
    // lives in the owning window's tab (its `set-broadcast` WS frame drives
    // the flag), so the route addresses that window instead of flipping the
    // flag itself, and the window flips its tab, which re-syncs the flag and
    // lights the sign. Fire-and-forget, like the `open_*` commands.
    TerminalBroadcast {
        session_id: String,
        on: bool,
    },
    // `cs session handover`: a follower asked to take leadership; prompt THIS
    // (leader) window to accept or reject. The SPA shows the handover overlay
    // and POSTs the answer to `/api/session/handover/reply` echoing
    // `request_id`, which fires the parked handover-bus oneshot. snake_case
    // field names (like `pane_query`'s `request_id`), read by the SPA's
    // `handleWindowCommand`.
    HandoverPrompt {
        request_id: String,
        from_window_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        from_name: Option<String>,
    },
    // `cs export`: ask the window to render `path` to `format` and write the
    // result back into the workspace. The SPA renders through its
    // `format -> exporter` registry, uploads the bytes with the existing
    // `POST /api/fs/upload` (`replace_path` = `out`), then POSTs
    // `{ ok: true, out }` / `{ ok: false, error }` to `POST /api/window/reply`
    // echoing this frame's `id`, which fires the parked window-bus oneshot.
    // The `export-job` tag and the `id` payload key (not `request_id`) are
    // the frozen frame contract the SPA matches on; both paths are
    // workspace-relative and `out` is always the FINAL output path (the
    // server resolves the default before dispatch).
    #[serde(rename = "export-job")]
    ExportJob {
        id: String,
        path: String,
        format: String,
        out: String,
        guarded_upload: bool,
    },
    #[serde(rename = "export-stop")]
    ExportStop {
        id: String,
    },
    // `cs copy`: ask the window to write `data_b64` (base64 of the terminal's
    // stdin) onto the clipboard as `mime`. The SPA decodes it, writes via
    // `navigator.clipboard` (or the desktop's native arboard IPC), and POSTs
    // `{ ok }` / `{ error }` to `POST /api/window/reply` echoing `request_id`,
    // which fires the parked window-bus oneshot. Round-trips (not
    // fire-and-forget) so a clipboard denial surfaces as a CLI error.
    ClipboardWrite {
        request_id: String,
        mime: String,
        data_b64: String,
    },
    // `cs paste`: ask the window to read its clipboard back. `prefer` picks
    // the representation when several are present (image-first by default).
    // The SPA POSTs `{ mime, data_b64 }` (or `{ error }`) echoing
    // `request_id`; the CLI base64-decodes it to raw stdout.
    ClipboardRead {
        request_id: String,
        prefer: PastePrefer,
    },
    // `cs tunnel`: ask the window's native host (chan-desktop) to listen on
    // `bind_addr:desktop_port` of the DESKTOP machine and dial this devserver
    // back for every accepted connection. Fire-and-forget: the acknowledgement
    // arrives out of band, on the control WebSocket the desktop opens for
    // `tunnel_id` (see `chan_revtunnel::wire`). Addressing the window is also
    // how the one desktop is selected -- a window's webview belongs to exactly
    // one desktop process -- so a browser-only viewer simply never answers.
    TunnelOpen {
        tunnel_id: String,
        proto: chan_revtunnel::Proto,
        bind_addr: String,
        desktop_port: u16,
        devserver_port: u16,
        half_close: bool,
    },
}

/// One open survey in a [`WindowCommand::SurveySync`], in the shape
/// `open_survey` pushed it: the spec under `survey`, and `tabName` when the
/// survey targets one terminal (absent for a group survey's window-wide slot).
#[derive(Debug, Serialize)]
struct SurveySyncEntry {
    survey: SurveySpec,
    #[serde(rename = "tabName", skip_serializing_if = "Option::is_none")]
    tab_name: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum SurveyCloseReason {
    Cancelled,
    TimedOut,
    AnsweredElsewhere,
}

/// One spawned team member in a [`WindowCommand::TeamSpawned`]: the tab name
/// (the registry-settled member handle, so the surfaced tab title matches the
/// PTY's $CHAN_TAB_NAME even when a live collision appended `-N`), the live
/// `session_id` the SPA attaches its new terminal tab to, and the member's
/// config grid coordinate when the spawn honors the config layout (absent in
/// tabs mode, where every member stacks in one pane).
#[derive(Debug, Clone, Serialize)]
struct SpawnedMember {
    tab_name: String,
    session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    position: Option<Position>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Serialize)]
struct WindowCommandFrame {
    #[serde(rename = "type")]
    frame_type: &'static str,
    window_id: String,
    #[serde(flatten)]
    command: WindowCommand,
}

/// A bound control socket and its accept loop. Dropping it aborts the loop
/// and, on unix, unlinks the socket node.
#[derive(Debug)]
pub struct ControlHandle {
    socket_path: PathBuf,
    accept_loop: JoinHandle<()>,
    /// Held open for the server's lifetime on a STABLE socket path: the
    /// flock on the `.lock` sibling is what makes a takeover race-free (a
    /// later bind that cannot take the flock knows the socket is live and
    /// must not clobber it). `None` on pid-scoped paths, which are unique
    /// by construction. The lock file itself is left on disk on drop --
    /// unlinking it would race a concurrent taker that already opened it.
    #[cfg(unix)]
    _stable_lock: Option<std::fs::File>,
}

impl ControlHandle {
    /// The bound path (a named-pipe name on Windows) that `cs` reaches through
    /// `$CHAN_CONTROL_SOCKET`.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

impl Drop for ControlHandle {
    fn drop(&mut self) {
        self.accept_loop.abort();
        // A Unix-domain socket leaves a filesystem node that must be
        // unlinked; a Windows named pipe is reclaimed by the OS once the
        // last listener or connection handle drops, so only the
        // unix path has anything to clean up.
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// A fresh pid-scoped control-socket path. On Windows the control "socket" is
/// a named pipe, so the path is the pipe name `\\.\pipe\chan-control-<pid>-<rand>`.
/// It is carried verbatim through `$CHAN_CONTROL_SOCKET` and read identically
/// by `cs` (a `PathBuf` holds the string unchanged), mirroring the unix
/// socket-path contract.
pub fn pick_socket_path() -> PathBuf {
    crate::mcp_bridge::pick_named_socket_path("control")
}

/// The control-socket path for a tenant of a server with a STABLE identity
/// (a devserver): `chan-control-s<hash>.sock` in the same directory
/// pid-scoped sockets use. Deterministic in (identity, prefix), so a
/// restarted devserver rebinds the exact path already baked into every
/// open shell's `$CHAN_CONTROL_SOCKET` and `cs` transparently reaches the
/// new instance. Identity and prefix are folded into one short hash rather
/// than spelled out so the name fits the `sun_path` cap even in a long
/// socket dir (see [`stable_socket_name`]).
pub fn stable_socket_path(identity: &str, prefix: &str) -> PathBuf {
    let name = stable_socket_name(identity, prefix);
    #[cfg(unix)]
    {
        crate::mcp_bridge::unix_socket_dir().join(name)
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\{}", name.trim_end_matches(".sock")))
    }
}

/// `chan-control-s<16 hex>.sock`: one FNV-1a 64 hash over the
/// NUL-separated (identity, prefix) pair, so the pair folds in
/// unambiguously and even a hostile identity (it round-trips through a
/// user-editable config file) never reaches the filename verbatim. The
/// leading `s` (stable) marker keeps the name distinguishable from the
/// pid-scoped `chan-control-<digits>-<rand>` family, even for an
/// all-digits identity; chan-shell's stable-candidate classifier matches
/// this exact shape. The hash is FNV-1a 64 rather than `DefaultHasher`
/// because the name must be stable across chan builds,
/// not just within one process.
fn stable_socket_name(identity: &str, prefix: &str) -> String {
    format!(
        "chan-control-s{:016x}.sock",
        fnv1a64(&format!("{identity}\0{prefix}"))
    )
}

/// FNV-1a 64-bit: tiny, dependency-free, and stable across releases.
pub(crate) fn fnv1a64(input: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Which kind of tenant this control socket fronts. Workspace commands
/// (`cs open/graph/search`, team ops) need an actual workspace behind the
/// cell; on a standalone terminal tenant the cell is None BY DESIGN, and
/// the error must say so instead of the transient-sounding "workspace cell
/// unavailable".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlTenant {
    /// A workspace mount (`chan serve`, a desktop workspace tenant):
    /// the cell is None only transiently (storage reset window).
    Workspace,
    /// chan-desktop's workspace-less `/terminal` tenant: terminal /
    /// pane / window commands work, workspace commands never will.
    TerminalOnly,
}

/// The unified workspace-only refusal for standalone terminals. `what` names
/// the cs subcommand (e.g. "open", "graph", "session list"); the optional
/// `hint` is a trailing sentence. One message family so every workspace-only
/// command reads the same way on a standalone terminal. No em dashes (house
/// style, pinned by tests).
pub fn workspace_only_refusal(what: &str, hint: Option<&str>) -> String {
    let base = format!(
        "cs {what} is only available in a workspace window; this is a standalone terminal."
    );
    match hint {
        Some(hint) => format!("{base} {hint}"),
        None => base,
    }
}

/// The pure standalone-terminal gate: the single decision for which control
/// commands a [`ControlTenant::TerminalOnly`] session refuses, and with what
/// message. Decoupled from workspace resolution (it takes no workspace cell),
/// so the policy is table-testable in isolation. A [`ControlTenant::Workspace`]
/// session runs everything, so this only ever refuses on a standalone terminal.
///
/// The refusals are the workspace-only commands: `cs graph`/`search` need an
/// index; `cs session handover/takeover` leads a workspace; and `cs terminal
/// team *` (including `--script`) writes into a workspace tree. Everything else
/// runs on a standalone terminal: window routing, pane ops, pathless `cs
/// terminal new`, and the cwd-scoped `cs upload`/`download`.
///
/// `files_served` says whether this tenant mounted the standalone filesystem
/// surface, which is what makes the two PATH commands answerable here: `cs
/// open PATH` opens that path in this window's browser or editor, and `cs
/// terminal new PATH` resolves its cwd through the same capability root.
/// Without that surface there is no filesystem to resolve against, so they are
/// refused -- `cs open PATH` with the guidance to load it as a workspace
/// instead.
fn terminal_tenant_refusal(
    req: &ControlRequest,
    tenant: ControlTenant,
    files_served: bool,
) -> Option<String> {
    if tenant == ControlTenant::Workspace {
        return None;
    }
    match req {
        ControlRequest::OpenPath { path, .. } if !files_served => Some(chan_open_guidance(path)),
        ControlRequest::OpenGraphLink { .. } => Some(workspace_only_refusal(
            "open",
            Some("Graph links need a workspace window."),
        )),
        ControlRequest::OpenGraph { .. } => Some(workspace_only_refusal("graph", None)),
        ControlRequest::WorkspaceSearch { .. } => Some(workspace_only_refusal("search", None)),
        ControlRequest::Export { .. } => Some(workspace_only_refusal(
            "export",
            Some("An open workspace window does the rendering; run cs export from a terminal in one."),
        )),
        ControlRequest::OpenTermNew { path: Some(_), .. } if !files_served => {
            Some(
                "cs terminal new PATH is only available in a workspace window or a standalone terminal whose host serves a filesystem; this is a standalone terminal without one. Omit PATH to open a terminal here.".into(),
            )
        }
        ControlRequest::SessionHandover { .. } => Some(session_refusal("session handover")),
        ControlRequest::SessionTakeover { .. } => Some(session_refusal("session takeover")),
        ControlRequest::TerminalTeam { .. } => Some(workspace_only_refusal("terminal team", None)),
        _ => None,
    }
}

/// Leadership commands lead a shared workspace session, which a standalone
/// terminal has none of.
fn session_refusal(what: &str) -> String {
    workspace_only_refusal(
        what,
        Some("Standalone terminals have no shared session to lead."),
    )
}

/// Friendly guidance for `cs open PATH` on a standalone terminal: it has no
/// workspace to open the path INTO, and the user most likely wanted to load
/// that path AS a workspace window, which is `chan serve PATH`.
fn chan_open_guidance(path: &Path) -> String {
    workspace_only_refusal(
        "open",
        Some(&format!(
            "Run 'chan serve {}' to load it as a workspace window.",
            path.display()
        )),
    )
}

/// The command-context gating policy is a pure decision (no workspace cell),
/// so it is table-testable directly, independent of `handle_request` and its
/// buses. Platform-neutral: not gated to unix like the socket round-trip tests.
#[cfg(test)]
mod tenant_gate_tests {
    use super::*;
    use std::path::PathBuf;

    fn open_path(p: &str) -> ControlRequest {
        ControlRequest::OpenPath {
            focus: false,
            window_id: "w".into(),
            path: PathBuf::from(p),
            destination: None,
        }
    }
    fn term_new(path: Option<&str>) -> ControlRequest {
        ControlRequest::OpenTermNew {
            focus: false,
            window_id: "w".into(),
            path: path.map(PathBuf::from),
            tab_name: None,
            tab_group: None,
            command: None,
            env: BTreeMap::new(),
            destination: None,
        }
    }
    fn workspace_search() -> ControlRequest {
        ControlRequest::WorkspaceSearch {
            request: chan_workspace::WorkspaceSearchRequest {
                query: Some("q".into()),
                domains: vec![chan_workspace::WorkspaceSearchDomain::Content],
                ..chan_workspace::WorkspaceSearchRequest::default()
            },
        }
    }
    fn session_reqs() -> Vec<ControlRequest> {
        vec![
            ControlRequest::SessionHandover {
                window_id: "w".into(),
                to: None,
                accept: false,
                reject: false,
                timeout_secs: 0,
                cancel_on_eof: false,
            },
            ControlRequest::SessionTakeover {
                window_id: "w".into(),
                force: false,
            },
        ]
    }
    fn team_reqs() -> Vec<ControlRequest> {
        let mut reqs = Vec::new();
        for op in [TeamOp::New, TeamOp::Load] {
            for script in [false, true] {
                reqs.push(ControlRequest::TerminalTeam {
                    focus: false,
                    dir: "team".into(),
                    op,
                    config_toml: None,
                    brief_content: None,
                    script,
                    window_id: None,
                    destination: None,
                    tabs: false,
                });
            }
        }
        reqs
    }

    #[test]
    fn a_workspace_tenant_runs_everything() {
        // Every command is allowed on a workspace tenant; the gate only ever
        // refuses on a standalone terminal.
        let mut reqs = vec![
            open_path("/x/y"),
            ControlRequest::OpenGraphLink {
                focus: false,
                window_id: "w".into(),
                link: "chan://graph?s=workspace".into(),
                destination: None,
            },
            ControlRequest::OpenGraph {
                focus: false,
                window_id: "w".into(),
                path: None,
                destination: None,
            },
            workspace_search(),
            term_new(Some("sub")),
            ControlRequest::Upload {
                window_id: "w".into(),
                path: PathBuf::from("/x"),
            },
        ];
        reqs.extend(session_reqs());
        reqs.extend(team_reqs());
        for req in reqs {
            assert_eq!(
                terminal_tenant_refusal(&req, ControlTenant::Workspace, false),
                None,
                "{req:?} runs on a workspace tenant",
            );
        }
    }

    #[test]
    fn cs_open_on_a_terminal_tenant_points_at_chan_open() {
        // `cs open PATH` from a standalone terminal is guided to `chan serve
        // PATH`, echoing the path, and carries no em-dash (house style).
        let msg = terminal_tenant_refusal(
            &open_path("/home/u/notes"),
            ControlTenant::TerminalOnly,
            false,
        )
        .expect("cs open refuses on a terminal tenant");
        assert!(msg.contains("chan serve /home/u/notes"), "{msg}");
        assert!(!msg.contains('—'), "no em dash in guidance: {msg}");
    }

    #[test]
    fn workspace_only_commands_refuse_on_a_terminal_tenant_as_one_family() {
        // Graph, search, export, session and team commands refuse on a standalone
        // terminal regardless of its filesystem. terminal-new PATH also refuses
        // without a filesystem. Each tested refusal contains the same phrase
        // about a workspace window, even when it names the filesystem alternative.
        let mut reqs = vec![
            ControlRequest::OpenGraphLink {
                focus: false,
                window_id: "w".into(),
                link: "chan://graph?s=workspace".into(),
                destination: None,
            },
            ControlRequest::OpenGraph {
                focus: false,
                window_id: "w".into(),
                path: None,
                destination: None,
            },
            workspace_search(),
            term_new(Some("sub")),
        ];
        reqs.extend(session_reqs());
        reqs.extend(team_reqs());
        for req in reqs {
            let msg = terminal_tenant_refusal(&req, ControlTenant::TerminalOnly, false)
                .unwrap_or_else(|| panic!("{req:?} should refuse on a standalone terminal"));
            assert!(
                msg.contains("is only available in a workspace window")
                    && msg.contains("this is a standalone terminal"),
                "{req:?} refusal is off-family: {msg}",
            );
            assert!(!msg.contains('—'), "no em dash: {msg}");
        }
    }

    #[test]
    fn session_refusals_explain_the_missing_shared_session() {
        for req in session_reqs() {
            let msg = terminal_tenant_refusal(&req, ControlTenant::TerminalOnly, false)
                .expect("session commands refuse on a standalone terminal");
            assert!(msg.contains("no shared session to lead"), "{req:?}: {msg}");
        }
    }

    #[test]
    fn terminal_new_gate_depends_on_the_path_arg() {
        // A positional PATH needs a served filesystem; pathless `cs terminal new` is pure window routing and runs on a standalone terminal.
        let refusal =
            terminal_tenant_refusal(&term_new(Some("sub")), ControlTenant::TerminalOnly, false);
        assert!(refusal.is_some_and(|m| m.contains("terminal new PATH")));
        assert_eq!(
            terminal_tenant_refusal(&term_new(None), ControlTenant::TerminalOnly, false),
            None,
        );
    }

    #[test]
    fn the_path_commands_run_once_the_tenant_serves_a_filesystem() {
        // A standalone window that browses and edits the machine's disk can
        // answer `cs open PATH` (open it in THIS window) and `cs terminal new
        // PATH` (resolve the cwd through the same capability root). The
        // refusals were about the missing filesystem, not about the window.
        for req in [open_path("/home/u/notes"), term_new(Some("/home/u/src"))] {
            assert_eq!(
                terminal_tenant_refusal(&req, ControlTenant::TerminalOnly, true),
                None,
                "{req:?} should run on a terminal tenant that serves files",
            );
        }
        // Everything that needs an INDEX still refuses there: a filesystem is
        // not a workspace.
        for req in [
            ControlRequest::OpenGraph {
                focus: false,
                window_id: "w".into(),
                path: None,
                destination: None,
            },
            workspace_search(),
        ] {
            assert!(
                terminal_tenant_refusal(&req, ControlTenant::TerminalOnly, true).is_some(),
                "{req:?} still needs a workspace",
            );
        }
    }

    #[test]
    fn cwd_scoped_and_routing_commands_run_on_a_terminal_tenant() {
        // upload / download are cwd-scoped and dashboard / window-list are
        // pure routing: none of them need a workspace, so the gate lets them
        // through on a standalone terminal.
        for req in [
            ControlRequest::Upload {
                window_id: "w".into(),
                path: PathBuf::from("/x"),
            },
            ControlRequest::Download {
                window_id: "w".into(),
                path: PathBuf::from("/x/note.txt"),
            },
            ControlRequest::OpenDashboard {
                focus: false,
                window_id: "w".into(),
                carousel_index: None,
                carousel_off: false,
                destination: None,
            },
            ControlRequest::WindowList,
        ] {
            assert_eq!(
                terminal_tenant_refusal(&req, ControlTenant::TerminalOnly, false),
                None,
                "{req:?} should run on a standalone terminal",
            );
        }
    }
}

// `UnserveScope` lives in chan-library; its `Host` variant carries a
// `Weak<dyn HostControl>`, so the control socket reaches the host (unserve)
// without naming the concrete `WorkspaceHost` -- the handler upgrades the weak
// and calls the trait-object method directly.
use chan_library::UnserveScope;

#[path = "control_client_sessions.rs"]
mod client_session_commands;
use client_session_commands::handle_client_self;

/// Shared server resources a control-socket connection needs, plus
/// the tenant gate. One value per `start`; cloned per connection
/// (every field is a cheap handle).
#[derive(Clone)]
pub struct ControlSocketCtx {
    pub library_id: Option<String>,
    pub workspace_cell: Arc<RwLock<Option<WorkspaceCell>>>,
    /// The tenant's `/ws` event broadcast, which window commands ride to the
    /// SPA window they target.
    pub events_tx: broadcast::Sender<String>,
    /// The watcher's suppression set, so a write this socket makes is not
    /// echoed back as an external change.
    pub self_writes: Arc<crate::self_writes::SelfWrites>,
    pub terminal_registry: TerminalRegistryCell,
    pub survey_bus: Arc<crate::survey::SurveyBus>,
    pub window_bus: Arc<crate::window_bus::WindowBus>,
    /// The per-tenant leader/followers session; `cs session handover/takeover`
    /// drive it (the `/ws` pump joins it per socket).
    pub session_registry: Arc<SessionRegistry>,
    /// Client identities and revocation shared across the serving library.
    pub client_sessions: chan_library::client_sessions::ClientTenant,
    /// `cs session handover` blocked-transport registry: the requester's
    /// oneshot parks here until the leader answers.
    pub handover_bus: Arc<HandoverBus>,
    /// Desktop integration: the window-ops channel (`None` standalone) and the
    /// shared title map. The lifecycle verbs send ops down the channel.
    pub desktop: crate::desktop_window_ops::DesktopBridge,
    pub tenant: ControlTenant,
    /// How `ControlRequest::Close` tears this process's workspace(s) down.
    pub unserve: UnserveScope,
    /// The standalone filesystem surface this tenant mounted, when it has one.
    /// `cs open` and `cs terminal new PATH` reach the server machine's disk
    /// through it on a workspace-less tenant; `None` means terminals only, and
    /// those commands are refused with guidance to serve a workspace or omit PATH.
    pub standalone_files: Option<Arc<crate::state::StandaloneFilesState>>,
    /// Live reverse tunnels the host admits across every tenant, read from
    /// `[tunnel] max_live` when this tenant started and handed to the
    /// registry at each `cs tunnel` admission.
    pub tunnel_max_live: usize,
}

/// Bind the control socket at `socket_path` and start accepting connections
/// served from `ctx`. Dropping the returned handle unbinds it.
pub fn start(socket_path: PathBuf, ctx: ControlSocketCtx) -> std::io::Result<ControlHandle> {
    #[cfg(unix)]
    validate_socket_dir(&socket_path)?;
    let listener = transport::bind(&socket_path)?;
    Ok(ControlHandle {
        accept_loop: spawn_accept_loop(listener, ctx),
        socket_path,
        #[cfg(unix)]
        _stable_lock: None,
    })
}

/// [`start`] for a STABLE socket path (see [`stable_socket_path`]): take over
/// the path only when no live server owns it. On unix the takeover is
/// serialized by a flock on the `.lock` sibling, held for the handle's
/// lifetime, so a stale node from a dead server is replaced but a live
/// server's socket is never clobbered (the plain [`start`] bind unlinks
/// unconditionally, which is only safe for pid-unique paths). On windows the
/// named-pipe bind already has both properties: `first_pipe_instance(true)`
/// refuses a name a live process owns, and a dead owner's name is reclaimed
/// by the OS.
pub fn start_stable(socket_path: PathBuf, ctx: ControlSocketCtx) -> std::io::Result<ControlHandle> {
    #[cfg(unix)]
    {
        validate_socket_dir(&socket_path)?;
        let stable_lock = take_stable_lock(&socket_path)?;
        let listener = transport::bind(&socket_path)?;
        Ok(ControlHandle {
            accept_loop: spawn_accept_loop(listener, ctx),
            socket_path,
            _stable_lock: Some(stable_lock),
        })
    }
    #[cfg(windows)]
    {
        start(socket_path, ctx)
    }
}

#[cfg(unix)]
fn validate_socket_dir(socket_path: &Path) -> std::io::Result<()> {
    let dir = socket_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("control socket {} has no directory", socket_path.display()),
            )
        })?;
    chan_shell::validate_control_socket_dir(dir)
}

#[cfg(test)]
thread_local! {
    /// Test seam for [`take_stable_lock`]: invoked after each failed lock
    /// attempt, so a test can make a transient holder's release
    /// **observable** -- dropped exactly when the takeover is known to be
    /// retrying -- instead of **timed**, sleeping a constant and hoping
    /// the retry budget outlives it. A timed holder makes the outcome a
    /// scheduling race between two threads, which is precisely what made
    /// `stable_bind_absorbs_a_transient_lock_holder` load-sensitive.
    ///
    /// Thread-local rather than a global: `take_stable_lock` retries on
    /// its caller's thread, so a thread-local reaches the right retry
    /// loop while staying invisible to the other 31 threads of a parallel
    /// test binary. A process-global hook would be the same
    /// shared-mutable-state hazard that makes `std::env::set_var` unsafe.
    static LOCK_ATTEMPT_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `hook` after every failed attempt in this thread's next
/// `take_stable_lock`. Returns a guard that clears it on drop, so a
/// panicking test cannot leak the hook into whatever runs next on this
/// thread.
#[cfg(test)]
// Installed only by a `#[cfg(unix)]` test, so a Windows test build compiles
// this and never calls it. Mirrors the `not(target_os = "linux")` guard the
// watch injection helpers use for the same reason.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn on_lock_attempt_failed(hook: Box<dyn FnMut()>) -> LockAttemptHookGuard {
    LOCK_ATTEMPT_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    LockAttemptHookGuard
}

#[cfg(test)]
pub(crate) struct LockAttemptHookGuard;

#[cfg(test)]
impl Drop for LockAttemptHookGuard {
    fn drop(&mut self) {
        LOCK_ATTEMPT_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
#[cfg_attr(not(unix), allow(dead_code))]
fn notify_lock_attempt_failed() {
    // Take the hook out before calling it so a hook that itself reaches
    // take_stable_lock cannot re-enter this borrow.
    let hook = LOCK_ATTEMPT_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(mut hook) = hook {
        hook();
        LOCK_ATTEMPT_HOOK.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                *slot = Some(hook);
            }
        });
    }
}

/// Own the takeover right for a stable socket path, or fail `AddrInUse` when
/// a live process holds it. The flock releases on process death, so a crashed
/// owner never wedges its successor.
/// Keep the file even when binding fails: a contender may already have opened
/// its inode. Unlinking would let another contender lock a different inode at
/// the same path, so no cleanup path removes this rendezvous file.
///
/// The takeover retries briefly before giving up: a dead server's flock can
/// outlive it in any child it forked that has not exec'ed yet (the inherited
/// fd shares the lock's open file description until exec closes it), and the
/// server forks shell children constantly. A live server holds its flock for
/// its whole lifetime, so retrying never clobbers one. Only a persistent
/// `WouldBlock` means a live owner; any other lock failure propagates as
/// itself rather than masquerading as one.
#[cfg(unix)]
pub(crate) fn take_stable_lock(socket_path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    const ATTEMPTS: u32 = 5;
    const RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

    let mut lock_path = socket_path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(PathBuf::from(lock_path))?;
    for _ in 1..ATTEMPTS {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(_) => {
                #[cfg(test)]
                notify_lock_attempt_failed();
                std::thread::sleep(RETRY_DELAY)
            }
        }
    }
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            format!(
                "socket {} is owned by a live process",
                socket_path.display()
            ),
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

fn spawn_accept_loop(mut listener: transport::Listener, ctx: ControlSocketCtx) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok(conn) => {
                        connections.spawn(serve_connection(conn, ctx.clone()));
                    }
                    Err(error) => {
                        tracing::warn!("control socket accept: {error}");
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                },
                _ = connections.join_next(), if !connections.is_empty() => {}
            }
        }
    })
}

pub(crate) const REQUEST_LINE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Read one request line under a total deadline, including partial input.
/// Expiry returns `None`; dispatched handlers keep their own lifetimes.
pub(crate) async fn read_request_line<R>(
    reader: &mut R,
    line: &mut String,
) -> Option<std::io::Result<usize>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    tokio::time::timeout(REQUEST_LINE_TIMEOUT, reader.read_line(line))
        .await
        .ok()
}

/// Frame one accepted control connection: read a single line-framed JSON
/// `ControlRequest`, dispatch it, and write the JSON `ControlResponse` line
/// back. Platform-neutral -- it works over whatever read/write halves the
/// active `transport::Conn` yields (a unix stream or a windows named pipe).
async fn serve_connection(conn: transport::Conn, ctx: ControlSocketCtx) {
    let (read, write) = conn.into_split();
    serve_connection_parts(read, write, ctx).await;
}

async fn serve_connection_parts<R, W>(read: R, mut write: W, ctx: ControlSocketCtx)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    // Bound the request read: a control request is one JSON line, and the
    // largest legitimate one is a `cs copy` clipboard payload (base64 of up to
    // MAX_CLIPBOARD_BYTES). Cap it so a hostile client cannot grow the request
    // `String` without bound. An over-cap line is truncated (no trailing
    // newline), so it fails to parse and answers a clean error instead of an OOM.
    let mut reader = BufReader::new(read.take(MAX_CONTROL_REQUEST_BYTES));
    let mut line = String::new();
    let Some(read_result) = read_request_line(&mut reader, &mut line).await else {
        return;
    };
    let request = match read_result {
        Ok(0) => Err(ControlResponse::Error {
            message: "empty control request".into(),
        }),
        Ok(_) => {
            serde_json::from_str::<ControlRequest>(&line).map_err(|e| ControlResponse::Error {
                message: format!("invalid control request: {e}"),
            })
        }
        Err(e) => Err(ControlResponse::Error {
            message: format!("read control request: {e}"),
        }),
    };
    let response = match request {
        Err(response) => response,
        // `cs tunnel` is the one LONG-LIVED request: the tunnel lives exactly
        // as long as this connection, so its handler owns both halves (it
        // watches the read half for the client's exit and may write a second
        // line when the desktop dies) instead of returning one response here.
        Ok(ControlRequest::Tunnel {
            session_id,
            window_id,
            proto,
            specs,
        }) => {
            handle_tunnel(
                reader,
                &mut write,
                &ctx,
                TunnelRequest {
                    session_id,
                    window_id,
                    proto,
                    specs,
                },
            )
            .await;
            return;
        }
        Ok(ControlRequest::Close {
            path,
            remove,
            discard_unsaved,
        }) => {
            // Unmount drops this tenant's accept task and its connection set.
            // The handler must still acknowledge its caller. Retain only the
            // teardown scope and reply half, with no tenant context. Bound
            // the host call, then bound the reply write if the client stalls.
            let scope = ctx.unserve.clone();
            drop(ctx);
            drop(reader);
            let unsaved = chan_workspace::UnsavedText::discard_if(discard_unsaved);
            let _ = tokio::spawn(async move {
                let response = handle_unserve(&scope, &path, remove, unsaved).await;
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    write_response(&mut write, &response),
                )
                .await;
            })
            .await;
            return;
        }
        Ok(req) => {
            let cancel_on_eof = matches!(
                &req,
                ControlRequest::TermSurvey {
                    cancel_on_eof: true,
                    ..
                } | ControlRequest::SessionHandover {
                    accept: false,
                    reject: false,
                    cancel_on_eof: true,
                    ..
                } | ControlRequest::SessionSelf { identify: true, .. }
                    | ControlRequest::Export {
                        cancel_on_eof: true,
                        ..
                    }
            );
            if cancel_on_eof {
                // Pin one connection-scoped EOF future because a survey borrows
                // the same future in its queued and open selects; the first
                // select may already have polled it.
                let mut client_eof = Box::pin(wait_for_client_eof(&mut reader));
                handle_request_until_client_eof(req, &ctx, &mut client_eof).await
            } else {
                handle_request(req, &ctx).await
            }
        }
    };
    write_response(&mut write, &response).await;
}

/// Write one line-framed JSON `ControlResponse`. A write failure means the
/// client is already gone, which every caller treats as the end of the
/// exchange.
async fn write_response<W: AsyncWrite + Unpin>(write: &mut W, response: &ControlResponse) {
    if let Ok(mut out) = serde_json::to_vec(response) {
        out.push(b'\n');
        let _ = write.write_all(&out).await;
    }
}

/// Maximum pathname bytes accepted by the Unix transport on the shipped
/// targets. `sockaddr_un.sun_path` holds 108 bytes on Linux and 104 on macOS;
/// Tokio's standard-library bind reserves one of them for the terminating NUL.
fn max_socket_pathname_bytes() -> Option<usize> {
    match std::env::consts::OS {
        "linux" => Some(108 - 1),
        "macos" => Some(104 - 1),
        _ => None,
    }
}

/// Length context for a refused endpoint, only when its path exceeds the
/// transport's limit. A short path's ownership or permission error must not
/// look like a length refusal.
pub(crate) fn socket_path_length_hint(path: &Path, error: &std::io::Error) -> String {
    if error.kind() != std::io::ErrorKind::InvalidInput {
        return String::new();
    }
    match max_socket_pathname_bytes() {
        Some(maximum) if path.as_os_str().as_encoded_bytes().len() > maximum => {
            format!(
                " ({} bytes; maximum {maximum} pathname bytes)",
                path.as_os_str().as_encoded_bytes().len()
            )
        }
        _ => String::new(),
    }
}

/// Shared transport for the control socket and MCP bridge: Unix listeners/streams on Unix and Tokio named-pipe servers/clients on Windows. Both expose `bind`, `accept`, `connect`, and `Conn`/`Client` split read/write halves implementing the async I/O traits.
pub(crate) mod transport {
    #[cfg(unix)]
    mod imp {
        use std::os::unix::fs::PermissionsExt;
        use std::path::Path;

        use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
        use tokio::net::{UnixListener, UnixStream};

        pub struct Listener(UnixListener);
        pub struct Conn(UnixStream);
        /// Client end of the same transport (the proxy side). A distinct type
        /// from the accepted `Conn` because on Windows the client and server
        /// pipe handles are different types.
        pub struct Client(UnixStream);

        /// Bind the Unix-domain socket, clearing any stale node first (a
        /// crashed prior server can leave the path occupied).
        pub fn bind(path: &Path) -> std::io::Result<Listener> {
            let _ = std::fs::remove_file(path);
            let listener = UnixListener::bind(path)?;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            Ok(Listener(listener))
        }

        /// Connect to a bound transport as a client.
        pub async fn connect(path: &Path) -> std::io::Result<Client> {
            Ok(Client(UnixStream::connect(path).await?))
        }

        impl Listener {
            pub async fn accept(&mut self) -> std::io::Result<Conn> {
                let (stream, _peer) = self.0.accept().await?;
                Ok(Conn(stream))
            }
        }

        impl Conn {
            pub fn into_split(self) -> (OwnedReadHalf, OwnedWriteHalf) {
                self.0.into_split()
            }
        }

        impl Client {
            pub fn into_split(self) -> (OwnedReadHalf, OwnedWriteHalf) {
                self.0.into_split()
            }
        }
    }

    #[cfg(windows)]
    mod imp {
        use std::ffi::OsString;
        use std::path::Path;

        use tokio::io::{ReadHalf, WriteHalf};
        use tokio::net::windows::named_pipe::{
            ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
        };

        /// A named-pipe "listener". tokio creates one pipe instance per
        /// connection, so the listener always holds the next idle instance
        /// and mints a fresh one each time a client connects. `pipe_name` is
        /// the `\\.\pipe\...` string the socket "path" carries.
        pub struct Listener {
            pipe_name: OsString,
            next: NamedPipeServer,
        }
        pub struct Conn(NamedPipeServer);
        /// Client end (the proxy side): a named-pipe CLIENT handle, a distinct
        /// type from the server-side `Conn`.
        pub struct Client(NamedPipeClient);

        pub fn bind(path: &Path) -> std::io::Result<Listener> {
            let pipe_name = path.as_os_str().to_owned();
            // `first_pipe_instance(true)` makes the create fail if another
            // process already owns this name -- a squatter guard, mirroring
            // how the unix bind owns its filesystem path.
            let next = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&pipe_name)?;
            Ok(Listener { pipe_name, next })
        }

        /// Connect to a bound transport as a client (open the named pipe).
        pub async fn connect(path: &Path) -> std::io::Result<Client> {
            Ok(Client(ClientOptions::new().open(path.as_os_str())?))
        }

        impl Listener {
            pub async fn accept(&mut self) -> std::io::Result<Conn> {
                // Wait for a client on the idle instance, then swap in a
                // fresh instance for the next client BEFORE handing this one
                // back -- so a client that connects during the swap still
                // finds a server instance (the canonical tokio multi-client
                // loop; otherwise the next client races to `NotFound`).
                self.next.connect().await?;
                let connected = std::mem::replace(
                    &mut self.next,
                    ServerOptions::new().create(&self.pipe_name)?,
                );
                Ok(Conn(connected))
            }
        }

        impl Conn {
            pub fn into_split(self) -> (ReadHalf<NamedPipeServer>, WriteHalf<NamedPipeServer>) {
                tokio::io::split(self.0)
            }
        }

        impl Client {
            pub fn into_split(self) -> (ReadHalf<NamedPipeClient>, WriteHalf<NamedPipeClient>) {
                tokio::io::split(self.0)
            }
        }
    }

    // `Listener` names `spawn_accept_loop`'s parameter; `Conn` names
    // `serve_connection`'s. `connect` + `Client` are the proxy (client) side
    // the MCP bridge reuses.
    pub use imp::{bind, connect, Client, Conn, Listener};
}
// The transport split ends here; the request handlers below are platform-neutral.

// Long-running requests await their reply or offload filesystem work.
async fn handle_request(req: ControlRequest, ctx: &ControlSocketCtx) -> ControlResponse {
    let mut client_eof = std::future::pending();
    handle_request_until_client_eof(req, ctx, &mut client_eof).await
}

/// The client-lifetime future and deadline passed to a blocked handler. The
/// ordinary dispatcher supplies a future that never resolves; an opted-in
/// connection supplies its EOF future.
struct ClientWait<'a, F> {
    client_eof: &'a mut F,
    timeout_secs: u64,
}

/// Dispatch a request with a caller-supplied client-lifetime future. Survey and
/// requester-side handover handlers poll it; other request handlers do not.
async fn handle_request_until_client_eof<F>(
    req: ControlRequest,
    ctx: &ControlSocketCtx,
    client_eof: &mut F,
) -> ControlResponse
where
    F: std::future::Future<Output = ()> + Unpin,
{
    let ControlSocketCtx {
        library_id,
        workspace_cell,
        events_tx,
        self_writes,
        terminal_registry,
        survey_bus,
        window_bus,
        session_registry,
        client_sessions,
        handover_bus,
        desktop,
        tenant,
        unserve,
        standalone_files,
        tunnel_max_live: _,
    } = ctx;
    // The registry is a set-once cell that may be filled after the
    // socket starts; resolve it per request.
    let terminal_registry = terminal_registry.get();
    let tenant = *tenant;
    // Single chokepoint for standalone-terminal gating: refuse the
    // workspace-content commands here (with the friendly `chan serve`
    // guidance for `cs open`) before any per-arm workspace resolution.
    if let Some(message) = terminal_tenant_refusal(&req, tenant, standalone_files.is_some()) {
        return ControlResponse::Error { message };
    }
    match req {
        ControlRequest::OpenPath {
            window_id,
            path,
            destination,
            focus,
        } => {
            if let Err(message) = require_window_id(&window_id) {
                return ControlResponse::Error { message };
            }
            // A workspace-less tenant resolves the path against the standalone
            // filesystem instead; the gate above already refused when there is
            // neither. Each branch resolves ITS surface before checking the
            // target window, so an unusable surface is reported as such rather
            // than as a disconnected window.
            if let Some(files) = standalone_files.as_ref() {
                if let Err(message) = require_connected_window(session_registry, &window_id) {
                    return ControlResponse::Error { message };
                }
                return into_response(open_path_standalone(
                    files,
                    &window_id,
                    &path,
                    destination,
                    focus,
                    chan_library::MissingPath::Create,
                    session_registry,
                    events_tx,
                ));
            }
            let workspace = match workspace_from_cell(workspace_cell) {
                Ok(workspace) => workspace,
                Err(message) => return ControlResponse::Error { message },
            };
            // A path that leaves this workspace is not an error, it is a
            // routing fact: the machine that owns it is already serving a
            // surface that can show it. Probed BEFORE the connected-window
            // check, because the escape goes to a different window than the
            // caller's, and before any resolution, which is the standalone
            // tenant's job -- a workspace tenant never learns what a machine
            // path means.
            match route_open_if_outside_workspace(
                unserve,
                workspace.root(),
                &path,
                &window_id,
                focus,
                chan_library::MissingPath::Create,
                session_registry,
                events_tx,
            )
            .await
            {
                Ok(Some(routed)) => {
                    return ControlResponse::Ok {
                        message: routed.message,
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    return ControlResponse::Error {
                        message: error.to_string(),
                    }
                }
            }
            if let Err(message) = require_connected_window(session_registry, &window_id) {
                return ControlResponse::Error { message };
            }
            into_response(open_path(
                &workspace,
                self_writes,
                &window_id,
                &path,
                destination,
                focus,
                chan_library::MissingPath::Create,
                session_registry,
                events_tx,
            ))
        }
        ControlRequest::OpenGraphLink {
            window_id,
            link,
            destination,
            focus,
        } => {
            if let Err(message) = require_window_id(&window_id) {
                return ControlResponse::Error { message };
            }
            if let Err(message) = workspace_from_cell(workspace_cell).map(|_| ()) {
                return ControlResponse::Error { message };
            }
            if let Err(message) = require_connected_window(session_registry, &window_id) {
                return ControlResponse::Error { message };
            }
            into_response(open_graph_link(
                &window_id,
                &link,
                destination,
                focus,
                session_registry,
                events_tx,
            ))
        }
        ControlRequest::OpenGraph {
            window_id,
            path,
            destination,
            focus,
        } => {
            if let Err(message) = require_window_id(&window_id) {
                return ControlResponse::Error { message };
            }
            let workspace = match workspace_from_cell(workspace_cell) {
                Ok(workspace) => workspace,
                Err(message) => return ControlResponse::Error { message },
            };
            if let Err(message) = require_connected_window(session_registry, &window_id) {
                return ControlResponse::Error { message };
            }
            into_response(open_graph(
                &workspace,
                &window_id,
                path.as_deref(),
                destination,
                focus,
                session_registry,
                events_tx,
            ))
        }
        ControlRequest::OpenTermNew {
            window_id,
            path,
            focus,
            tab_name,
            tab_group,
            command,
            env,
            destination,
        } => {
            if let Err(message) = require_window_id(&window_id) {
                return ControlResponse::Error { message };
            }
            if let Err(message) = require_connected_window(session_registry, &window_id) {
                return ControlResponse::Error { message };
            }
            let (command, env) = match terminal_spawn_overrides(command, env, tab_name.as_deref()) {
                Ok(overrides) => overrides,
                Err(message) => return ControlResponse::Error { message },
            };
            // Opening a terminal is window routing, not a workspace operation:
            // the only filesystem use is resolving an optional PATH cwd,
            // which a workspace-less tenant does through its standalone
            // capability root. Without either surface the gate above already
            // refused a PATH, so this branch sees one only when it can
            // resolve it. This mirrors `WindowList`'s tenant branch.
            match tenant {
                ControlTenant::TerminalOnly => {
                    let cwd = match (path.as_deref(), standalone_files.as_ref()) {
                        (Some(path), Some(files)) => match standalone_term_cwd(files, path) {
                            Ok(cwd) => Some(cwd),
                            Err(message) => return ControlResponse::Error { message },
                        },
                        _ => None,
                    };
                    into_response(open_term_new_standalone(
                        &window_id,
                        TerminalOpenSpec {
                            tab_name,
                            tab_group,
                            command,
                            env,
                            destination,
                            focus,
                        },
                        cwd,
                        session_registry,
                        events_tx,
                    ))
                }
                ControlTenant::Workspace => {
                    let workspace = match workspace_from_cell(workspace_cell) {
                        Ok(workspace) => workspace,
                        Err(message) => return ControlResponse::Error { message },
                    };
                    into_response(open_term_new(
                        &workspace,
                        &window_id,
                        path.as_deref(),
                        TerminalOpenSpec {
                            tab_name,
                            tab_group,
                            command,
                            env,
                            destination,
                            focus,
                        },
                        session_registry,
                        events_tx,
                    ))
                }
            }
        }
        ControlRequest::OpenDashboard {
            window_id,
            carousel_index,
            carousel_off,
            destination,
            focus,
        } => {
            if let Err(message) = require_window_id(&window_id) {
                return ControlResponse::Error { message };
            }
            if let Err(message) = require_connected_window(session_registry, &window_id) {
                return ControlResponse::Error { message };
            }
            into_response(open_dashboard(
                &window_id,
                carousel_index,
                carousel_off,
                destination,
                focus,
                session_registry,
                events_tx,
            ))
        }
        ControlRequest::Upload { window_id, path } => {
            if let Err(message) = require_window_id(&window_id) {
                return ControlResponse::Error { message };
            }
            // A standalone terminal has no workspace to anchor at: the CLI
            // already absolutized `path` against the session cwd, so the
            // transfer is cwd / shell-uid scoped (no workspace wall).
            match tenant {
                ControlTenant::TerminalOnly => {
                    into_response(upload_path_standalone(&window_id, &path, events_tx))
                }
                ControlTenant::Workspace => {
                    let workspace = match workspace_from_cell(workspace_cell) {
                        Ok(workspace) => workspace,
                        Err(message) => return ControlResponse::Error { message },
                    };
                    into_response(upload_path(&workspace, &window_id, &path, events_tx))
                }
            }
        }
        ControlRequest::Download { window_id, path } => {
            if let Err(message) = require_window_id(&window_id) {
                return ControlResponse::Error { message };
            }
            match tenant {
                ControlTenant::TerminalOnly => {
                    into_response(download_path_standalone(&window_id, &path, events_tx))
                }
                ControlTenant::Workspace => {
                    let workspace = match workspace_from_cell(workspace_cell) {
                        Ok(workspace) => workspace,
                        Err(message) => return ControlResponse::Error { message },
                    };
                    into_response(download_path(&workspace, &window_id, &path, events_tx))
                }
            }
        }
        ControlRequest::TermWrite {
            tab_name,
            tab_group,
            data,
            submit,
        } => {
            let Some(registry) = terminal_registry else {
                return ControlResponse::Error {
                    message: "terminal registry unavailable".into(),
                };
            };
            term_write_response(
                registry,
                tab_name.as_deref(),
                tab_group.as_deref(),
                &data,
                // Whether to submit, plus the agent the sender named. Any
                // legacy client-resolved template is dropped here: the
                // registry derives each session's chord itself.
                submit.map(|s| s.agent()),
            )
        }
        ControlRequest::TermStatus { session_id, body } => {
            let Some(registry) = terminal_registry else {
                return ControlResponse::Error {
                    message: "terminal registry unavailable".into(),
                };
            };
            into_response(
                registry
                    .submit_program_status(&session_id, body.as_bytes())
                    .map(|()| "program status accepted".to_string())
                    .map_err(str::to_string),
            )
        }
        ControlRequest::TermList => {
            let Some(registry) = terminal_registry else {
                return ControlResponse::Error {
                    message: "terminal registry unavailable".into(),
                };
            };
            // Resolve the library window set (the same source `WindowList` reads)
            // so the listing can name each session's owning window + kind +
            // liveness. A standalone serve has no host, so the set is empty and
            // every session reads back `orphaned` -- honest, not wrong.
            let windows = match unserve {
                UnserveScope::Host(weak) => weak
                    .upgrade()
                    .map(|host| host.assemble_window_records())
                    .unwrap_or_default(),
                UnserveScope::Standalone { .. } | UnserveScope::Unsupported => Vec::new(),
            };
            into_response(term_list(registry, &windows))
        }
        ControlRequest::TermRestart {
            tab_name,
            tab_group,
            command,
            env,
        } => {
            let Some(registry) = terminal_registry else {
                return ControlResponse::Error {
                    message: "terminal registry unavailable".into(),
                };
            };
            into_response(term_restart(
                registry,
                tab_name.as_deref(),
                tab_group.as_deref(),
                command,
                env,
            ))
        }
        ControlRequest::TermClose {
            tab_name,
            tab_group,
        } => {
            let Some(registry) = terminal_registry else {
                return ControlResponse::Error {
                    message: "terminal registry unavailable".into(),
                };
            };
            // The close waits for each child to be reaped, which is blocking
            // work bounded by `CLOSE_EXIT_BOUND`.
            let registry = Arc::clone(registry);
            match tokio::task::spawn_blocking(move || {
                term_close(&registry, tab_name.as_deref(), tab_group.as_deref())
            })
            .await
            {
                Ok(result) => into_response(result),
                Err(error) => ControlResponse::Error {
                    message: format!("terminal close failed: {error}"),
                },
            }
        }
        ControlRequest::TermScrollback { tab_name } => {
            let Some(registry) = terminal_registry else {
                return ControlResponse::Error {
                    message: "terminal registry unavailable".into(),
                };
            };
            into_response(term_scrollback(registry, &tab_name))
        }
        ControlRequest::WindowList => {
            // The library is the single authority for the window set: one
            // assembly (`assemble_window_records`) the desktop watcher, the
            // launcher, and `cs window list` all reconcile to, so they never
            // disagree. A standalone `chan serve` serve has no host and thus no
            // library window set -- the honest answer is empty.
            let records = match unserve {
                UnserveScope::Host(weak) => weak
                    .upgrade()
                    .map(|host| host.assemble_window_records())
                    .unwrap_or_default(),
                UnserveScope::Standalone { .. } | UnserveScope::Unsupported => Vec::new(),
            };
            into_response(
                serde_json::to_string(&records).map_err(|e| format!("encoding window list: {e}")),
            )
        }
        ControlRequest::SessionList => into_response(
            serde_json::to_string(&client_sessions.registry.list()).map_err(|e| e.to_string()),
        ),
        ControlRequest::SessionInfo { id } => into_response(
            client_sessions
                .registry
                .info(&id)
                .and_then(|info| serde_json::to_string(&info).map_err(|e| e.to_string())),
        ),
        ControlRequest::SessionDetach { id } => into_response(
            client_sessions
                .registry
                .detach(&id)
                .map(|_| format!("detached client session {id}; windows and terminals preserved")),
        ),
        ControlRequest::SessionSelf {
            window_id,
            id,
            identify,
            timeout_secs,
            name,
            reset,
        } => {
            handle_client_self(
                ctx,
                window_id,
                id,
                name,
                reset,
                identify,
                ClientWait {
                    client_eof,
                    timeout_secs,
                },
            )
            .await
        }
        ControlRequest::SessionHandover {
            window_id,
            to,
            accept,
            reject,
            timeout_secs,
            cancel_on_eof: _,
        } => {
            // None requests a handover; Some(true/false) is the leader's
            // accept/reject answer.
            let answer = if accept {
                Some(true)
            } else if reject {
                Some(false)
            } else {
                None
            };
            handle_session_handover_until_client_eof(
                ClientWait {
                    client_eof,
                    timeout_secs,
                },
                session_registry,
                handover_bus,
                events_tx,
                window_id,
                to,
                answer,
            )
            .await
        }
        ControlRequest::SessionTakeover { window_id, force } => {
            handle_session_takeover(session_registry, events_tx, window_id, force)
        }
        ControlRequest::Identify => {
            // Classify this serving process for `chan ps`. `unserve` separates a
            // standalone `serve` (its own shutdown signal) from a hosted tenant;
            // among hosted tenants, an active desktop window-ops channel marks
            // chan-desktop, its absence a headless devserver.
            let kind = if matches!(unserve, UnserveScope::Standalone { .. }) {
                ServeKind::Standalone
            } else if desktop.window_ops.is_some() {
                ServeKind::Desktop
            } else {
                ServeKind::Devserver
            };
            // Read on the blocking pool, waiting for a held cell there: the
            // CLI finds the process that serves a workspace by the root and
            // key answered here, so a busy answer, or one with no workspace,
            // would hide this process for as long as a reset or an import
            // lasts.
            let cell = Arc::clone(workspace_cell);
            let workspace_identity = tokio::task::spawn_blocking(move || {
                let guard = cell.read().ok()?;
                let workspace = &guard.as_ref()?.workspace;
                Some((
                    workspace.canonical_root().to_path_buf(),
                    workspace.metadata_key().to_string(),
                ))
            })
            .await
            .ok()
            .flatten();
            let identity = Identity {
                kind,
                version: env!("CARGO_PKG_VERSION").to_string(),
                // Lets a caller that reached this socket by name-scanning
                // (stable devserver sockets carry no pid in the filename)
                // confirm which process it landed on.
                pid: std::process::id(),
                library_id: library_id.clone(),
                workspace_root: workspace_identity.as_ref().map(|(root, _)| root.clone()),
                metadata_key: workspace_identity.map(|(_, key)| key),
            };
            into_response(
                serde_json::to_string(&identity).map_err(|e| format!("encoding identity: {e}")),
            )
        }
        ControlRequest::WorkspaceSearch { request } => {
            let workspace = match workspace_from_cell(workspace_cell) {
                Ok(workspace) => workspace,
                Err(message) => return ControlResponse::Error { message },
            };
            match tokio::task::spawn_blocking(move || workspace_search_json(&workspace, &request))
                .await
            {
                Ok(result) => into_response(result),
                Err(error) => ControlResponse::Error {
                    message: format!("workspace search task failed: {error}"),
                },
            }
        }
        ControlRequest::Export {
            session_id,
            path,
            format,
            out,
            window_id,
            cancel_on_eof: _,
        } => {
            let _status = terminal_registry.and_then(|registry| {
                registry.lease_request_status(
                    session_id.as_deref(),
                    chan_library::terminal_sessions::ChanRequestStatus::Export,
                )
            });
            handle_export_until_client_eof(
                path,
                format,
                out,
                window_id,
                ExportRuntime {
                    session_registry,
                    events_tx,
                    window_bus,
                },
                client_eof,
            )
            .await
        }
        ControlRequest::TermSurvey {
            session_id,
            tab_name,
            tab_group,
            spec,
            timeout_secs,
            cancel_on_eof: _,
        } => {
            let _status = terminal_registry.and_then(|registry| {
                registry.lease_request_status(
                    session_id.as_deref(),
                    chan_library::terminal_sessions::ChanRequestStatus::Survey(
                        spec.title.as_deref().unwrap_or_default(),
                    ),
                )
            });
            handle_survey_until_client_eof(
                ClientWait {
                    client_eof,
                    timeout_secs,
                },
                spec,
                tab_name.as_deref(),
                tab_group.as_deref(),
                events_tx,
                survey_bus,
                terminal_registry,
            )
            .await
        }
        ControlRequest::TerminalTeam {
            focus,
            dir,
            op,
            config_toml,
            brief_content,
            script,
            window_id,
            destination,
            tabs,
        } => {
            if !script {
                if let Some(window_id) = window_id.as_deref() {
                    if let Err(message) = require_connected_window(session_registry, window_id) {
                        return ControlResponse::Error { message };
                    }
                } else if destination.is_some() {
                    return ControlResponse::Error {
                        message: "team placement needs a target window".into(),
                    };
                }
            }
            handle_team(
                TeamRequest {
                    dir,
                    op,
                    config_toml,
                    brief_content,
                    script,
                    window_id,
                    destination,
                    tabs,
                    focus,
                },
                ctx,
            )
            .await
        }
        ControlRequest::PaneQuery {
            window_id,
            tab_name,
        } => {
            handle_pane(
                window_id,
                tab_name,
                |request_id| WindowCommand::PaneQuery { request_id },
                events_tx,
                window_bus,
                terminal_registry,
                session_registry,
            )
            .await
        }
        ControlRequest::PaneExec {
            window_id,
            tab_name,
            op,
        } => {
            handle_pane(
                window_id,
                tab_name,
                move |request_id| WindowCommand::PaneExec { request_id, op },
                events_tx,
                window_bus,
                terminal_registry,
                session_registry,
            )
            .await
        }
        ControlRequest::ClipboardCopy {
            window_id,
            data_b64,
            mime,
        } => handle_clipboard_copy(window_id, data_b64, mime, events_tx, window_bus).await,
        ControlRequest::ClipboardPaste { window_id, prefer } => {
            handle_clipboard_paste(window_id, prefer, events_tx, window_bus).await
        }
        ControlRequest::WindowNew { focus } => {
            handle_window_new(desktop, workspace_cell, tenant, session_registry, focus).await
        }
        ControlRequest::WindowOpen { id } => into_response(
            desktop
                .dispatch(|reply| DesktopWindowOp::Open {
                    id: id.clone(),
                    reply,
                })
                .await
                .map(|()| format!("opened window {id}")),
        ),
        ControlRequest::WindowClose { id, force } => {
            handle_window_close(desktop, unserve, workspace_cell, tenant, id, force).await
        }
        ControlRequest::WindowHide { id } => into_response(
            desktop
                .dispatch(|reply| DesktopWindowOp::Hide {
                    id: id.clone(),
                    reply,
                })
                .await
                .map(|()| format!("hid window {id}")),
        ),
        ControlRequest::Close {
            path,
            remove,
            discard_unsaved,
        } => {
            handle_unserve(
                unserve,
                &path,
                remove,
                chan_workspace::UnsavedText::discard_if(discard_unsaved),
            )
            .await
        }
        // `cs tunnel` is served by `serve_connection` instead: the tunnel's
        // lifetime is the connection's, so its handler needs both halves and
        // may write more than one response line. This dispatch answers exactly
        // one line per request, so it can only refuse.
        ControlRequest::Tunnel { .. } => ControlResponse::Error {
            message: "cs tunnel is served on the control connection, not the request dispatch"
                .into(),
        },
    }
}

/// Builds the JSON refusal body the `chan` CLI parses for the live-terminal
/// count.
fn live_terminals_body(active_terminals: usize) -> String {
    format!(r#"{{"error":"live_terminals","active_terminals":{active_terminals}}}"#)
}

/// How long the control socket waits for a host's close or removal of a
/// workspace before it answers that the workspace is still releasing: as
/// long as the desktop handoff waits for a removal, the tenant tasks' grace,
/// the teardown's release wait and the two hops the host bounds that may
/// ask the workspace's filesystem, the hold on the editors and the
/// unregister, with three seconds for the rest. A close or a removal whose
/// hops each answer within their own bounds answers with its own outcome.
const HOST_UNSERVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(
    chan_library::tenant::TENANT_TASK_SHUTDOWN_GRACE.as_secs()
        + chan_library::host::WORKSPACE_SHUTDOWN_RELEASE_TIMEOUT.as_secs()
        + 2 * chan_library::host::REMOVAL_HOP_TIMEOUT.as_secs()
        + 3,
);

#[cfg(test)]
tokio::task_local! {
    static HOST_UNSERVE_TEST_BOUND: std::time::Duration;
}

/// A test can shorten one control-socket host call without shortening other
/// calls running in the same process.
#[cfg(test)]
fn host_unserve_bound() -> std::time::Duration {
    HOST_UNSERVE_TEST_BOUND
        .try_with(|bound| *bound)
        .unwrap_or(HOST_UNSERVE_TIMEOUT)
}

#[cfg(not(test))]
fn host_unserve_bound() -> std::time::Duration {
    HOST_UNSERVE_TIMEOUT
}

/// Tear down whatever this process serves for `path`, the server side of
/// `chan close`. The scope (built at mount time) decides: a standalone
/// `chan serve` serve of that root fires its graceful-shutdown signal so the
/// process exits and the flock releases; a multi-tenant host unmounts just
/// that tenant; an opt-out process refuses. The response still flushes before
/// a standalone process drains and exits.
///
/// `remove` carries `chan workspace forget` through to a HOST: it then also
/// UNREGISTERS the workspace from its library + overlay (so a devserver-served
/// workspace disappears from the launcher and does not survive a restart), not
/// just unmounts it. The host's removal closes the workspace and then refuses,
/// keeping the registration, while the workspace's editor recovery store holds
/// a record or its drafts a draft that holds text, unless `unsaved` discards
/// that text; the answer names the store, what it holds and the discard.
/// Before either closes anything, the editors' hold refuses while a session's
/// text reached neither its file nor its record. A standalone serve holds its
/// editors the same way, refusing over such text unless a forget discards it,
/// keeps the hold to its exit, and otherwise exits; the caller forgets the
/// local registry.
///
/// A host call has fifteen seconds to answer. At that bound the host future
/// is dropped, releasing any root lock it holds, and the client receives
/// the same retry answer as a still-releasing workspace. Key resolution, a
/// blocking lookup or unregister, and a mounted close's teardown hop already
/// started by the host can finish after that answer.
async fn handle_unserve(
    scope: &UnserveScope,
    path: &Path,
    remove: bool,
    unsaved: chan_workspace::UnsavedText,
) -> ControlResponse {
    match scope {
        UnserveScope::Standalone {
            root,
            shutdown_tx,
            editors,
        } => {
            if !same_path(root, path) {
                return ControlResponse::Error {
                    message: format!(
                        "this server does not serve {} (it serves {})",
                        path.display(),
                        root.display()
                    ),
                };
            }
            let doing = if remove { "removing" } else { "unmounting" };
            // The editors are held as a host's close holds them, and the hold
            // is kept to the process's exit, so the shutdown's own close finds
            // every session as this look left it. Only a forget that
            // discards the unsaved text goes ahead over text that reached
            // neither its file nor its record.
            if let Some(cell) = editors.cell() {
                let still_writing = || ControlResponse::Error {
                    message: format!(
                        "{doing} {}: {}",
                        path.display(),
                        chan_library::Error::EditorsStillWriting
                    ),
                };
                // Another close's hold in flight answers at once.
                let Some(hold) = cell.hold_editors() else {
                    return still_writing();
                };
                let held = tokio::time::timeout(
                    chan_library::host::REMOVAL_HOP_TIMEOUT,
                    tokio::task::spawn_blocking(hold),
                )
                .await;
                let (hold, unrecorded) = match held {
                    Ok(Ok(Ok(held))) => held,
                    Ok(Ok(Err(error))) => {
                        return ControlResponse::Error {
                            message: format!("{doing} {}: {error}", path.display()),
                        }
                    }
                    Ok(Err(error)) => {
                        return ControlResponse::Error {
                            message: format!("{doing} {}: {error}", path.display()),
                        }
                    }
                    Err(_) => return still_writing(),
                };
                let discards = remove && matches!(unsaved, chan_workspace::UnsavedText::Discard);
                if !unrecorded.is_empty() && !discards {
                    return ControlResponse::Error {
                        message: format!(
                            "{doing} {}: {}",
                            path.display(),
                            crate::routes::unwritten_text_sentence(
                                &chan_library::Error::UnwrittenText { paths: unrecorded },
                                Some(path)
                            )
                        ),
                    };
                }
                editors.keep(hold);
            }
            // The serve exits because its workspace is closed: its pages'
            // live editing ends.
            editors.stop().close();
            let _ = shutdown_tx.send(true);
            ControlResponse::Ok {
                message: format!("unserving {}", path.display()),
            }
        }
        UnserveScope::Host(weak) => match weak.upgrade() {
            None => ControlResponse::Error {
                message: "host is shutting down".into(),
            },
            // `--remove` routes through the host's registry+overlay removal (the
            // `DELETE /api/library/workspaces/{id}` equivalent), so the host's
            // own library + persisted overlay reflect it; a plain close just
            // unmounts the tenant and keeps the registration.
            Some(host) => {
                let (outcome, done, held, doing) = if remove {
                    let outcome = tokio::time::timeout(
                        host_unserve_bound(),
                        host.remove_workspace_for_root(path, false, unsaved),
                    )
                    .await;
                    (outcome, "removed", "registered", "removing")
                } else {
                    let outcome = tokio::time::timeout(
                        host_unserve_bound(),
                        host.close_workspace_for_root(path, false),
                    )
                    .await;
                    (outcome, "unmounted", "mounted", "unmounting")
                };
                match outcome {
                    Ok(Ok(chan_library::WorkspaceLifecycleOutcome::Completed)) => {
                        ControlResponse::Ok {
                            message: format!("{done} {}", path.display()),
                        }
                    }
                    Ok(Ok(chan_library::WorkspaceLifecycleOutcome::NotFound)) => {
                        ControlResponse::Error {
                            message: format!("no workspace {held} for {}", path.display()),
                        }
                    }
                    Ok(Ok(chan_library::WorkspaceLifecycleOutcome::Refused {
                        active_terminals,
                    })) => ControlResponse::Error {
                        message: live_terminals_body(active_terminals),
                    },
                    // An earlier call still holds the root, this close's own
                    // teardown is held, or this handler's bound expired.
                    Ok(Err(chan_library::Error::Core(
                        chan_workspace::ChanError::WorkspaceAlreadyOpen,
                    )))
                    | Err(_) => ControlResponse::Error {
                        message: format!(
                            "{doing} {}: {}",
                            path.display(),
                            chan_library::WORKSPACE_STILL_RELEASING
                        ),
                    },
                    // The removal's wipe refused over the recovery store or
                    // the drafts.
                    Ok(Err(chan_library::Error::Core(
                        error @ chan_workspace::ChanError::UnsavedRecoveryText { .. },
                    ))) => ControlResponse::Error {
                        message: format!(
                            "{doing} {}: {}",
                            path.display(),
                            crate::routes::held_records_sentence(&error, &[], Some(path))
                        ),
                    },
                    // The hold refused over text in neither its file nor
                    // its record.
                    Ok(Err(error @ chan_library::Error::UnwrittenText { .. })) => {
                        ControlResponse::Error {
                            message: format!(
                                "{doing} {}: {}",
                                path.display(),
                                crate::routes::unwritten_text_sentence(&error, Some(path))
                            ),
                        }
                    }
                    Ok(Err(e)) => ControlResponse::Error {
                        message: format!("{doing} {}: {e}", path.display()),
                    },
                }
            }
        },
        UnserveScope::Unsupported => ControlResponse::Error {
            message: format!(
                "cannot unserve {} from here: this process exposes no control-socket teardown",
                path.display()
            ),
        },
    }
}

/// Whether two paths denote the same workspace root, comparing canonical
/// forms and falling back to the literal path when the filesystem can't
/// canonicalize (a root that moved or went missing still matches itself).
fn same_path(a: &Path, b: &Path) -> bool {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    canon(a) == canon(b)
}

/// `handle_team`'s dispatch payload: the `ControlRequest::TerminalTeam`
/// variant's fields, bundled at the dispatch site. The wire enum itself
/// stays flat (serde shape frozen).
struct TeamRequest {
    focus: bool,
    dir: String,
    op: TeamOp,
    config_toml: Option<String>,
    /// The brief text (`cs terminal team new --brief <file>`, read client-side)
    /// folded verbatim into the generated `bootstrap.md`. `new`-only; ignored
    /// by `load`, whose script keeps an existing bootstrap.
    brief_content: Option<String>,
    script: bool,
    /// The caller's window ($CHAN_WINDOW_ID), when present: every spawned
    /// agent session binds to it so the agents carry $CHAN_WINDOW_ID and the
    /// window-targeting `cs` commands work from inside an agent. The same
    /// window receives the `TeamSpawned` surfacing push.
    window_id: Option<String>,
    destination: Option<TabDestination>,
    /// `--tabs`: stack every member in one pane even when the config's
    /// members carry grid positions (the layout opt-out).
    tabs: bool,
}

/// The `cs terminal team new|load` path. `new` parses the supplied
/// config.toml text, stamps `created_at` when omitted, validates, then
/// either emits the paste-and-run bootstrap script (`--script`) or writes
/// `config.toml` + the regenerated `bootstrap.md` + the dir tree through
/// the Workspace sandbox AND brings the team up server-side via the
/// terminal registry (lead first). `load` reads + validates
/// `{dir}/config.toml`, then emits the script (`--script`) or a one-line
/// summary. All the config logic lives in `routes::team_config` so the CLI
/// path and the HTTP route share one source of truth (the bootstrap is
/// never regenerated client-side).
///
/// async because the non-`--script` path waits for each spawned agent's
/// terminal readiness before poking its identity prompt.
async fn handle_team(req: TeamRequest, ctx: &ControlSocketCtx) -> ControlResponse {
    use crate::routes::team_config::{
        ensure_created_at, generate_bootstrap_script, read_team_config, team_grid_shape,
        validate_team_config, write_team_config,
    };

    let TeamRequest {
        focus,
        dir,
        op,
        config_toml,
        brief_content,
        script,
        window_id,
        destination,
        tabs,
    } = req;
    // The registry is a set-once cell that may be filled after the socket
    // starts; resolve it per request.
    let terminal_registry = ctx.terminal_registry.get();
    let workspace_cell = &ctx.workspace_cell;
    let events_tx = &ctx.events_tx;

    // Mirror the route's dir guard so a bad dir is a clean message, not a
    // sandbox error deeper in the write path.
    let dir = dir.trim();
    if dir.is_empty() {
        return ControlResponse::Error {
            message: "team directory is required".into(),
        };
    }
    if dir.starts_with('/') {
        return ControlResponse::Error {
            message: format!("team directory must be workspace-relative, not absolute: {dir}"),
        };
    }

    // The workspace is resolved lazily: `new --script` is a pure generator
    // (no filesystem I/O), so only the write (`new`) and read (`load`)
    // paths touch the cell.
    match op {
        TeamOp::New => {
            let Some(toml_text) = config_toml else {
                return ControlResponse::Error {
                    message: "cs terminal team new needs a config (--config <file> or --stdin)"
                        .into(),
                };
            };
            let mut config: TeamConfig = match toml::from_str(&toml_text) {
                Ok(config) => config,
                Err(e) => {
                    return ControlResponse::Error {
                        message: format!("invalid team config TOML: {e}"),
                    }
                }
            };
            ensure_created_at(&mut config);
            if let Err(message) = validate_team_config(&config) {
                return ControlResponse::Error { message };
            }
            if script {
                return ControlResponse::Ok {
                    message: generate_bootstrap_script(
                        dir,
                        &config,
                        brief_content.as_deref(),
                        false,
                    ),
                };
            }
            let workspace = match workspace_from_cell(workspace_cell) {
                Ok(workspace) => workspace,
                Err(message) => return ControlResponse::Error { message },
            };
            // The grid precondition runs BEFORE the write so a refusal
            // leaves nothing on disk: the caller cleans up the window (or
            // opts out) and reruns the same `new`. Skipped without a
            // registry (nothing will spawn) and with an explicit `--pane`
            // (the caller named the seed pane to carve).
            if terminal_registry.is_some()
                && !tabs
                && team_grid_shape(&config).is_some()
                && !explicit_pane(destination.as_ref())
            {
                if let Some(window_id) = window_id.as_deref() {
                    if let Err(message) = require_single_pane_window(window_id, ctx).await {
                        return ControlResponse::Error { message };
                    }
                }
            }
            if let Err(message) =
                write_team_config(&workspace, dir, &config, brief_content.as_deref())
            {
                return ControlResponse::Error { message };
            }
            // The config + bootstrap.md + tree are on disk. Without a
            // terminal registry (a server with terminals disabled) there is
            // nothing to spawn into, so report the write and stop.
            let Some(registry) = terminal_registry else {
                return ControlResponse::Ok {
                    message: format!(
                        "team {:?} written to {dir} ({} member(s)); no terminal registry to spawn into",
                        config.team_name,
                        config.members.len()
                    ),
                };
            };
            spawn_and_poke_team(
                registry,
                workspace.root(),
                dir,
                &config,
                tabs,
                window_id.as_deref(),
                destination,
                focus,
                &ctx.session_registry,
                events_tx,
            )
            .await
        }
        TeamOp::Load => {
            let workspace = match workspace_from_cell(workspace_cell) {
                Ok(workspace) => workspace,
                Err(message) => return ControlResponse::Error { message },
            };
            let config = match read_team_config(&workspace, dir) {
                Ok(config) => config,
                Err(message) => return ControlResponse::Error { message },
            };
            if script {
                return ControlResponse::Ok {
                    // Load keeps both saved files: the config may carry
                    // comments, and the bootstrap its brief or hand edits.
                    message: generate_bootstrap_script(dir, &config, None, true),
                };
            }
            // Load brings the saved team UP, not just summarizes it: read
            // + validate `{dir}/config.toml`, then spawn lead-first and
            // identity-poke each agent, exactly like `new` does after its
            // write (it shares spawn_and_poke_team, so a freshly-written and a
            // reloaded team come up identically). Without a terminal registry
            // there is nothing to spawn into, so fall back to a read-only
            // summary.
            let Some(registry) = terminal_registry else {
                let lead = config
                    .members
                    .iter()
                    .find(|m| m.is_lead)
                    .map(|m| m.handle.as_str())
                    .unwrap_or("?");
                return ControlResponse::Ok {
                    message: format!(
                        "team {:?} at {dir}: {} member(s), lead {lead}; no terminal registry to spawn into",
                        config.team_name,
                        config.members.len()
                    ),
                };
            };
            // Same grid precondition as `new`; `load` mutates nothing, so
            // it runs right before the spawn.
            if !tabs && team_grid_shape(&config).is_some() && !explicit_pane(destination.as_ref()) {
                if let Some(window_id) = window_id.as_deref() {
                    if let Err(message) = require_single_pane_window(window_id, ctx).await {
                        return ControlResponse::Error { message };
                    }
                }
            }
            spawn_and_poke_team(
                registry,
                workspace.root(),
                dir,
                &config,
                tabs,
                window_id.as_deref(),
                destination,
                focus,
                &ctx.session_registry,
                events_tx,
            )
            .await
        }
    }
}

/// Whether the caller named the exact seed pane (`--pane`), which replaces
/// the single-pane precondition: the grid carves the named pane instead of
/// the window's only one.
fn explicit_pane(destination: Option<&TabDestination>) -> bool {
    destination.is_some_and(|d| d.pane_id.is_some())
}

/// The pane-grid precondition for a positioned team config: the target
/// window must currently hold exactly ONE pane (any number of tabs), the
/// seed the SPA carves into the config's grid. A busier window is refused
/// with each way out spelled per remedy, BEFORE anything is written or
/// spawned, so a refusal never leaves a half-provisioned team. The check
/// reads the live layout through the same `pane_query` round-trip `cs pane`
/// uses (the server itself holds no layout state); the carve races a
/// concurrent layout change only within the push-to-apply window, which the
/// SPA's own destination validation already bounds.
async fn require_single_pane_window(window_id: &str, ctx: &ControlSocketCtx) -> Result<(), String> {
    let response = pane_round_trip(
        window_id,
        |request_id| WindowCommand::PaneQuery { request_id },
        &ctx.events_tx,
        &ctx.window_bus,
        &ctx.session_registry,
    )
    .await;
    let payload = match response {
        ControlResponse::Ok { message } => message,
        ControlResponse::Error { message } => {
            return Err(format!(
                "could not verify window {window_id}'s pane layout: {message}"
            ))
        }
        other => {
            return Err(format!(
                "could not verify window {window_id}'s pane layout: unexpected reply {other:?}"
            ))
        }
    };
    let panes = serde_json::from_str::<serde_json::Value>(&payload)
        .ok()
        .and_then(|v| v.get("panes").and_then(|p| p.as_array()).map(Vec::len));
    match panes {
        None => Err(format!(
            "could not verify window {window_id}'s pane layout: malformed pane reply"
        )),
        Some(1) => Ok(()),
        Some(n) => Err(format!(
            "the team config positions its members into a pane grid, but window {window_id} has \
             {n} panes; close the extra panes (cs pane list, cs pane close-pane --pane <ID>), \
             rerun with --tabs to stack the team in the current pane, or rerun with --window <ID> \
             against a fresh window (cs window new on chan-desktop)"
        )),
    }
}

/// Maximum time an agent member gets to enable bracketed-paste mode. Every
/// supported agent emits DECSET 2004 when its TUI takes control of the PTY.
const TEAM_SPAWN_POKE_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Gap between the body write and the submit-chord write of a multi-write
/// poke (gemini: the prompt, then the bare CR as a distinct keypress). The gap lets the agent render + settle on the body before the
/// CR arrives, so the CR is read as Enter rather than coalesced into the
/// body's read. The queue-based poke paths (cs / Rich Prompt) get this
/// separation for free from the drainer's idle-gating; this direct-write
/// spawn path needs an explicit gap.
const SUBMIT_SPLIT_GAP: std::time::Duration = std::time::Duration::from_millis(400);

#[derive(Debug)]
struct TeamPoke {
    member: String,
    terminal: AttachHandle,
    writes: Vec<String>,
}

#[derive(Debug, Default)]
struct TeamPokeResult {
    poked: usize,
    failed: Vec<(String, String)>,
}

/// What a server-side team spawn produced: the resolved group, the members
/// that came up, the ones that failed (with the spawn error), and the exact
/// session handles carrying each agent's pending identity poke.
struct TeamSpawn {
    group: String,
    spawned: Vec<String>,
    failed: Vec<(String, String)>,
    /// One exact session handle per AGENT member plus the ordered PTY writes
    /// that deliver and submit its identity prompt. Most agents use one write;
    /// gemini uses two with a gap so the CR remains a distinct keypress.
    pokes: Vec<TeamPoke>,
    /// Each spawned member's tab name + live `session_id`, for the
    /// SPA-surfacing push (`WindowCommand::TeamSpawned`).
    members: Vec<SpawnedMember>,
}

/// Resolve the team's terminal group against the LIVE registry, appending
/// `-N` until unique so a new team never joins an existing group. Mirrors
/// the SPA's `resolveTeamGroup` (teamOrchestrator.svelte.ts): it reads the
/// same resolved-group set `cs terminal list` shows.
fn resolve_team_group(registry: &TerminalRegistry, base: &str) -> String {
    // Group resolution needs only the live tab_groups, so use the cwd-free
    // `roster()` rather than `session_summaries()` (which shells `lsof` per
    // session) -- no point probing every PTY's cwd just to dedup a group name.
    let live: std::collections::HashSet<String> =
        registry.roster().into_iter().map(|s| s.tab_group).collect();
    if !live.contains(base) {
        return base.to_string();
    }
    for n in 2..1000 {
        let candidate = format!("{base}-{n}");
        if !live.contains(&candidate) {
            return candidate;
        }
    }
    base.to_string()
}

/// Bring the team up via the terminal registry: resolve the group, spawn
/// lead-first (full command + env + tab-name + group), and compute the
/// per-agent identity pokes. The poke is the same `IdentityPrompt` the
/// `--script` form emits, rendered with `workspace_root` where the script
/// splices `$PWD`, so a script run from the workspace root reproduces the
/// direct `new`'s bytes; `workspace_root` is the `Workspace` root, the
/// directory every member's PTY starts in. Shell members (no agent)
/// spawn but get no poke. A member whose command fails to start is recorded
/// in `failed` and does not abort the rest of the team (mirrors
/// runTeamBootstrap's per-worker try/catch). This step is synchronous (the
/// readiness wait + poke delivery happen in `spawn_and_poke_team`).
fn spawn_team(
    registry: &TerminalRegistry,
    workspace_root: &Path,
    dir: &str,
    config: &TeamConfig,
    tabs: bool,
    window_id: Option<&str>,
) -> TeamSpawn {
    use crate::routes::team_config::{identity_prompt, lead_first_order, team_base_group};

    let group = resolve_team_group(registry, team_base_group(config));
    let mut spawned = Vec::new();
    let mut failed = Vec::new();
    let mut pokes = Vec::new();
    let mut members = Vec::new();
    for m in lead_first_order(config) {
        // A blank command runs the member's default login shell (a shell
        // member); a named command (claude/codex/...) is the PTY program.
        let command = {
            let trimmed = m.command.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        let opts = CreateOptions {
            // No client is attached at spawn time; a real attach resizes via
            // the WS Resize frame. 80x24 is the standard default.
            size: PtySize {
                cols: 80,
                rows: 24,
                pixel_width: 0,
                pixel_height: 0,
            },
            tab_name: Some(m.handle.clone()),
            tab_group: Some(group.clone()),
            // Bind every agent to the caller's window when there is one, so
            // the spawned session exports $CHAN_WINDOW_ID (a window-targeting
            // `cs` command run inside the agent resolves a window) and
            // `window_ids_matching` finds the agent's window. None when the
            // caller is windowless (a native terminal), unchanged from before.
            window_id: window_id.map(str::to_string),
            // MCP env starts OFF; a team opts in via its config's
            // `mcp_env` toggle (team setup dialog / `cs terminal team
            // new|load`). Off by default keeps codex (which wants a
            // file-based MCP config) from failing on a stray descriptor.
            mcp_env: config.mcp_env,
            cwd: None,
            command,
            env: m.env.clone(),
            // Team members take the configured default profile. A per-member
            // shell override would be a team-config field and a `cs terminal
            // team` flag; `None` takes the default profile.
            profile: None,
        };
        match registry.create(opts) {
            Ok(handle) => {
                // Capture the session id for the surfacing push. Agent members
                // retain this exact handle through readiness and poke delivery;
                // shell members drop it after the spawn record is complete.
                spawned.push(m.handle.clone());
                members.push(SpawnedMember {
                    // The registry may have settled the name away from the
                    // config handle (`-N` on a live collision); surface the
                    // settled name so the tab title matches the PTY's
                    // $CHAN_TAB_NAME (what `cs terminal write --tab-name`
                    // resolves).
                    tab_name: handle.spawn_name().unwrap_or(m.handle.as_str()).to_string(),
                    session_id: handle.id().to_string(),
                    // `--tabs` strips the grid coordinates so the SPA takes
                    // its stack-in-one-pane path.
                    position: if tabs { None } else { m.position },
                });
                // Derive the submit agent from the command (+ CHAN_AGENT env
                // override), the single source of truth shared with the SPA;
                // a shell member derives None and gets no identity poke.
                if let Some(agent) =
                    SubmitAgent::derive(&m.command, m.env.get("CHAN_AGENT").map(String::as_str))
                {
                    let writes =
                        submit_writes(identity_prompt(config, workspace_root, dir, m), Some(agent));
                    pokes.push(TeamPoke {
                        member: m.handle.clone(),
                        // `opts.command` created this PTY with the member's
                        // command. The server path never creates an interactive
                        // shell session and later types the command into it, so
                        // this handle cannot observe readiness from a preceding
                        // shell life.
                        terminal: handle,
                        writes,
                    });
                }
            }
            Err(e) => failed.push((m.handle.clone(), e.to_string())),
        }
    }
    TeamSpawn {
        group,
        spawned,
        failed,
        pokes,
        members,
    }
}

/// The non-`--script` team spawn path: bring the team up, then deliver each
/// identity poke as soon as that agent enables bracketed-paste mode. Members
/// wait concurrently, so one slow client does not delay a ready peer. Returns
/// only after every agent was poked or reached the readiness bound.
#[allow(clippy::too_many_arguments)]
async fn spawn_and_poke_team(
    registry: &Arc<TerminalRegistry>,
    workspace_root: &Path,
    dir: &str,
    config: &TeamConfig,
    tabs: bool,
    window_id: Option<&str>,
    destination: Option<TabDestination>,
    focus: bool,
    session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
) -> ControlResponse {
    let mut spawn = spawn_team(registry, workspace_root, dir, config, tabs, window_id);
    let mut surface_error = None;

    // Surface the spawned team in the window that owns it (each agent
    // is bound to `window_id`). The same window opens a terminal tab per
    // member ATTACHED to the live session, so a CLI `cs terminal team new`
    // shows up in the running SPA instead of only on the SPA's next attach.
    // A windowless spawn has no window to surface into. Sent before the
    // readiness wait so the tabs appear while the agents start; the poke
    // reaches the PTYs independently of any SPA attach.
    if let Some(window_id) = window_id {
        if !spawn.members.is_empty() {
            surface_error = send_window_command_if_live(
                session_registry,
                window_id,
                WindowCommand::TeamSpawned {
                    focus,
                    group: spawn.group.clone(),
                    members: spawn.members.clone(),
                    destination,
                },
                events_tx,
            )
            .err();
        }
    }

    // Shell members have no compose box and therefore no poke entry. Joining
    // an empty set returns immediately, preserving the all-shell fast path.
    let poke_result = deliver_team_pokes(&mut spawn.pokes).await;

    let summary = team_spawn_summary(&config.team_name, &spawn, &poke_result);

    if let Some(error) = surface_error {
        let summary = match summary {
            ControlResponse::Ok { message } | ControlResponse::Error { message } => message,
            _ => unreachable!("team spawn summaries use ok or error responses"),
        };
        ControlResponse::Error {
            message: format!(
                "{summary}; team {:?} spawned but could not be surfaced: {error}",
                config.team_name
            ),
        }
    } else {
        summary
    }
}

async fn deliver_team_pokes(pokes: &mut [TeamPoke]) -> TeamPokeResult {
    let results = futures::future::join_all(pokes.iter_mut().map(|poke| async move {
        match tokio::time::timeout(
            TEAM_SPAWN_POKE_READY_TIMEOUT,
            poke.terminal.wait_for_bracketed_paste(),
        )
        .await
        {
            Ok(true) => {
                // Most agents have a single write; gemini has two (prompt,
                // then the bare CR), which must arrive as distinct keypresses.
                for (index, write) in poke.writes.iter().enumerate() {
                    if index > 0 {
                        tokio::time::sleep(SUBMIT_SPLIT_GAP).await;
                    }
                    poke.terminal.send_input(write.as_bytes());
                }
                Ok(())
            }
            Ok(false) => Err((
                poke.member.clone(),
                "terminal ended before enabling bracketed-paste mode".to_string(),
            )),
            Err(_) => Err((
                poke.member.clone(),
                format!(
                    "did not enable bracketed-paste mode within {}s",
                    TEAM_SPAWN_POKE_READY_TIMEOUT.as_secs()
                ),
            )),
        }
    }))
    .await;

    let mut outcome = TeamPokeResult::default();
    for result in results {
        match result {
            Ok(()) => outcome.poked += 1,
            Err(failure) => outcome.failed.push(failure),
        }
    }
    outcome
}

/// Render the CLI-facing response for a completed `spawn_team`: an error when
/// nothing came up, else a one-line summary of the spawned + poked + failed
/// counts. Pure (no I/O) so the wording is unit-tested without a PTY wait.
fn team_spawn_summary(
    team_name: &str,
    spawn: &TeamSpawn,
    poke_result: &TeamPokeResult,
) -> ControlResponse {
    if spawn.spawned.is_empty() {
        return ControlResponse::Error {
            message: format!(
                "team {team_name:?}: no member could be spawned: {}",
                fmt_spawn_failures(&spawn.failed)
            ),
        };
    }
    let mut message = format!(
        "team {team_name:?} spawned in group {:?}: {} member(s) up, poked {} agent(s)",
        spawn.group,
        spawn.spawned.len(),
        poke_result.poked,
    );
    if !spawn.failed.is_empty() {
        message.push_str(&format!(
            "; {} failed: {}",
            spawn.failed.len(),
            fmt_spawn_failures(&spawn.failed)
        ));
    }
    if !poke_result.failed.is_empty() {
        message.push_str(&format!(
            "; {} agent(s) not poked: {}",
            poke_result.failed.len(),
            fmt_spawn_failures(&poke_result.failed)
        ));
        ControlResponse::Error { message }
    } else {
        ControlResponse::Ok { message }
    }
}

fn fmt_spawn_failures(failed: &[(String, String)]) -> String {
    failed
        .iter()
        .map(|(handle, err)| format!("{handle} ({err})"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Test-only entry point whose client-EOF future never resolves.
#[cfg(all(test, unix))]
async fn handle_survey(
    spec: SurveySpec,
    tab_name: Option<&str>,
    tab_group: Option<&str>,
    timeout_secs: u64,
    events_tx: &broadcast::Sender<String>,
    survey_bus: &Arc<crate::survey::SurveyBus>,
    terminal_registry: Option<&Arc<TerminalRegistry>>,
) -> ControlResponse {
    let mut client_eof = std::future::pending();
    handle_survey_until_client_eof(
        ClientWait {
            client_eof: &mut client_eof,
            timeout_secs,
        },
        spec,
        tab_name,
        tab_group,
        events_tx,
        survey_bus,
        terminal_registry,
    )
    .await
}

/// The blocking `cs terminal survey` path: resolve the tab selector to the
/// owning SPA window(s), take a turn in the target's survey FIFO, mint a
/// survey id, push the `open_survey` overlay to each window, park a oneshot,
/// and AWAIT the SPA's reply (delivered by C's `POST /api/survey/reply` ->
/// `SurveyBus::complete_survey`). The returned message is what the CLI prints
/// to stdout: the chosen option label, or the follow-up / dismiss line.
///
/// Surveys addressed to the same target run ONE at a time: the SPA holds a
/// single overlay slot per tab (and one window-wide slot), so a concurrent
/// second `open_survey` would replace the first and strand its caller. A
/// later survey waits in a bounded per-target queue and only opens once every
/// earlier handler releases its turn. The caller's `--timeout` bounds the
/// TOTAL wait (queue time plus reply time), so a survey can time out while
/// still queued; it then leaves the queue without ever opening an overlay. A
/// target already at capacity is refused with an explicit queue-full response.
///
/// While its overlay is up the survey is recorded open on the bus, from before
/// the `open_survey` push until before any `close_survey` push, and dropped on
/// every other exit too. `open_survey` and `close_survey` are sent once each;
/// a window whose socket was down or lagged when one went out is sent the
/// record instead, as `survey_sync`, when it attaches or its pump sees the
/// lag.
///
/// An opted-in request also waits for client EOF while queued and once open.
/// Queued EOF only releases its turn; open EOF also cancels its bus entry and
/// closes its overlays. The open select polls the reply first, but that poll
/// is not atomic with `SurveyBus::complete_survey`: a completion accepted
/// after the reply arm returns pending can race a ready EOF or deadline, whose
/// branch then owns cleanup and the response.
async fn handle_survey_until_client_eof<F>(
    wait: ClientWait<'_, F>,
    mut spec: SurveySpec,
    tab_name: Option<&str>,
    tab_group: Option<&str>,
    events_tx: &broadcast::Sender<String>,
    survey_bus: &Arc<crate::survey::SurveyBus>,
    terminal_registry: Option<&Arc<TerminalRegistry>>,
) -> ControlResponse
where
    F: std::future::Future<Output = ()> + Unpin,
{
    let ClientWait {
        client_eof,
        timeout_secs,
    } = wait;
    if tab_name.is_none() && tab_group.is_none() {
        return ControlResponse::Error {
            message: "survey needs a tab name and/or group selector".into(),
        };
    }
    // Mirror the CLI-side cap so a malformed direct request is rejected too.
    if spec.options.is_empty() || spec.options.len() > 4 {
        return ControlResponse::Error {
            message: format!("survey needs 1..=4 options (got {})", spec.options.len()),
        };
    }
    let Some(registry) = terminal_registry else {
        return ControlResponse::Error {
            message: "terminal registry unavailable".into(),
        };
    };
    let windows = registry.window_ids_matching(tab_name, tab_group);
    if windows.is_empty() {
        return ControlResponse::Error {
            message: "no live terminal session matched".into(),
        };
    }
    // The `--timeout` deadline is fixed HERE, before any queueing, so it
    // bounds the total wait. A duration too large for the clock clamps to
    // ~30 years, preserving "effectively never" without panicking.
    let deadline = tokio::time::Instant::now()
        .checked_add(std::time::Duration::from_secs(timeout_secs))
        .unwrap_or_else(|| {
            tokio::time::Instant::now() + std::time::Duration::from_secs(60 * 60 * 24 * 365 * 30)
        });
    // Take a turn in the target's FIFO. The guard releases the slot (and
    // promotes the next survey) when this handler returns on ANY path, so a
    // timed-out or cancelled queued survey never blocks its successors.
    let _turn_guard =
        match survey_bus.enqueue_turn(crate::survey::survey_queue_key(&windows, tab_name)) {
            crate::survey::SurveyTurn::Ready(guard) => guard,
            crate::survey::SurveyTurn::Wait(guard, turn_rx) => {
                let turn = tokio::select! {
                    biased;
                    result = turn_rx => Some(result),
                    _ = &mut *client_eof => None,
                    _ = tokio::time::sleep_until(deadline) => {
                        return ControlResponse::Timeout {
                            message: format!(
                                "no reply within {timeout_secs}s (timed out while queued behind an \
                                 earlier survey for this target)"
                            ),
                        };
                    }
                };
                match turn {
                    Some(Ok(())) => guard,
                    // The sender dropped without firing: the bus vanished
                    // mid-wait (server teardown). Nothing was pushed, so there
                    // is no overlay to close.
                    Some(Err(_)) => {
                        return ControlResponse::Error {
                            message: "survey cancelled while queued".into(),
                        };
                    }
                    // A flagged client ended while queued. Returning drops the
                    // turn guard without opening an overlay or parking a reply.
                    None => {
                        return ControlResponse::Error {
                            message: "survey client disconnected while queued".into(),
                        };
                    }
                }
            }
            crate::survey::SurveyTurn::Full => {
                return ControlResponse::QueueFull {
                    message: format!(
                        "survey queue for this target is full ({} open or waiting); retry after \
                     the pending surveys resolve",
                        crate::survey::SURVEY_QUEUE_CAP
                    ),
                };
            }
        };
    // Park the oneshot (and stamp its id onto the spec) BEFORE pushing the
    // overlay, so a fast reply cannot arrive before the survey is
    // registered.
    let (survey_id, rx) = survey_bus.register();
    spec.survey_id = survey_id.clone();
    // Record the survey as open BEFORE pushing its overlay, so a window that
    // attaches too late for the push below is synced it on attach. An
    // accepted reply takes the survey out at once (`complete_survey`). Every
    // close below hands this record to `send_survey_close_commands`, which
    // drops it before the close goes out; the fan-out failure below drops it
    // on return, and an aborted handler with its future.
    let open = survey_bus.record_open(&windows, tab_name, &spec);
    // Fan the overlay out to every owning window. First reply wins; later
    // ones find the id already removed and no-op. A send failure is fatal
    // (the SPA will never see the overlay), so cancel and report it.
    for window_id in &windows {
        if let Err(message) = send_window_command(
            window_id,
            WindowCommand::OpenSurvey {
                survey: spec.clone(),
                tab_name: tab_name.map(str::to_string),
            },
            events_tx,
        ) {
            survey_bus.cancel(&survey_id);
            return ControlResponse::Error { message };
        }
    }
    // Block until `POST /api/survey/reply` fires the oneshot, a flagged client exits,
    // the deadline passes, or the sender is dropped. Mirrors the `cs pane`
    // round-trip (PANE_REPLY_TIMEOUT), but the window is the caller's
    // `--timeout` (the host needs real time to read and answer, unlike pane's
    // instant reply).
    tokio::select! {
        biased;
        result = rx => {
            match result {
                Ok(reply) => {
                    // Close the overlay in every target window, the one that
                    // answered included: another SPA instance can share its
                    // window id and still show the survey. The answering
                    // instance clears its overlay when its reply settles;
                    // a close received while that reply is pending is left
                    // to the settlement.
                    send_survey_close_commands(
                        open,
                        &windows,
                        &survey_id,
                        tab_name,
                        SurveyCloseReason::AnsweredElsewhere,
                        events_tx,
                    );
                    ControlResponse::Ok {
                        message: format_survey_reply(&reply),
                    }
                }
                // A receive error means the sender was dropped without a reply (server
                // shutdown); the entry is gone, but cancel defensively in case
                // register/await ever diverge.
                Err(_) => {
                    survey_bus.cancel(&survey_id);
                    send_survey_close_commands(
                        open,
                        &windows,
                        &survey_id,
                        tab_name,
                        SurveyCloseReason::Cancelled,
                        events_tx,
                    );
                    ControlResponse::Error {
                        message: "survey cancelled before a reply".into(),
                    }
                }
            }
        },
        _ = &mut *client_eof => {
            survey_bus.cancel(&survey_id);
            send_survey_close_commands(
                open,
                &windows,
                &survey_id,
                tab_name,
                SurveyCloseReason::Cancelled,
                events_tx,
            );
            ControlResponse::Error {
                message: "survey client disconnected before a reply".into(),
            }
        },
        // No reply within the window: drop the parked oneshot so it does not
        // leak and answer with a distinct Timeout (the CLI maps it to exit
        // 124). A late host answer then finds the id gone and no-ops.
        _ = tokio::time::sleep_until(deadline) => {
            survey_bus.cancel(&survey_id);
            send_survey_close_commands(
                open,
                &windows,
                &survey_id,
                tab_name,
                SurveyCloseReason::TimedOut,
                events_tx,
            );
            ControlResponse::Timeout {
                message: format!("no reply within {timeout_secs}s"),
            }
        },
    }
}

/// Push `close_survey` for `survey_id` to each of `windows`, once, over the
/// `/ws` broadcast. It takes the survey's open record and drops it first
/// (after a reply, `complete_survey` already took the survey out): a socket
/// subscribed before this point receives the close, and one that attaches
/// after it is synced without the survey, so no window misses both. After a
/// reply the close goes to the answering window too, since every SPA
/// instance sharing that window id shows the survey.
fn send_survey_close_commands(
    open: crate::survey::OpenSurveyGuard<'_>,
    windows: &[String],
    survey_id: &str,
    tab_name: Option<&str>,
    reason: SurveyCloseReason,
    events_tx: &broadcast::Sender<String>,
) {
    drop(open);
    for window_id in windows {
        let _ = send_window_command(
            window_id,
            WindowCommand::CloseSurvey {
                survey_id: survey_id.to_string(),
                reason,
                tab_name: tab_name.map(str::to_string),
            },
            events_tx,
        );
    }
}

/// The stdout line the CLI prints for a completed survey. Each variant prints
/// a distinct line so the asking agent can tell an answer from a deferral from
/// a dismissal: the chosen option label; the "host will follow up later"
/// signal on `[F]`; or the dismissed line.
fn format_survey_reply(reply: &SurveyReply) -> String {
    match reply {
        SurveyReply::Option { option_label, .. } => option_label.clone(),
        SurveyReply::Followup { .. } => "host will follow up later".to_string(),
        SurveyReply::Dismissed { .. } => "survey dismissed; no answer".to_string(),
    }
}

/// How long `cs pane` waits for the SPA to answer before giving up. The SPA
/// replies in milliseconds (no user interaction, unlike a survey), so this
/// only fires when the target window is not actually connected (e.g. the
/// browser tab was closed while the terminal lived on), keeping `cs pane`
/// from blocking forever in that case.
const PANE_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Resolve the target SPA window for a `cs pane` command. Prefer the explicit
/// `window_id` ($CHAN_WINDOW_ID); otherwise resolve `tab_name` (`--tab-name`)
/// to the single live window owning that tab via `window_ids_matching`, so
/// the command works from a context with no $CHAN_WINDOW_ID (an unbound
/// agent, a native terminal). Errors when neither is given, when a tab
/// selector matches no window, or when it is ambiguous.
fn resolve_pane_window(
    window_id: Option<String>,
    tab_name: Option<&str>,
    terminal_registry: Option<&Arc<TerminalRegistry>>,
) -> Result<String, String> {
    if let Some(window_id) = window_id {
        let trimmed = window_id.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let Some(tab_name) = tab_name.map(str::trim).filter(|t| !t.is_empty()) else {
        return Err(
            "cs pane needs a target: run inside a chan terminal ($CHAN_WINDOW_ID) or pass --tab-name"
                .into(),
        );
    };
    let Some(registry) = terminal_registry else {
        return Err("terminal registry unavailable".into());
    };
    let mut windows = registry.window_ids_matching(Some(tab_name), None);
    match windows.len() {
        0 => Err(format!("no live window owns a tab named {tab_name:?}")),
        1 => Ok(windows.pop().expect("one window")),
        n => Err(format!(
            "{n} live windows own a tab named {tab_name:?}; --tab-name must resolve to one"
        )),
    }
}

/// The shared `cs pane` round-trip: mint a request id, build the
/// window_command from it (a query or an exec), push it to `window_id`, park
/// a oneshot on the window bus, and AWAIT the SPA's reply (delivered by `POST
/// /api/window/reply` -> `WindowBus::complete`). The returned message is the
/// reply payload JSON the CLI formats. Mirrors `handle_survey`'s register ->
/// push -> await shape, with a timeout since no user is in the loop.
async fn pane_round_trip<F>(
    window_id: &str,
    make_command: F,
    events_tx: &broadcast::Sender<String>,
    window_bus: &Arc<crate::window_bus::WindowBus>,
    session_registry: &SessionRegistry,
) -> ControlResponse
where
    F: FnOnce(String) -> WindowCommand,
{
    // Park the oneshot BEFORE pushing the command so a fast reply cannot
    // arrive before the request is registered.
    let (request_id, rx) = window_bus.register();
    if let Err(message) = send_window_command_if_live(
        session_registry,
        window_id,
        make_command(request_id.clone()),
        events_tx,
    ) {
        window_bus.cancel(&request_id);
        return ControlResponse::Error { message };
    }
    // Block until the reply route fires the oneshot, or the timeout elapses
    // (the window never answered). Cancel the parked entry on either failure
    // so it does not leak.
    match tokio::time::timeout(PANE_REPLY_TIMEOUT, rx).await {
        Ok(Ok(payload)) => match serde_json::to_string(&payload) {
            Ok(json) => ControlResponse::Ok { message: json },
            Err(e) => ControlResponse::Error {
                message: format!("encode pane reply: {e}"),
            },
        },
        Ok(Err(_)) => {
            window_bus.cancel(&request_id);
            ControlResponse::Error {
                message: "pane request cancelled before a reply".into(),
            }
        }
        Err(_elapsed) => {
            window_bus.cancel(&request_id);
            ControlResponse::Error {
                message: "no reply from the window (is it open in a browser?)".into(),
            }
        }
    }
}

/// `cs pane`: resolve the target window, then round-trip the command
/// `make_command` builds around the request id: a `pane_query` for the layout
/// snapshot, or a `pane_exec` carrying an op (new / focus / resize / equalize /
/// swap / close). The reply payload is what the CLI formats.
async fn handle_pane<F>(
    window_id: Option<String>,
    tab_name: Option<String>,
    make_command: F,
    events_tx: &broadcast::Sender<String>,
    window_bus: &Arc<crate::window_bus::WindowBus>,
    terminal_registry: Option<&Arc<TerminalRegistry>>,
    session_registry: &SessionRegistry,
) -> ControlResponse
where
    F: FnOnce(String) -> WindowCommand,
{
    let target = match resolve_pane_window(window_id, tab_name.as_deref(), terminal_registry) {
        Ok(target) => target,
        Err(message) => return ControlResponse::Error { message },
    };
    if let Err(message) = require_connected_window(session_registry, &target) {
        return ControlResponse::Error { message };
    }
    pane_round_trip(
        &target,
        make_command,
        events_tx,
        window_bus,
        session_registry,
    )
    .await
}

/// The `cs export` no-renderer refusal. Only a live SPA window can run an
/// export job (the `format -> exporter` registry lives in the frontend).
const EXPORT_NO_RENDERER: &str = "no connected renderer: an open workspace window does the \
     rendering (the terminal running cs does not); open the workspace in a browser or \
     chan-desktop";

#[derive(Clone, Copy)]
struct ExportRuntime<'a> {
    session_registry: &'a SessionRegistry,
    events_tx: &'a broadcast::Sender<String>,
    window_bus: &'a crate::window_bus::WindowBus,
}

/// Retires an export job and sends export-stop if its handler drops before an
/// ordinary return, whose arms already remove the job.
struct ExportHandlerGuard<'w, 'r> {
    window_id: &'w str,
    request_id: String,
    runtime: ExportRuntime<'r>,
}

impl Drop for ExportHandlerGuard<'_, '_> {
    fn drop(&mut self) {
        if self.runtime.window_bus.retire_export_now(&self.request_id) {
            let _ = send_window_command_if_live(
                self.runtime.session_registry,
                self.window_id,
                WindowCommand::ExportStop {
                    id: self.request_id.clone(),
                },
                self.runtime.events_tx,
            );
        }
    }
}

/// Resolve the export target: the most recently active live workspace
/// window, approximated as the LATEST-JOINED live `/ws` participant (the
/// registry tracks liveness and join order, not focus). With one window
/// open (the common case) that is simply the open window.
fn resolve_export_window(
    session_registry: &SessionRegistry,
    preferred: Option<&str>,
) -> Result<String, String> {
    let snapshot = session_registry.snapshot(std::time::Instant::now());
    if let Some(preferred) = preferred {
        if snapshot
            .participants
            .iter()
            .any(|p| p.window_id == preferred && p.status == ParticipantState::Live)
        {
            return Ok(preferred.to_string());
        }
    }
    snapshot
        .participants
        .iter()
        // `snapshot` orders by join sequence; scan latest-joined first.
        .rev()
        .find(|p| p.status == ParticipantState::Live)
        .map(|p| p.window_id.clone())
        .ok_or_else(|| EXPORT_NO_RENDERER.to_string())
}

/// The default `cs export` output path: the source with its extension
/// swapped for the format string (`notes/doc.md` + `pdf` ->
/// `notes/doc.pdf`). Only the final component's extension changes, so the
/// workspace-relative directory part passes through untouched.
fn default_export_out(path: &str, format: &str) -> String {
    std::path::Path::new(path)
        .with_extension(format)
        .to_string_lossy()
        .into_owned()
}

/// `cs export`: validate, resolve the FINAL output path (Contract: the
/// frame never carries an unresolved default), pick the renderer window,
/// and run the round-trip.
#[cfg(all(test, unix))]
async fn handle_export(
    path: String,
    format: String,
    out: Option<String>,
    preferred_window_id: Option<String>,
    session_registry: &Arc<SessionRegistry>,
    events_tx: &broadcast::Sender<String>,
    window_bus: &Arc<crate::window_bus::WindowBus>,
) -> ControlResponse {
    handle_export_until_client_eof(
        path,
        format,
        out,
        preferred_window_id,
        ExportRuntime {
            session_registry,
            events_tx,
            window_bus,
        },
        &mut std::future::pending(),
    )
    .await
}

async fn handle_export_until_client_eof<F>(
    path: String,
    format: String,
    out: Option<String>,
    preferred_window_id: Option<String>,
    runtime: ExportRuntime<'_>,
    client_eof: &mut F,
) -> ControlResponse
where
    F: std::future::Future<Output = ()> + Unpin,
{
    let path = path.trim().to_string();
    if path.is_empty() {
        return ControlResponse::Error {
            message: "export needs a source path".into(),
        };
    }
    let format = format.trim().to_string();
    if format.is_empty() {
        return ControlResponse::Error {
            message: "export needs a format".into(),
        };
    }
    let out = out
        .map(|o| o.trim().to_string())
        .filter(|o| !o.is_empty())
        .unwrap_or_else(|| default_export_out(&path, &format));
    let target =
        match resolve_export_window(runtime.session_registry, preferred_window_id.as_deref()) {
            Ok(target) => target,
            Err(message) => return ControlResponse::Error { message },
        };
    export_round_trip_until_client_eof(&target, path, format, out, runtime, client_eof).await
}

/// The `cs export` round-trip, mirroring [`pane_round_trip`]: park the
/// oneshot BEFORE pushing the `export-job` command so a fast reply cannot
/// beat the registration, then await the renderer's `{ ok, out }` /
/// `{ ok: false, error }` payload from `POST /api/window/reply`.
#[cfg(all(test, unix))]
async fn export_round_trip(
    window_id: &str,
    path: String,
    format: String,
    out: String,
    _session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
    window_bus: &Arc<crate::window_bus::WindowBus>,
) -> ControlResponse {
    export_round_trip_until_client_eof(
        window_id,
        path,
        format,
        out,
        ExportRuntime {
            session_registry: _session_registry,
            events_tx,
            window_bus,
        },
        &mut std::future::pending(),
    )
    .await
}

async fn export_round_trip_until_client_eof<F>(
    window_id: &str,
    path: String,
    format: String,
    out: String,
    runtime: ExportRuntime<'_>,
    client_eof: &mut F,
) -> ControlResponse
where
    F: std::future::Future<Output = ()> + Unpin,
{
    let ExportRuntime {
        session_registry,
        events_tx,
        window_bus,
    } = runtime;
    let (request_id, mut rx, mut progress) = window_bus.register_export(out.clone());
    let _handler_guard = ExportHandlerGuard {
        window_id,
        request_id: request_id.clone(),
        runtime,
    };
    let job = window_bus.export_job(&request_id).expect("new export job");
    let mut commits = job.commit_changes();
    let command = WindowCommand::ExportJob {
        id: request_id.clone(),
        path,
        format,
        out: out.clone(),
        guarded_upload: true,
    };
    if let Err(message) =
        send_window_command_if_live(session_registry, window_id, command, events_tx)
    {
        window_bus.retire_export(&request_id).await;
        return ControlResponse::Error { message };
    }
    let (mut quiet, absolute) = job.deadlines();
    loop {
        tokio::select! {
            biased;
            reply = &mut rx => {
                let committed = job.retire().await;
                if let Some(error) = job.failure() {
                    let _ = send_window_command_if_live(session_registry, window_id, WindowCommand::ExportStop { id: request_id }, events_tx);
                    return failed_export_response(&out, error);
                }
                let mut response = if committed {
                    ControlResponse::Export {
                        out_path: out.clone(),
                        window_id: None,
                    }
                } else {
                    match reply {
                        Ok(payload) => export_reply_response(&payload),
                        Err(_) => ControlResponse::Error { message: "export request cancelled before a reply".into() },
                    }
                };
                if let ControlResponse::Export { window_id: actual, .. } = &mut response {
                    *actual = Some(window_id.to_string());
                }
                return response;
            }
            () = &mut *client_eof => {
                let committed = window_bus.retire_export(&request_id).await || job.retire().await;
                let _ = send_window_command_if_live(session_registry, window_id, WindowCommand::ExportStop { id: request_id }, events_tx);
                if let Some(error) = job.failure() {
                    return failed_export_response(&out, error);
                }
                if committed {
                    return ControlResponse::Export { out_path: out, window_id: Some(window_id.to_string()) };
                }
                return ControlResponse::Error { message: format!("export in window {window_id} cancelled when its caller closed") };
            }
            _ = tokio::time::sleep_until(absolute) => {
                let committed = window_bus.retire_export(&request_id).await || job.retire().await;
                return finish_export_at_bound(window_id, &request_id, &out, "15m absolute", committed, job.failure(), runtime);
            }
            changed = commits.changed() => {
                if changed.is_ok() {
                    commits.borrow_and_update();
                    if let Some(error) = job.failure() {
                        window_bus.retire_export(&request_id).await;
                        let _ = send_window_command_if_live(session_registry, window_id, WindowCommand::ExportStop { id: request_id }, events_tx);
                        return failed_export_response(&out, error);
                    }
                }
            }
            changed = progress.changed() => {
                if changed.is_ok() {
                    progress.borrow_and_update();
                    quiet = job.deadlines().0;
                }
            }
            _ = tokio::time::sleep_until(quiet) => {
                match window_bus.retire_export_if_quiet_elapsed(&request_id, tokio::time::Instant::now()).await {
                    Ok(committed) => return finish_export_at_bound(window_id, &request_id, &out, "90s quiet", committed || job.retire().await, job.failure(), runtime),
                    Err(next_deadline) => quiet = next_deadline,
                }
            }
        }
    }
}

fn failed_export_response(out: &str, error: String) -> ControlResponse {
    ControlResponse::Error {
        message: format!("export write failed: {error}; output path {out} may hold the file"),
    }
}

fn finish_export_at_bound(
    window_id: &str,
    request_id: &str,
    out: &str,
    bound: &str,
    committed: bool,
    failure: Option<String>,
    runtime: ExportRuntime<'_>,
) -> ControlResponse {
    let _ = send_window_command_if_live(
        runtime.session_registry,
        window_id,
        WindowCommand::ExportStop {
            id: request_id.to_string(),
        },
        runtime.events_tx,
    );
    if let Some(error) = failure {
        return failed_export_response(out, error);
    }
    if committed {
        return ControlResponse::Export {
            out_path: out.to_string(),
            window_id: Some(window_id.to_string()),
        };
    }
    ControlResponse::Timeout {
        message: format!("export in window {window_id} reached its {bound} bound"),
    }
}

/// Interpret the renderer's export reply payload: `{ ok: true, out }` is
/// the dedicated Export success carrying the final output path; `{ ok:
/// false, error }` (and anything malformed) is an error, with the
/// renderer's own message when it sent one.
fn export_reply_response(payload: &serde_json::Value) -> ControlResponse {
    if payload.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        let out_path = payload
            .get("out")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        if out_path.is_empty() {
            return ControlResponse::Error {
                message: "renderer reply missing `out`".into(),
            };
        }
        return ControlResponse::Export {
            out_path,
            window_id: None,
        };
    }
    let message = payload
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("export failed in the renderer")
        .to_string();
    ControlResponse::Error { message }
}

/// How long a `cs copy` / `cs paste` round-trip waits for the SPA's reply.
/// Longer than the pane query's 5s because the reply can wait on a person: a
/// plain browser may raise a clipboard permission prompt to click, and the
/// desktop's native backend may itself be waiting on the OS clipboard owner.
const CLIPBOARD_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The shared `cs copy` / `cs paste` round-trip: mint a request id, push the
/// clipboard window_command, park a oneshot on the window bus, and AWAIT the
/// SPA's reply. Returns the opaque reply payload; the caller interprets it
/// (copy reads `{ ok }` / `{ error }`, paste reads `{ mime, data_b64 }`). The
/// `Err` arm carries a ready-made [`ControlResponse`] for the failure paths
/// (send failed, cancelled, or timed out) so the handlers just `?`-style
/// early-return it. An elapsed reply window answers the typed
/// [`ControlResponse::Timeout`] (the CLI maps it to exit 124). The message
/// names both stalls that produce it - the native clipboard backend and an
/// unanswered browser permission prompt - instead of implying the window is
/// gone or that a permission is the only possible cause.
async fn clipboard_round_trip<F>(
    window_id: &str,
    make_command: F,
    events_tx: &broadcast::Sender<String>,
    window_bus: &Arc<crate::window_bus::WindowBus>,
) -> Result<serde_json::Value, ControlResponse>
where
    F: FnOnce(String) -> WindowCommand,
{
    let (request_id, rx) = window_bus.register();
    if let Err(message) =
        send_window_command(window_id, make_command(request_id.clone()), events_tx)
    {
        window_bus.cancel(&request_id);
        return Err(ControlResponse::Error { message });
    }
    match tokio::time::timeout(CLIPBOARD_REPLY_TIMEOUT, rx).await {
        Ok(Ok(payload)) => Ok(payload),
        Ok(Err(_)) => {
            window_bus.cancel(&request_id);
            Err(ControlResponse::Error {
                message: "clipboard request cancelled before a reply".into(),
            })
        }
        Err(_elapsed) => {
            window_bus.cancel(&request_id);
            Err(ControlResponse::Timeout {
                message: format!(
                    "no clipboard reply from the window within {}s; the native clipboard \
                     backend or the browser's clipboard permission may be stalled - focus \
                     the Chan window and retry",
                    CLIPBOARD_REPLY_TIMEOUT.as_secs()
                ),
            })
        }
    }
}

/// Pick the clipboard MIME for `cs copy` bytes that arrived with no `--mime`,
/// reusing the file-browser content detectors. Order matters: an image is
/// checked by magic bytes first (it would fail the text check anyway), then
/// an HTML signature, then plain UTF-8 text. Returns `None` for bytes that
/// are none of these, so the handler can tell the user to pass `--mime`.
fn detect_clipboard_mime(bytes: &[u8]) -> Option<&'static str> {
    if let Some(image) = chan_workspace::fs_ops::sniff_image_mime(bytes) {
        return Some(image);
    }
    if looks_like_html(bytes) {
        return Some("text/html");
    }
    if chan_workspace::fs_ops::looks_like_text(bytes) {
        return Some("text/plain;charset=utf-8");
    }
    None
}

/// A light HTML signature sniff: after skipping a UTF-8 BOM and leading
/// whitespace, does the content open with `<!doctype html` or `<html`
/// (case-insensitive)? Deliberately conservative - a bare `<p>` fragment is
/// left as plain text; the user forces HTML with `cs copy --html` when they
/// mean a fragment.
fn looks_like_html(bytes: &[u8]) -> bool {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let trimmed = match bytes.iter().position(|b| !b.is_ascii_whitespace()) {
        Some(i) => &bytes[i..],
        None => return false,
    };
    let head = &trimmed[..trimmed.len().min(15)];
    let lower: Vec<u8> = head.iter().map(u8::to_ascii_lowercase).collect();
    lower.starts_with(b"<!doctype html") || lower.starts_with(b"<html")
}

/// `cs copy`: push the stdin bytes onto the window's clipboard. Resolves the
/// MIME (explicit `--mime`, else a content sniff), round-trips the write, and
/// maps the SPA's ack to an Ok summary or an Error the CLI exits non-zero on.
async fn handle_clipboard_copy(
    window_id: String,
    data_b64: String,
    mime: Option<String>,
    events_tx: &broadcast::Sender<String>,
    window_bus: &Arc<crate::window_bus::WindowBus>,
) -> ControlResponse {
    if let Err(message) = require_window_id(&window_id) {
        return ControlResponse::Error { message };
    }
    let bytes = match base64::engine::general_purpose::STANDARD.decode(&data_b64) {
        Ok(bytes) => bytes,
        Err(e) => {
            return ControlResponse::Error {
                message: format!("invalid base64 clipboard payload: {e}"),
            }
        }
    };
    if bytes.is_empty() {
        return ControlResponse::Error {
            message: "nothing on stdin to copy".into(),
        };
    }
    // Defense in depth behind the control-socket framing cap: refuse an
    // over-cap payload rather than fan it out to every `/ws` subscriber.
    if bytes.len() > MAX_CLIPBOARD_BYTES {
        return ControlResponse::Error {
            message: format!(
                "clipboard payload too large (max {} MB)",
                MAX_CLIPBOARD_BYTES / (1024 * 1024)
            ),
        };
    }
    let mime = match mime {
        Some(mime) => mime,
        None => match detect_clipboard_mime(&bytes) {
            Some(mime) => mime.to_string(),
            None => {
                return ControlResponse::Error {
                    message: "unsupported clipboard content; pass --mime to force a type".into(),
                }
            }
        },
    };
    // A forced `--mime text/*` on binary would otherwise be lossy-decoded to
    // U+FFFD on the clipboard while reporting success; refuse it instead. A
    // sniffed text mime already passed the UTF-8 check in `looks_like_text`.
    if mime.starts_with("text/") && std::str::from_utf8(&bytes).is_err() {
        return ControlResponse::Error {
            message: format!("clipboard content is not valid UTF-8 for {mime}"),
        };
    }
    let byte_len = bytes.len();
    let payload = match clipboard_round_trip(
        &window_id,
        |request_id| WindowCommand::ClipboardWrite {
            request_id,
            mime: mime.clone(),
            data_b64,
        },
        events_tx,
        window_bus,
    )
    .await
    {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    if payload.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        ControlResponse::Ok {
            message: format!("copied {byte_len} bytes ({mime})"),
        }
    } else {
        ControlResponse::Error {
            message: payload
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("clipboard write failed")
                .to_string(),
        }
    }
}

/// `cs paste`: read the window's clipboard to stdout. Round-trips the read and
/// returns the `{ mime, data_b64 }` reply as JSON in `Ok.message` (the CLI
/// base64-decodes it to raw bytes), or surfaces the SPA's `{ error }` as an
/// Error so the CLI exits non-zero.
async fn handle_clipboard_paste(
    window_id: String,
    prefer: PastePrefer,
    events_tx: &broadcast::Sender<String>,
    window_bus: &Arc<crate::window_bus::WindowBus>,
) -> ControlResponse {
    if let Err(message) = require_window_id(&window_id) {
        return ControlResponse::Error { message };
    }
    let payload = match clipboard_round_trip(
        &window_id,
        |request_id| WindowCommand::ClipboardRead { request_id, prefer },
        events_tx,
        window_bus,
    )
    .await
    {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    if let Some(error) = payload.get("error").and_then(serde_json::Value::as_str) {
        return ControlResponse::Error {
            message: error.to_string(),
        };
    }
    match serde_json::to_string(&payload) {
        Ok(json) => ControlResponse::Ok { message: json },
        Err(e) => ControlResponse::Error {
            message: format!("encode clipboard reply: {e}"),
        },
    }
}

fn require_window_id(window_id: &str) -> Result<(), String> {
    if window_id.trim().is_empty() {
        Err("window_id is required".into())
    } else {
        Ok(())
    }
}

pub(crate) fn require_connected_window(
    session_registry: &SessionRegistry,
    window_id: &str,
) -> Result<(), String> {
    let connected = session_registry
        .snapshot(std::time::Instant::now())
        .participants
        .into_iter()
        .any(|participant| {
            participant.window_id == window_id && participant.status == ParticipantState::Live
        });
    if connected {
        Ok(())
    } else {
        Err(format!("window {window_id:?} is not connected"))
    }
}

fn into_response(result: Result<String, String>) -> ControlResponse {
    match result {
        Ok(message) => ControlResponse::Ok { message },
        Err(message) => ControlResponse::Error { message },
    }
}

/// `cs session handover`: either a follower REQUESTS leadership (blocks for the
/// leader's accept/reject), or the leader ANSWERS a pending request from its own
/// terminal (`--accept` / `--reject`, the CLI path for a non-visible leader).
/// The request path mirrors `handle_survey_until_client_eof`: park the oneshot,
/// push the prompt to the leader, then block on the reply, opted-in client EOF,
/// or the caller's `--timeout`.
///
/// The biased select polls the reply first, but that poll is not atomic with
/// `HandoverBus::complete`: a completion accepted after the reply arm returns
/// pending can race a ready EOF or deadline. The winning EOF or deadline branch
/// clears the bus and pending slot, and leadership moves only when the reply
/// branch wins.
async fn handle_session_handover_until_client_eof<F>(
    wait: ClientWait<'_, F>,
    session_registry: &SessionRegistry,
    handover_bus: &HandoverBus,
    events_tx: &broadcast::Sender<String>,
    window_id: String,
    to: Option<String>,
    // `None` requests a handover; `Some(true)`/`Some(false)` is the leader
    // answering a pending request with accept / reject.
    answer: Option<bool>,
) -> ControlResponse
where
    F: std::future::Future<Output = ()> + Unpin,
{
    let ClientWait {
        client_eof,
        timeout_secs,
    } = wait;
    // The leader answering a pending request from its own terminal.
    if let Some(accept) = answer {
        let Some(pending) = session_registry.pending_for_leader(&window_id) else {
            return ControlResponse::Error {
                message: "no handover is waiting for your answer".into(),
            };
        };
        let reply = if accept {
            HandoverReply::Accept
        } else {
            HandoverReply::Reject { reason: None }
        };
        handover_bus.complete(&pending.request_id, reply);
        return ControlResponse::Ok {
            message: if accept {
                "handover accepted".into()
            } else {
                "handover rejected".into()
            },
        };
    }
    // A follower requesting handover: park the oneshot BEFORE prompting so a
    // fast answer cannot race ahead of the parked request.
    let (request_id, rx) = handover_bus.register();
    let leader = match session_registry.request_handover(&request_id, &window_id, to.as_deref()) {
        Ok(leader) => leader,
        Err(error) => {
            handover_bus.cancel(&request_id);
            return ControlResponse::Error {
                message: handover_error_message(error),
            };
        }
    };
    let from_name = session_registry
        .snapshot(std::time::Instant::now())
        .participants
        .into_iter()
        .find(|p| p.window_id == window_id)
        .and_then(|p| p.name);
    if let Err(message) = send_window_command(
        &leader,
        WindowCommand::HandoverPrompt {
            request_id: request_id.clone(),
            from_window_id: window_id.clone(),
            from_name,
        },
        events_tx,
    ) {
        handover_bus.cancel(&request_id);
        session_registry.cancel_handover(&request_id);
        return ControlResponse::Error { message };
    }
    let timeout_secs = if timeout_secs == 0 { 30 } else { timeout_secs };
    tokio::select! {
        biased;
        result = rx => {
            match result {
                Ok(reply) => {
                    let accepted = matches!(reply, HandoverReply::Accept);
                    // The answer path only fired the oneshot; apply the leadership move
                    // here, in the requester's handler, so it happens exactly once.
                    let resolved = session_registry.resolve_handover(&request_id, accepted);
                    if accepted {
                        crate::session_roster::broadcast_session_roster(events_tx, session_registry);
                    }
                    match reply {
                        HandoverReply::Accept => {
                            let leader = resolved
                                .and_then(|r| r.new_leader)
                                .unwrap_or_else(|| window_id.clone());
                            ControlResponse::Ok {
                                message: format!("handover accepted; {leader} now leads"),
                            }
                        }
                        HandoverReply::Reject { reason } => ControlResponse::Ok {
                            message: reason
                                .map(|r| format!("handover rejected: {r}"))
                                .unwrap_or_else(|| "handover rejected".into()),
                        },
                    }
                }
                // The sender was dropped without a reply during server shutdown:
                // clear both sides and report it.
                Err(_) => {
                    handover_bus.cancel(&request_id);
                    session_registry.cancel_handover(&request_id);
                    ControlResponse::Error {
                        message: "handover cancelled before a reply".into(),
                    }
                }
            }
        },
        _ = &mut *client_eof => {
            handover_bus.cancel(&request_id);
            session_registry.cancel_handover(&request_id);
            ControlResponse::Error {
                message: "handover client disconnected before a reply".into(),
            }
        },
        // No answer within the window: drop the parked request and clear the
        // pending slot; a late answer then finds nothing.
        _ = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs)) => {
            handover_bus.cancel(&request_id);
            session_registry.cancel_handover(&request_id);
            ControlResponse::Timeout {
                message: format!("no answer within {timeout_secs}s"),
            }
        },
    }
}

/// `cs session takeover [--force]`: become leader. Plain takeover only when the
/// leader is gone/disconnected; `--force` seizes a live leader.
fn handle_session_takeover(
    session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
    window_id: String,
    force: bool,
) -> ControlResponse {
    match session_registry.takeover(&window_id, force) {
        Ok(true) => {
            crate::session_roster::broadcast_session_roster(events_tx, session_registry);
            ControlResponse::Ok {
                message: "you are now the leader".into(),
            }
        }
        Ok(false) => ControlResponse::Ok {
            message: "you already lead this session".into(),
        },
        Err(error) => ControlResponse::Error {
            message: handover_error_message(error),
        },
    }
}

/// Map a [`HandoverError`] to a clear CLI message.
fn handover_error_message(error: HandoverError) -> String {
    match error {
        HandoverError::NotAParticipant => "you are not a participant in this session".into(),
        HandoverError::NoLeader => "this session has no leader to hand over from".into(),
        HandoverError::UnknownTarget => "the handover target is not a session participant".into(),
        HandoverError::AlreadyLeader => "that window already leads this session".into(),
        HandoverError::AlreadyPending => "another handover is already in flight".into(),
        HandoverError::LeaderNotLive => {
            "the leader is not connected; use `cs session takeover` instead".into()
        }
        HandoverError::LeaderLive => {
            "the leader is live; ask with `cs session handover`, or seize it with `--force`".into()
        }
    }
}

/// `cs window new`: ask the desktop to spawn a window whose kind is
/// derived from the calling tenant -- a terminal tenant spawns a terminal
/// window, a workspace tenant spawns another window of that workspace.
/// Replies with the new window id once that window's event socket is live,
/// or a timeout ten seconds after the desktop's mint reply. Refuses
/// ([`crate::NO_DESKTOP`]) when no desktop is attached.
async fn handle_window_new(
    desktop: &crate::desktop_window_ops::DesktopBridge,
    workspace_cell: &Arc<RwLock<Option<WorkspaceCell>>>,
    tenant: ControlTenant,
    session_registry: &SessionRegistry,
    focus: bool,
) -> ControlResponse {
    use crate::desktop_window_ops::{DesktopWindowOp, NewWindowKind};
    const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);

    let kind = match tenant {
        ControlTenant::TerminalOnly => NewWindowKind::Terminal,
        ControlTenant::Workspace => {
            let workspace = match workspace_from_cell(workspace_cell) {
                Ok(workspace) => workspace,
                Err(message) => return ControlResponse::Error { message },
            };
            NewWindowKind::Workspace {
                key: workspace.root().to_string_lossy().into_owned(),
            }
        }
    };
    let window_id = match desktop
        .dispatch(|reply| DesktopWindowOp::New { kind, focus, reply })
        .await
    {
        Ok(id) => id,
        Err(message) => return ControlResponse::Error { message },
    };
    // The registry's set-once change notifier belongs to the host. Poll the
    // same predicate the next --window command uses without replacing it.
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    loop {
        let connected = require_connected_window(session_registry, &window_id).is_ok();
        let observed_at = tokio::time::Instant::now();
        // The first poll at or after the deadline accepts a live window or ends the wait.
        if connected {
            return ControlResponse::Ok { message: window_id };
        }
        if observed_at >= deadline {
            return ControlResponse::Timeout {
                message: format!(
                    "timed out waiting for window {window_id:?} to connect after {} seconds",
                    CONNECT_TIMEOUT.as_secs()
                ),
            };
        }
        let next_poll = observed_at + POLL_INTERVAL;
        tokio::time::sleep_until(next_poll.min(deadline)).await;
    }
}

/// `cs window rm`: authoritatively remove the window. The host weak drops the
/// persisted registry row, reaps its terminal sessions + layout blob, and fires
/// the window watch so any live native window closes -- so an offline/dead row is
/// removable even with no desktop attached. Live shells are guarded server-side:
/// without `force`, a window with live terminals is refused, so a removal never
/// kills a running agent by surprise. An attached desktop answers before the
/// host discards anything and can refuse the removal whatever `force` says:
/// it does when the window is chan's last shown one and terminals elsewhere
/// would end with the process. A stale saved layout with no row is still
/// cleaned; an unknown id errors.
async fn handle_window_close(
    desktop: &crate::desktop_window_ops::DesktopBridge,
    unserve: &UnserveScope,
    workspace_cell: &Arc<RwLock<Option<WorkspaceCell>>>,
    tenant: ControlTenant,
    id: String,
    force: bool,
) -> ControlResponse {
    use crate::desktop_window_ops::DesktopWindowOp;

    // The host weak is the only authority that can drop a persisted window row
    // (and reap its PTYs + layout blob) -- even an offline/dead row with no live
    // native window, which is the whole point of `cs window rm`.
    let host = match unserve {
        UnserveScope::Host(weak) => weak.upgrade(),
        UnserveScope::Standalone { .. } | UnserveScope::Unsupported => None,
    };

    // --force guard: refuse a removal that would kill live shells unless forced.
    // Runs server-side (this host owns the PTYs) so it holds headless too, where
    // there is no desktop confirm dialog. Disconnect/reload never reaches here,
    // so persisted sessions are untouched.
    if !force {
        if let Some(host) = host.as_ref() {
            let live = host.live_terminal_count(&id);
            if live > 0 {
                return ControlResponse::Error {
                    message: format!(
                        "window {id} has {live} live terminal session(s); \
                         re-run with --force to remove them"
                    ),
                };
            }
        }
    }

    // The desktop answers first, as it does for the launcher's close route. It
    // refuses to take away chan's last shown window while terminals elsewhere
    // would end with the process, which no `force` overrides, and otherwise
    // discards a local row itself before it destroys the native window, so the
    // host's discard below then finds that row gone. Read the rows first to tell
    // that apart from an id nothing knows. A headless host answers NO_DESKTOP:
    // it has no window to lose, and the discard below closes any view through
    // the window watch.
    let listed = host.as_ref().is_some_and(|host| {
        host.assemble_window_records()
            .iter()
            .any(|record| record.window_id == id)
    });
    let (destroyed, desktop_closed) = match desktop
        .dispatch(|reply| DesktopWindowOp::Close {
            id: id.clone(),
            reply,
        })
        .await
    {
        Ok(destroyed) => (destroyed, true),
        Err(message) if message == crate::NO_DESKTOP => (false, false),
        Err(message) => return ControlResponse::Error { message },
    };

    // Authoritative removal: drop the registry row + reap sessions + blob. The
    // window watch fires, so any live native window closes from the registry
    // change. `false` ⇒ this host owns no such row (e.g. a connected devserver
    // owns it, or the desktop discarded it above).
    let discarded = host
        .as_ref()
        .map(|host| host.discard_window(&id).unwrap_or(false))
        .unwrap_or(false)
        || (desktop_closed && listed);

    // Fallback only when nothing was discarded: a stale saved layout blob with no
    // feed row (discard_window already deletes the blob of any row it owns).
    // Current workspace tenant only -- a terminal tenant has no on-disk blob and a
    // foreign workspace's blob is unreachable from here (a known limitation).
    let had_blob = if !discarded && tenant == ControlTenant::Workspace {
        match try_workspace_from_cell(workspace_cell) {
            Ok(workspace) => {
                let key = id.clone();
                tokio::task::spawn_blocking(move || {
                    let existed = workspace
                        .get_session(&key)
                        .map(|blob| blob.is_some())
                        .unwrap_or(false);
                    if existed {
                        let _ = workspace.delete_session(&key);
                    }
                    existed
                })
                .await
                .unwrap_or(false)
            }
            // A held cell hides whether the window left a saved layout.
            // With no window closed either, that is not an answer that
            // nothing by this id exists.
            Err(StateAccessError::Busy) if !destroyed => {
                return ControlResponse::Error {
                    message: crate::error::WORKSPACE_BUSY.to_string(),
                };
            }
            Err(_) => false,
        }
    } else {
        false
    };

    match (discarded, destroyed, had_blob) {
        (true, _, _) => ControlResponse::Ok {
            message: format!("removed window {id}"),
        },
        (false, true, _) => ControlResponse::Ok {
            message: format!("closed window {id}"),
        },
        (false, false, true) => ControlResponse::Ok {
            message: format!("deleted saved layout for {id} (no live window)"),
        },
        (false, false, false) => ControlResponse::Error {
            message: format!("no window or saved layout for {id}"),
        },
    }
}

/// The fields of a `cs tunnel` request, as they arrive on the socket.
struct TunnelRequest {
    session_id: Option<String>,
    window_id: String,
    proto: chan_revtunnel::Proto,
    specs: Vec<chan_shell::TunnelSpecRequest>,
}

/// Re-validate a `cs tunnel` request into its specs. The CLI already parsed
/// the user's specs so a typo fails locally, and the server parses the result
/// AGAIN because it does not trust clients: these fields are JSON from
/// whatever wrote to the socket. UDP is refused here rather than downgraded,
/// so a `--udp` request never silently forwards TCP, and a desktop listener
/// named twice is refused before anything is registered.
fn tunnel_specs_from_request(
    req: &TunnelRequest,
) -> Result<Vec<chan_revtunnel::TunnelSpec>, String> {
    if req.proto == chan_revtunnel::Proto::Udp {
        return Err("udp tunnels are not implemented yet; cs tunnel forwards tcp only".into());
    }
    if req.specs.is_empty() {
        return Err("a tunnel request names no spec".into());
    }
    let mut specs = Vec::with_capacity(req.specs.len());
    for spec in &req.specs {
        let bind_addr = spec
            .bind_addr
            .parse::<std::net::IpAddr>()
            .map_err(|_| format!("invalid tunnel bind address {:?}", spec.bind_addr))?;
        if spec.devserver_port == 0 {
            return Err(
                "devserver port 0 has nothing to dial; name the port your server listens on".into(),
            );
        }
        specs.push(chan_revtunnel::TunnelSpec {
            proto: req.proto,
            bind_addr,
            desktop_port: spec.desktop_port,
            devserver_port: spec.devserver_port,
        });
    }
    if let Some(repeated) = chan_revtunnel::spec::duplicate_listener(&specs) {
        return Err(format!(
            "desktop listener {} is named twice",
            chan_revtunnel::spec::render_authority(repeated.bind_addr, repeated.desktop_port)
        ));
    }
    Ok(specs)
}

/// The ready-timeout error. A command of one tunnel keeps the one-tunnel
/// wording; a group names how many listeners never answered.
fn tunnel_ready_timeout_message(window_id: &str, unanswered: usize, total: usize) -> String {
    let which = if total > 1 {
        format!("for {unanswered} of {total} tunnels ")
    } else {
        String::new()
    };
    format!(
        "no chan app answered {which}within {}s: window {window_id:?} must be open in the \
         owner's chan-desktop or chan phone app, the only clients that can host a tunnel \
         (a browser tab cannot)",
        chan_revtunnel::wire::READY_TIMEOUT_SECS
    )
}

/// `cs tunnel`: hold every tunnel of one command open for as long as this
/// connection lives.
///
/// The tunnels' lifetime IS this command's. The registration guards are
/// dropped by every exit below (including a cancelled task), which
/// deregisters every tunnel of the command and closes the desktop's control
/// sockets, so there is exactly one teardown path and the group ends whole:
/// one listener the desktop cannot bind, or one it never reports, ends the
/// others with it, and so does the app that answered one leaving before the
/// rest have answered. Two lines can reach the client: the `Ok` acknowledgement
/// once every listener is reported bound, and a later `Error` if the desktop
/// dies while the tunnels are up.
async fn handle_tunnel<R, W>(
    mut reader: R,
    write: &mut W,
    ctx: &ControlSocketCtx,
    req: TunnelRequest,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    use futures::StreamExt;

    let specs = match tunnel_specs_from_request(&req) {
        Ok(specs) => specs,
        Err(message) => return write_response(write, &ControlResponse::Error { message }).await,
    };

    let mut status = ctx.terminal_registry.get().and_then(|registry| {
        registry.lease_request_status(
            req.session_id.as_deref(),
            chan_library::terminal_sessions::ChanRequestStatus::Tunnel,
        )
    });

    // The registry lives on the host, which is also what makes a tunnel
    // possible at all: a standalone `chan serve` has no window a desktop owns.
    let host = match &ctx.unserve {
        UnserveScope::Host(weak) => weak.upgrade(),
        UnserveScope::Standalone { .. } | UnserveScope::Unsupported => None,
    };
    let Some(host) = host else {
        if let Some(status) = status.take() {
            status.tunnel_failed(false);
        }
        return write_response(
            write,
            &ControlResponse::Error {
                message: "cs tunnel needs a devserver; \
                          this server serves a single workspace and hosts no tunnels"
                    .into(),
            },
        )
        .await;
    };

    if !host.hosts_tunnels() {
        if let Some(status) = status.take() {
            status.tunnel_failed(false);
        }
        return write_response(
            write,
            &ControlResponse::Error {
                message: "cs tunnel forwards ports of the desktop machine to a devserver; \
                          this terminal runs on chan-desktop's own machine, so there is \
                          nothing to forward (run it in a devserver terminal)"
                    .into(),
            },
        )
        .await;
    }

    // Each id is the ONLY thing naming its tunnel on the two public WebSocket
    // paths, so they are minted here with the same unguessable token generator
    // the per-window tokens use. The command is admitted under the host's cap
    // whole, or refused whole before any trigger.
    let tunnels: Vec<(String, chan_revtunnel::TunnelSpec)> = specs
        .iter()
        .map(|spec| (crate::auth::random_token(), spec.clone()))
        .collect();
    let mut registrations = match host.tunnel_registry().admit(ctx.tunnel_max_live, tunnels) {
        Ok(registrations) => registrations,
        Err(refused) => {
            if let Some(status) = status.take() {
                status.tunnel_failed(false);
            }
            return write_response(
                write,
                &ControlResponse::Error {
                    message: format!("{refused}; raise server.tunnel.max_live to admit more"),
                },
            )
            .await;
        }
    };

    // The triggers, one per tunnel. Fire-and-forget by construction: each
    // answer comes back out of band on the control WebSocket the desktop
    // dials for that tunnel. A zero-subscriber send means no window is
    // connected at all, which is the error the user needs to see.
    for (registration, spec) in registrations.iter().zip(&specs) {
        if let Err(message) = send_window_command(
            &req.window_id,
            WindowCommand::TunnelOpen {
                tunnel_id: registration.tunnel_id.clone(),
                proto: spec.proto,
                bind_addr: spec.bind_addr.to_string(),
                desktop_port: spec.desktop_port,
                devserver_port: spec.devserver_port,
                half_close: chan_revtunnel::wire::HALF_CLOSE_SUPPORTED,
            },
            &ctx.events_tx,
        ) {
            if let Some(status) = status.take() {
                status.tunnel_failed(false);
            }
            return write_response(write, &ControlResponse::Error { message }).await;
        }
    }

    // Every listener must report under the one ready window, and the first
    // failure ends the command: the group is all or nothing.
    let mut bound: Vec<Option<String>> = vec![None; specs.len()];
    let ready_window = tokio::time::sleep(std::time::Duration::from_secs(
        chan_revtunnel::wire::READY_TIMEOUT_SECS,
    ));
    tokio::pin!(ready_window);
    // Each answering app's leaving, watched while the group waits and after it
    // opens; one stream, so no receiver is polled after it has resolved.
    let mut left = futures::stream::FuturesUnordered::new();
    {
        let mut reports = futures::stream::FuturesUnordered::new();
        for (index, registration) in registrations.iter_mut().enumerate() {
            let chan_revtunnel::server::Registration {
                ready,
                desktop_gone,
                ..
            } = registration;
            reports.push(async move { (index, ready.await) });
            left.push(async move { (index, desktop_gone.await) });
        }
        while bound.iter().any(Option::is_none) {
            tokio::select! {
                // A report and its app's leaving can land together; the
                // report says more.
                biased;
                Some((index, report)) = reports.next() => match report {
                    Ok(chan_revtunnel::server::ReadyReport::Ready { bound: authority }) => {
                        bound[index] = Some(authority);
                    }
                    Ok(chan_revtunnel::server::ReadyReport::Failed { message }) => {
                        if let Some(status) = status.take() { status.tunnel_failed(false); }
                        return write_response(
                            write,
                            &ControlResponse::Error {
                                message: format!(
                                    "the app refused the tunnel ({}): {message}",
                                    specs[index]
                                ),
                            },
                        )
                        .await;
                    }
                    // The registry forgot this tunnel before it was answered;
                    // nothing is left to wait for.
                    Err(_) => {
                        if let Some(status) = status.take() { status.tunnel_failed(false); }
                        return write_response(
                            write,
                            &ControlResponse::Error {
                                message: "tunnel registration ended before the app answered"
                                    .into(),
                            },
                        )
                        .await;
                    }
                },
                // The app that answered one tunnel of a group left before the
                // rest answered, so the group cannot open.
                Some((index, Ok(()))) = left.next() => {
                    if let Some(status) = status.take() { status.tunnel_failed(false); }
                    return write_response(
                        write,
                        &ControlResponse::Error {
                            message: format!(
                                "the app left the tunnel ({}) before the others answered: {}",
                                specs[index],
                                chan_revtunnel::wire::TunnelEnd::DesktopGone.close_reason()
                            ),
                        },
                    )
                    .await;
                }
                // The client left while waiting: drop the registrations and go.
                _ = wait_for_client_eof(&mut reader) => return,
                // The bounded wait elapsed: a `Timeout` line, which the CLI
                // maps to exit 124 as it does for a survey, a copy and a
                // paste, never the generic error.
                _ = &mut ready_window => {
                    if let Some(status) = status.take() { status.tunnel_failed(false); }
                    let unanswered = bound.iter().filter(|authority| authority.is_none()).count();
                    return write_response(
                        write,
                        &ControlResponse::Timeout {
                            message: tunnel_ready_timeout_message(
                                &req.window_id,
                                unanswered,
                                specs.len(),
                            ),
                        },
                    )
                    .await;
                }
            }
        }
    }
    let bound: Vec<String> = bound.into_iter().flatten().collect();

    // `bound` and not the request: a desktop-port-0 request asked the OS for
    // a free port, so only the desktop knows what it actually listens on.
    if let Some(status) = &mut status {
        status.tunnel_ready(
            bound
                .iter()
                .zip(&specs)
                .map(|(authority, spec)| (authority.as_str(), spec.devserver_port)),
        );
    }
    let lines: Vec<String> = bound
        .iter()
        .zip(&specs)
        .map(|(authority, spec)| {
            format!(
                "tunnel open: app {authority} -> devserver 127.0.0.1:{} ({})",
                spec.devserver_port, spec.proto
            )
        })
        .collect();
    write_response(
        write,
        &ControlResponse::Ok {
            message: lines.join("\n"),
        },
    )
    .await;

    tokio::select! {
        // The normal end: the user stopped `cs tunnel`.
        _ = wait_for_client_eof(&mut reader) => {}
        // One desktop serves every tunnel of the command, so one lost
        // control socket ends them all.
        Some(_) = left.next() => {
            if let Some(status) = status.take() { status.tunnel_failed(true); }
            write_response(
                write,
                &ControlResponse::Error {
                    message: format!(
                        "tunnel closed: {}",
                        chan_revtunnel::wire::TunnelEnd::DesktopGone.close_reason()
                    ),
                },
            )
            .await;
        }
    }
}

/// Resolve when the client's read half ends -- it exited, was killed, or its
/// process died. Bytes after the request line are not part of the contract, so
/// they are drained and ignored; only EOF or a read error ends the wait.
async fn wait_for_client_eof<R: AsyncRead + Unpin>(reader: &mut R) {
    let mut scratch = [0u8; 64];
    loop {
        match reader.read(&mut scratch).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

/// Run the shared bounded retrieval contract against this tenant's live
/// workspace and return the core result unchanged.
fn workspace_search_json(
    workspace: &Workspace,
    request: &chan_workspace::WorkspaceSearchRequest,
) -> Result<String, String> {
    let result = workspace
        .workspace_search(request)
        .map_err(|error| format!("workspace search: {error}"))?;
    serde_json::to_string(&result).map_err(|error| format!("serialize workspace search: {error}"))
}

/// The workspace a command works on, taken from the tenant's cell without
/// waiting for it.
///
/// A storage reset or a metadata import holds the cell's write guard for as
/// long as its drain, its operation and its reopen take, and a command's
/// handler runs on a runtime worker, which a wait for the cell would keep
/// from every other request for that long. A held cell is answered
/// [`StateAccessError::Busy`] at once, as the HTTP handlers answer it.
fn try_workspace_from_cell(
    workspace_cell: &RwLock<Option<WorkspaceCell>>,
) -> Result<Arc<Workspace>, StateAccessError> {
    let cell = match workspace_cell.try_read() {
        Ok(cell) => cell,
        Err(TryLockError::WouldBlock) => return Err(StateAccessError::Busy),
        Err(TryLockError::Poisoned(_)) => return Err(StateAccessError::Poisoned),
    };
    // Every caller reaches here only on a workspace tenant: the
    // workspace-only commands are refused upstream by
    // `terminal_tenant_refusal`, and the dual-tenant commands
    // (upload/download/terminal-new/window-new/close) call this only in their
    // `Workspace` arm. A workspace tenant's cell is empty only transiently
    // (the storage-reset swap window).
    cell.as_ref()
        .map(|cell| cell.workspace.clone())
        .ok_or(StateAccessError::Missing)
}

/// [`try_workspace_from_cell`] for a command that answers the failure as
/// its error: the sentence the HTTP handlers answer
/// ([`WORKSPACE_BUSY`](crate::error::WORKSPACE_BUSY)) for a held cell, and
/// what is wrong with the cell otherwise.
fn workspace_from_cell(
    workspace_cell: &Arc<RwLock<Option<WorkspaceCell>>>,
) -> Result<Arc<Workspace>, String> {
    try_workspace_from_cell(workspace_cell).map_err(|error| match error {
        StateAccessError::Busy => crate::error::WORKSPACE_BUSY.to_string(),
        StateAccessError::Poisoned => "workspace cell lock poisoned".to_string(),
        StateAccessError::Missing => "workspace cell unavailable".to_string(),
    })
}

fn send_window_command(
    window_id: &str,
    command: WindowCommand,
    events_tx: &broadcast::Sender<String>,
) -> Result<(), String> {
    let raw = serialize_window_command(window_id, command)?;
    // Window commands fan out over the /ws event broadcast; the SPA window
    // owning `window_id` acts on its frame. `events_tx` is subscribed ONLY by
    // /ws connections, so a zero receiver count means NO window is connected:
    // the command would vanish silently. Surface that as an error rather than
    // a misleading "queued" so the caller knows nothing will happen (the most
    // common cause is running a window-scoped `cs` command outside a chan
    // terminal, where $CHAN_WINDOW_ID is unset and no window is open).
    if events_tx.send(raw).is_err() {
        return Err(NO_WINDOW_CONNECTED.into());
    }
    Ok(())
}

/// The refusal both window-command senders give when no window is subscribed
/// to receive the frame.
const NO_WINDOW_CONNECTED: &str =
    "no chan window is connected to receive this; open the workspace in a window, \
     or run from inside a chan terminal so $CHAN_WINDOW_ID targets one";

/// Serialize a window command as the `/ws` frame its target reads. Shared by
/// the live send and by the routed-open path, which parks the same bytes for a
/// window that has not connected yet.
fn serialize_window_command(window_id: &str, command: WindowCommand) -> Result<String, String> {
    let frame = WindowCommandFrame {
        frame_type: "window_command",
        window_id: window_id.to_string(),
        command,
    };
    serde_json::to_string(&frame).map_err(|e| format!("encode window command: {e}"))
}

/// The `survey_sync` frame for `window_id`: every survey open there, oldest
/// first. The `/ws` attach sends it to the attaching socket and the pump to a
/// socket that lagged, so a window that had no socket, or fell behind, when an
/// overlay was pushed or closed learns the surveys the server still waits on
/// there.
pub(crate) fn survey_sync_frame(
    window_id: &str,
    survey_bus: &crate::survey::SurveyBus,
) -> Result<String, String> {
    let surveys = survey_bus
        .open_for_window(window_id)
        .into_iter()
        .map(|(survey, tab_name)| SurveySyncEntry { survey, tab_name })
        .collect();
    serialize_window_command(window_id, WindowCommand::SurveySync { surveys })
}

/// The pending identification ids sent directly to one window's socket.
pub(crate) fn session_identify_sync_frame(
    window_id: &str,
    window_bus: &crate::window_bus::WindowBus,
) -> String {
    serde_json::json!({
        "type": "session_identify_sync",
        "request_ids": window_bus.identifications_for_window(window_id),
    })
    .to_string()
}

/// The `terminal_broadcast` frame for `POST /api/terminals/{session}/broadcast`,
/// the one chan-server route that sends a window command on `events_tx`
/// itself (`POST /api/open` also produces window commands, but it hands
/// the build and the send to `open_path` and `open_graph_link` here). Going
/// through the typed frame keeps it on the `type, window_id` prefix the `/ws`
/// pump scans, so it reaches the owning window's socket and no other.
pub(crate) fn terminal_broadcast_frame(
    window_id: &str,
    session_id: String,
    on: bool,
) -> Result<String, String> {
    serialize_window_command(
        window_id,
        WindowCommand::TerminalBroadcast { session_id, on },
    )
}

/// Send a window command only while `window_id` holds a live `/ws` socket,
/// and refuse otherwise instead of broadcasting into nothing.
///
/// Every fire-and-forget opener (`cs open`, `cs graph`, `cs dashboard`, `cs
/// terminal new`, `cs terminal team new|load`) sends through here and returns
/// "... request queued" to the CLI without awaiting the SPA. A `--pane`/`--side`
/// placement failure surfaces as a transient status in the SPA
/// (`resolveWindowCommandDestination` in store.svelte.ts) but not in the CLI's
/// exit code, since the opener has already returned; making it CLI-visible
/// would take a blocking round-trip like `pane_round_trip`.
fn send_window_command_if_live(
    session_registry: &SessionRegistry,
    window_id: &str,
    command: WindowCommand,
    events_tx: &broadcast::Sender<String>,
) -> Result<(), String> {
    let raw = serialize_window_command(window_id, command)?;
    match session_registry.dispatch_if_live(window_id, || events_tx.send(raw)) {
        None => Err(format!("window {window_id:?} is not connected")),
        Some(Ok(_)) => Ok(()),
        Some(Err(_)) => Err(NO_WINDOW_CONNECTED.into()),
    }
}

/// Resolve an optional requested path to a workspace-relative path plus
/// whether it is a directory. `None` / the workspace root resolve to
/// `(None, _)`, which the SPA treats as "no specific target".
fn resolve_optional_rel(
    workspace: &Workspace,
    requested: Option<&Path>,
) -> Result<Option<(String, bool)>, String> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    let rel = abs_to_workspace_rel(workspace.root(), requested).map_err(|e| e.to_string())?;
    if rel.is_empty() {
        return Ok(None);
    }
    let is_dir = workspace
        .stat(&rel)
        .map(|stat| stat.is_dir)
        .unwrap_or(false);
    Ok(Some((rel, is_dir)))
}

/// Category 1: open the documentation graph in the originating window,
/// optionally focused on a file or directory.
fn open_graph(
    workspace: &Workspace,
    window_id: &str,
    requested: Option<&Path>,
    destination: Option<TabDestination>,
    focus: bool,
    session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
) -> Result<String, String> {
    let resolved = resolve_optional_rel(workspace, requested)?;
    let (path, is_dir) = match &resolved {
        Some((rel, is_dir)) => (Some(rel.clone()), *is_dir),
        None => (None, false),
    };
    send_window_command_if_live(
        session_registry,
        window_id,
        WindowCommand::OpenGraph {
            focus,
            path: path.clone(),
            is_dir,
            destination,
        },
        events_tx,
    )?;
    Ok(match path {
        Some(rel) => format!("graph request queued for {rel}"),
        None => "graph request queued".into(),
    })
}

/// Category 1: open a graph tab from a serialized `chan://graph?...` link.
/// The SPA owns the graph-link parser already, so the control socket forwards
/// the exact link instead of duplicating query decoding server-side.
/// pub(crate): shared with `routes::open` like [`open_path`].
pub(crate) fn open_graph_link(
    window_id: &str,
    link: &str,
    destination: Option<TabDestination>,
    focus: bool,
    session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
) -> Result<String, String> {
    send_window_command_if_live(
        session_registry,
        window_id,
        WindowCommand::OpenGraphLink {
            focus,
            link: link.to_string(),
            destination,
        },
        events_tx,
    )?;
    Ok("graph link request queued".into())
}

/// The tab options of a `cs terminal new` request, shared by the workspace and
/// standalone open paths: the tab's name and group, the already-validated spawn
/// command and environment overrides, and the optional pane and side the tab
/// lands in. The cwd is not here because each path resolves it against a
/// different root.
struct TerminalOpenSpec {
    focus: bool,
    tab_name: Option<String>,
    tab_group: Option<String>,
    command: Option<String>,
    env: BTreeMap<String, String>,
    destination: Option<TabDestination>,
}

/// Category 1: open a new terminal tab in the originating window. A
/// requested file resolves to its parent directory as the cwd.
fn open_term_new(
    workspace: &Workspace,
    window_id: &str,
    requested: Option<&Path>,
    spec: TerminalOpenSpec,
    session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
) -> Result<String, String> {
    let TerminalOpenSpec {
        focus,
        tab_name,
        tab_group,
        command,
        env,
        destination,
    } = spec;
    let cwd = match resolve_optional_rel(workspace, requested)? {
        Some((rel, true)) => Some(rel),
        Some((rel, false)) => {
            let parent = parent_rel(&rel);
            (!parent.is_empty()).then_some(parent)
        }
        None => None,
    };
    send_window_command_if_live(
        session_registry,
        window_id,
        WindowCommand::OpenTermNew {
            focus,
            cwd: cwd.clone(),
            tab_name,
            tab_group,
            spawn_command: command,
            env,
            destination,
        },
        events_tx,
    )?;
    Ok(match cwd {
        Some(rel) => format!("terminal request queued for {rel}"),
        None => "terminal request queued".into(),
    })
}

/// Open a new tab in a standalone terminal window. `cwd`, when present, is the wire path `standalone_term_cwd` resolved under the standalone capability root; without one the tab opens in the spawn's default directory.
fn open_term_new_standalone(
    window_id: &str,
    spec: TerminalOpenSpec,
    cwd: Option<String>,
    session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
) -> Result<String, String> {
    let TerminalOpenSpec {
        focus,
        tab_name,
        tab_group,
        command,
        env,
        destination,
    } = spec;
    send_window_command_if_live(
        session_registry,
        window_id,
        WindowCommand::OpenTermNew {
            focus,
            cwd,
            tab_name,
            tab_group,
            spawn_command: command,
            env,
            destination,
        },
        events_tx,
    )?;
    Ok("terminal request queued".into())
}

/// Resolve a `cs terminal new PATH` argument against the standalone
/// filesystem: the wire form of a real directory under the capability root,
/// which the window's spawn then sends back as `?app=files&cwd=`. A file, a
/// missing path, or anything outside the root is a refusal -- a terminal that
/// silently opened somewhere else would be worse than none.
fn standalone_term_cwd(
    files: &crate::state::StandaloneFilesState,
    requested: &Path,
) -> Result<String, String> {
    if !requested.is_absolute() {
        return Err("control path must be absolute".into());
    }
    let canonical = requested
        .canonicalize()
        .map_err(|e| format!("canonicalize path: {e}"))?;
    let rel = files
        .fs
        .wire_path_from_absolute(&canonical)
        .ok_or_else(|| {
            format!(
                "path is outside this machine's root: {}",
                requested.display()
            )
        })?;
    files
        .fs
        .resolve_directory(&rel)
        .map_err(|e| format!("terminal new {}: {e}", requested.display()))?;
    Ok(rel)
}

/// Category 1: open a Dashboard tab in the originating window.
fn open_dashboard(
    window_id: &str,
    carousel_index: Option<u32>,
    carousel_off: bool,
    destination: Option<TabDestination>,
    focus: bool,
    session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
) -> Result<String, String> {
    send_window_command_if_live(
        session_registry,
        window_id,
        WindowCommand::OpenDashboard {
            focus,
            carousel_index,
            carousel_off,
            destination,
        },
        events_tx,
    )?;
    Ok("dashboard request queued".into())
}

/// Category 1: raise the file-upload UI in the originating window, targeting a
/// directory. `requested` is the CLI-absolutized path; we relativize it and,
/// when it points at a FILE (or doesn't resolve to a directory), target its
/// parent so the upload always lands in a folder. An empty rel (the workspace
/// root) targets the root, mirroring the workspace-root Inspector pill. Reuses
/// the SPA's `fileOps.uploadFilesTo` (no parallel upload path).
fn upload_path(
    workspace: &Workspace,
    window_id: &str,
    requested: &Path,
    events_tx: &broadcast::Sender<String>,
) -> Result<String, String> {
    let rel = match abs_to_workspace_rel(workspace.root(), requested) {
        Ok(rel) => rel,
        Err(WorkspaceRelError::Escape) => {
            return upload_path_standalone(window_id, requested, events_tx)
        }
        Err(error) => return Err(error.to_string()),
    };
    let dir = if rel.is_empty() || workspace.stat(&rel).map(|s| s.is_dir).unwrap_or(false) {
        rel
    } else {
        parent_rel(&rel)
    };
    send_window_command(
        window_id,
        WindowCommand::Upload {
            path: dir.clone(),
            root: TransferRoot::Workspace,
        },
        events_tx,
    )?;
    Ok(if dir.is_empty() {
        "upload request queued for /".into()
    } else {
        format!("upload request queued for {dir}")
    })
}

/// Category 1: raise the download-with-progress UI in the originating window
/// for `requested` (the CLI-absolutized path). We relativize it and resolve
/// `is_dir` via stat so the SPA names the download (a directory downloads as a
/// zip). The workspace root is downloadable (is_dir, like the workspace-root
/// Inspector pill). Reuses the SPA's `fileOps.downloadPathWithProgress`.
fn download_path(
    workspace: &Workspace,
    window_id: &str,
    requested: &Path,
    events_tx: &broadcast::Sender<String>,
) -> Result<String, String> {
    let rel = match abs_to_workspace_rel(workspace.root(), requested) {
        Ok(rel) => rel,
        Err(WorkspaceRelError::Escape) => {
            return download_path_standalone(window_id, requested, events_tx)
        }
        Err(error) => return Err(error.to_string()),
    };
    let is_dir = if rel.is_empty() {
        true
    } else {
        workspace
            .stat(&rel)
            .map_err(|e| format!("stat {rel}: {e}"))?
            .is_dir
    };
    send_window_command(
        window_id,
        WindowCommand::Download {
            path: rel.clone(),
            is_dir,
            root: TransferRoot::Workspace,
        },
        events_tx,
    )?;
    Ok(if rel.is_empty() {
        "download request queued for /".into()
    } else {
        format!("download request queued for {rel}")
    })
}

/// `cs upload` from a standalone-terminal window (no workspace). The CLI
/// absolutized `requested` against the session cwd, so it is the destination
/// the user means; we resolve the target DIRECTORY (the path itself if it is a
/// directory, else its parent) and signal the window. The path is sent with its
/// leading `/` stripped so the SPA's transfer bubble builds a clean
/// `/api/fs/upload` request; the terminal-tenant route re-roots it and
/// pre-flights writability. No workspace wall -- the reach is the shell's uid.
fn upload_path_standalone(
    window_id: &str,
    requested: &Path,
    events_tx: &broadcast::Sender<String>,
) -> Result<String, String> {
    // The CLI absolutizes lexically, so `cs upload .` arrives with a literal
    // trailing `.` component (and `..` inputs keep theirs). The desktop's
    // native-transfer validator refuses any `.` / `..` part, so normalize
    // them away lexically before anything else. Lexically, not via
    // canonicalize: a symlinked destination keeps the name the user typed
    // (the transfer lane follows directory symlinks as any write would), and
    // a not-yet-existing directory still yields a clean path for the
    // transfer route's writability pre-flight to refuse. A trailing `.` or
    // separator says "this is the directory" even when it does not exist yet
    // (`Path::parent` would otherwise quietly aim at its parent).
    let raw = requested.as_os_str().to_string_lossy();
    let names_a_dir = raw.ends_with(['/', '\\'])
        || raw.ends_with("/.")
        || raw.ends_with("\\.")
        || raw.as_ref() == ".";
    let target = chan_workspace::paths::lexical_normalize(requested);
    let dir = if names_a_dir
        || std::fs::metadata(&target)
            .map(|m| m.is_dir())
            .unwrap_or(false)
    {
        target
    } else {
        target.parent().map(Path::to_path_buf).unwrap_or(target)
    };
    send_window_command(
        window_id,
        WindowCommand::Upload {
            path: strip_leading_slash(&dir),
            root: TransferRoot::Filesystem,
        },
        events_tx,
    )?;
    Ok(format!("upload request queued for {}", dir.display()))
}

/// `cs download` from a standalone-terminal window (no workspace). `requested`
/// is the CLI-absolutized source; we stat it for `is_dir` (and to fail fast on
/// a missing path) and signal the window. Same leading-slash-stripped path
/// convention as [`upload_path_standalone`]; the terminal-tenant route does the
/// full readability pre-flight before building any tarball.
fn download_path_standalone(
    window_id: &str,
    requested: &Path,
    events_tx: &broadcast::Sender<String>,
) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(requested)
        .map_err(|e| format!("cannot access {}: {e}", requested.display()))?;
    // Same lexical-`.` hazard as `upload_path_standalone`, with one more
    // reason to stay lexical: the SPA names the saved download after the
    // path's last segment, so resolving a symlink would rename the file the
    // user asked for (`~/latest.log` -> `2026-08-21.log`) and turn `<dir>/.`
    // into a hidden `..tar`; the normalized form keeps the typed name.
    let requested = chan_workspace::paths::lexical_normalize(requested);
    send_window_command(
        window_id,
        WindowCommand::Download {
            path: strip_leading_slash(&requested),
            is_dir: meta.is_dir() || meta.file_type().is_symlink(),
            root: TransferRoot::Filesystem,
        },
        events_tx,
    )?;
    Ok(format!(
        "download request queued for {}",
        requested.display()
    ))
}

/// Drop the leading `/` from an absolute path so the SPA's `/api/fs/{path}`
/// URL stays clean (no `//`); the terminal-tenant route re-roots the value at
/// `/`. See `crate::routes::transfer`.
fn strip_leading_slash(p: &Path) -> String {
    p.to_string_lossy().trim_start_matches('/').to_string()
}

#[derive(Debug)]
struct TermWriteOutcome {
    message: String,
}

/// Convert a terminal write outcome into its typed control response.
///
/// A requested submit is always encoded, so this path never answers
/// `ControlResponse::SubmitRefused`.
fn term_write_response(
    registry: &TerminalRegistry,
    tab_name: Option<&str>,
    tab_group: Option<&str>,
    data: &str,
    submit: Option<SubmitAgent>,
) -> ControlResponse {
    match term_write_outcome(registry, tab_name, tab_group, data, submit) {
        Ok(TermWriteOutcome { message }) => ControlResponse::Ok { message },
        Err(message) => ControlResponse::Error { message },
    }
}

/// Category 2: ENQUEUE logical input onto matching live sessions' write queues.
/// At least one selector is required so a missing filter cannot fan out to
/// every terminal by accident. The bytes are not written to the PTY here:
/// the per-session drainer delivers each queued write when its agent is idle
/// (the serialization the Rich Prompt / poke-chain workflow needs), so
/// compatible submitted writes can be framed together at drain time.
///
/// `submit` is the sender's request, and the agent it names is the chord that
/// gets encoded. Each matched session's own derivation is still computed and
/// compared, but only so the reply can report a disagreement next to the queue
/// position; it never overrides the request. A sender therefore learns that a
/// target looks like something else from the spawn side while still getting
/// the chord it asked for, which is the only way to reach an agent started by
/// hand inside a shell session.
fn term_write_outcome(
    registry: &TerminalRegistry,
    tab_name: Option<&str>,
    tab_group: Option<&str>,
    data: &str,
    submit: Option<SubmitAgent>,
) -> Result<TermWriteOutcome, String> {
    if tab_name.is_none() && tab_group.is_none() {
        return Err("term write needs a tab name and/or group selector".into());
    }
    let outcome = registry.enqueue_write_matching(tab_name, tab_group, data, submit);
    if outcome.queued == 0 {
        return if outcome.oversized > 0 {
            Err(format!(
                "terminal write payload too large (max {MAX_TERMINAL_WRITE_BYTES} bytes); \
                 write the content to a file and send its path"
            ))
        } else if outcome.full > 0 {
            Err(format!(
                "matched session(s) at the {WRITE_QUEUE_CAP_MSG}-entry queue cap; nothing queued"
            ))
        } else {
            Err("no live terminal session matched".into())
        };
    }
    let mut message = match outcome.position {
        Some(position) => format!("queued at position {position}"),
        None => format!("queued to {} terminal session(s)", outcome.queued),
    };
    if outcome.full > 0 {
        message.push_str(&format!("; {} at queue cap (dropped)", outcome.full));
    }
    if let Some(requested) = submit {
        // Registry map order is arbitrary; sort so a fan-out reply reads the
        // same way every time.
        let mut diverged = outcome.diverged;
        diverged.sort_by(|a, b| a.tab.cmp(&b.tab));
        for d in diverged {
            match d.derived {
                Some(derived) => message.push_str(&format!(
                    "; {} was spawned as {}: the {} chord was applied as requested",
                    d.tab,
                    derived.name(),
                    requested.name(),
                )),
                None => message.push_str(&format!(
                    "; {} derives no agent: the {} chord was applied as requested",
                    d.tab,
                    requested.name(),
                )),
            }
        }
    }
    Ok(TermWriteOutcome { message })
}

#[cfg(all(test, unix))]
fn term_write(
    registry: &TerminalRegistry,
    tab_name: Option<&str>,
    tab_group: Option<&str>,
    data: &str,
    submit: Option<SubmitAgent>,
) -> Result<String, String> {
    term_write_outcome(registry, tab_name, tab_group, data, submit).map(|outcome| outcome.message)
}

/// The queue cap, surfaced in the "queue full" message. Kept in sync with
/// `terminal_sessions::WRITE_QUEUE_CAP` (private there); a literal here
/// avoids widening that module's surface just for an error string.
const WRITE_QUEUE_CAP_MSG: usize = 100;

fn terminal_spawn_overrides(
    command: Option<String>,
    env: BTreeMap<String, String>,
    tab_name: Option<&str>,
) -> Result<(Option<String>, BTreeMap<String, String>), String> {
    let command = match command {
        Some(command) => Some(
            crate::routes::normalize_terminal_command(&command)
                .ok_or_else(|| "terminal command is required".to_string())?,
        ),
        None => None,
    };
    crate::routes::validate_terminal_env(&env, tab_name)?;
    Ok((command, env))
}

/// Category 2: restart the matching live PTY sessions, preserving each
/// session's spawn command + env unless this request overrides either. At
/// least one selector is required, mirroring `term_write`. This is the
/// out-of-band server path the Team Work self-restart needs: the bootstrap
/// script runs `cs terminal restart` against its own tab, and the server
/// respawns that session because a shell cannot restart itself.
fn term_restart(
    registry: &TerminalRegistry,
    tab_name: Option<&str>,
    tab_group: Option<&str>,
    command: Option<String>,
    env: BTreeMap<String, String>,
) -> Result<String, String> {
    if tab_name.is_none() && tab_group.is_none() {
        return Err("term restart needs a tab name and/or group selector".into());
    }
    let (command, env) = terminal_spawn_overrides(command, env, tab_name)?;
    let restarted = registry
        .restart_matching(
            tab_name,
            tab_group,
            RestartOverrides {
                command,
                env: (!env.is_empty()).then_some(env),
                ..RestartOverrides::default()
            },
        )
        .map_err(|e| format!("restart failed: {e}"))?;
    if restarted == 0 {
        return Err("no live terminal session matched".into());
    }
    Ok(format!("restarted {restarted} terminal session(s)"))
}

/// Category 2: close live session(s) selected by name and/or group, for
/// `cs terminal close`. The explicit teardown partner to [`term_restart`]:
/// kills the PTY and removes the registry entry so the tab name frees,
/// instead of killing the pid out of band and leaving the entry to linger.
///
/// Success means each closed session's child process was reaped. A child
/// still running after the bound is an error naming its pid, so the caller
/// can end it rather than trust an acknowledgement that only queued the kill.
fn term_close(
    registry: &TerminalRegistry,
    tab_name: Option<&str>,
    tab_group: Option<&str>,
) -> Result<String, String> {
    if tab_name.is_none() && tab_group.is_none() {
        return Err("term close needs a tab name and/or group selector".into());
    }
    let closed = registry.close_matching_and_wait(
        tab_name,
        tab_group,
        crate::terminal_sessions::CLOSE_EXIT_BOUND,
    );
    if closed.is_empty() {
        return Err("no live terminal session matched".into());
    }
    let running: Vec<String> = closed
        .iter()
        .filter(|session| !session.ended)
        .map(|session| {
            let name = session.name.as_deref().unwrap_or("<unnamed>");
            match session.pid {
                Some(pid) => format!("{name} (pid {pid})"),
                None => format!("{name} (pid unknown)"),
            }
        })
        .collect();
    if running.is_empty() {
        return Ok(format!("closed {} terminal session(s)", closed.len()));
    }
    Err(format!(
        "closed {} terminal session(s), but {} process(es) still running after {}s: {}; \
         end each with `kill -KILL <pid>`",
        closed.len(),
        running.len(),
        crate::terminal_sessions::CLOSE_EXIT_BOUND.as_secs(),
        running.join(", ")
    ))
}

/// Category 2: dump the full replay ring of the single live session whose
/// tab name is `tab_name`, for `cs terminal scrollback`. Requires exactly
/// one match: zero is "no session", more than one is ambiguous (scrollback
/// reads one terminal's history, so there is no group fan-out). The bytes
/// are the raw PTY stream (the same a WS attach replays), UTF-8 decoded
/// lossily for the text transport.
fn term_scrollback(registry: &TerminalRegistry, tab_name: &str) -> Result<String, String> {
    let tab_name = tab_name.trim();
    if tab_name.is_empty() {
        return Err("scrollback needs a tab name".into());
    }
    let mut matches = registry.scrollback_matching(tab_name);
    match matches.len() {
        0 => Err("no live terminal session matched".into()),
        1 => {
            let (_id, bytes) = matches.pop().expect("one match");
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        }
        n => Err(format!(
            "{n} live sessions match tab name {tab_name:?}; scrollback needs a single match"
        )),
    }
}

/// Category 2: list live terminal sessions as JSON, grouped by group.
fn term_list(registry: &TerminalRegistry, windows: &[WindowRecord]) -> Result<String, String> {
    use std::collections::{BTreeMap, HashMap};

    // Index the library window set so each session can name its owning window's
    // kind + liveness without a second registry walk.
    let by_id: HashMap<&str, &WindowRecord> =
        windows.iter().map(|w| (w.window_id.as_str(), w)).collect();

    let mut groups: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
    for summary in registry.session_summaries() {
        // Resolve the session's window: a live row gives kind + alive/offline; a
        // session whose window_id has no row outlived its window (orphaned); a
        // session with no window_id was created outside a browser window (none).
        let (window, window_kind, window_status) = match summary.window_id.as_deref() {
            Some(id) => match by_id.get(id) {
                Some(rec) => {
                    let kind = if rec.control {
                        "control"
                    } else {
                        match rec.kind {
                            crate::WindowKind::Terminal => "standalone-terminal",
                            crate::WindowKind::Workspace => "workspace",
                        }
                    };
                    let status = if rec.connected { "alive" } else { "offline" };
                    (Some(id.to_string()), kind, status)
                }
                None => (Some(id.to_string()), "orphaned", "orphaned"),
            },
            None => (None, "none", "none"),
        };
        let entry = serde_json::json!({
            "name": summary.tab_name,
            "spawn_name": summary.spawn_name,
            // The server-derived submit agent (null for a shell session), so
            // a sender can look up a target's chord instead of guessing it.
            "agent": summary.agent.map(SubmitAgent::name),
            "session_id": summary.session_id,
            "window": window,
            "window_kind": window_kind,
            "window_status": window_status,
            "pane": summary.pane_id,
            "side": summary.side,
            "tab": summary.tab_id,
            "cwd": summary.cwd.map(|p| p.to_string_lossy().into_owned()),
            "queue_depth": summary.queue_depth,
            "program_status": summary.program_status,
        });
        groups.entry(summary.tab_group).or_default().push(entry);
    }
    let payload = serde_json::json!({ "groups": groups });
    serde_json::to_string(&payload).map_err(|e| format!("encode terminal list: {e}"))
}

// pub(crate): `routes::open` (POST /api/open, the command-launcher Open)
// calls this directly so the HTTP path and `cs open` share ONE semantics
// (dir -> browser, text/sniffed-text -> editor, missing -> create + open,
// binary -> browser reveal) instead of a reimplementation. `missing` refuses
// instead of creating a path the workspace cannot stat (the terminal link
// menu's open), with the workspace's own reason.
#[allow(clippy::too_many_arguments)]
pub(crate) fn open_path(
    workspace: &Workspace,
    self_writes: &crate::self_writes::SelfWrites,
    window_id: &str,
    requested: &Path,
    destination: Option<TabDestination>,
    focus: bool,
    missing: chan_library::MissingPath,
    session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
) -> Result<String, String> {
    let rel = abs_to_workspace_rel(workspace.root(), requested).map_err(|e| e.to_string())?;
    if rel.is_empty() {
        send_window_command_if_live(
            session_registry,
            window_id,
            WindowCommand::OpenBrowser {
                focus,
                path: String::new(),
                select: None,
                enter: true,
                destination,
            },
            events_tx,
        )?;
        return Ok("open request queued for /".into());
    }
    let stat = match workspace.stat(&rel) {
        Ok(stat) => Some(stat),
        Err(error) if missing == chan_library::MissingPath::Refuse => {
            return Err(format!("cannot open {rel}: {error}"));
        }
        Err(_) => None,
    };
    let command = if let Some(stat) = stat {
        if stat.is_dir {
            WindowCommand::OpenBrowser {
                focus,
                path: rel.clone(),
                select: None,
                enter: true,
                destination: destination.clone(),
            }
        } else if chan_workspace::fs_ops::is_editable_text(&rel) || workspace.sniff_is_text(&rel) {
            // Content-aware text gate -- the same judgment the editor's read
            // route applies (the extension fast-path OR an 8 KiB content
            // sniff), so `cs open` and the editor never disagree about what is
            // openable text. An extensionless / odd-suffix text file opens;
            // a binary file (image, archive, ...) is revealed in the browser.
            WindowCommand::OpenFile {
                focus,
                path: rel.clone(),
                destination: destination.clone(),
            }
        } else {
            WindowCommand::OpenBrowser {
                focus,
                path: parent_rel(&rel),
                select: Some(rel.clone()),
                enter: false,
                destination: destination.clone(),
            }
        }
    } else {
        // Nonexistent path: create it empty and open it, for ANY name (not
        // just `.md`). `write_text`'s own editable-text gate bounds what may
        // be created -- a known-text name (.txt/.py/.log/...) succeeds, a
        // binary-class name is refused there. Note the write before it lands
        // so the watcher can forward its Created event with this window as
        // the writer (see files.rs::api_write_file).
        self_writes.note_from(&rel, Some(window_id));
        workspace
            .write_text(&rel, "")
            .map_err(|e| format!("create {rel}: {e}"))?;
        WindowCommand::OpenFile {
            focus,
            path: rel.clone(),
            destination: destination.clone(),
        }
    };

    send_window_command_if_live(session_registry, window_id, command, events_tx)?;
    Ok(format!("open request queued for {rel}"))
}

/// Where `cs open PATH` lands on the standalone filesystem surface. Separated
/// from the send so the decision tree is testable against a real directory
/// without a live window.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StandaloneOpenTarget {
    /// The capability root: the browser, opened at `/`.
    Root,
    /// A directory: the browser, entered.
    Browser(String),
    /// Text: the editor. Includes a name that did not exist and was created.
    Editor(String),
    /// Anything else (an image, an archive): revealed in its parent directory
    /// rather than opened, the same judgment a workspace makes.
    Reveal { dir: String, select: String },
}

/// Resolve `requested` against the standalone capability root and decide what
/// to open, creating an empty file for a name that does not exist yet (what a
/// workspace does, bounded by the same editable-text gate) unless `missing`
/// refuses it.
///
/// The path arrives absolute (the CLI absolutizes against the caller's cwd).
/// Canonicalizing what exists means a path reached through a symlink or `..`
/// lands where the filesystem really is; a path the capability cannot express
/// -- outside the root, or non-UTF-8 -- is a refusal rather than a silent
/// fallback, because the window would otherwise open something other than what
/// the user named.
pub(crate) fn standalone_open_target(
    fs: &chan_workspace::MiniWorkspace,
    requested: &Path,
    missing: chan_library::MissingPath,
) -> Result<StandaloneOpenTarget, String> {
    if !requested.is_absolute() {
        return Err("control path must be absolute".into());
    }
    let (canonical, leaf) = if requested.exists() {
        (
            requested
                .canonicalize()
                .map_err(|e| format!("canonicalize path: {e}"))?,
            None,
        )
    } else {
        let parent = requested
            .parent()
            .ok_or_else(|| "path has no parent".to_string())?;
        let name = requested
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "path has no name".to_string())?;
        (
            parent
                .canonicalize()
                .map_err(|e| format!("canonicalize path: {e}"))?,
            Some(name.to_string()),
        )
    };
    let base = fs.wire_path_from_absolute(&canonical).ok_or_else(|| {
        format!(
            "path is outside this machine's root: {}",
            requested.display()
        )
    })?;
    let rel = match leaf {
        None => base,
        Some(name) if base.is_empty() => name,
        Some(name) => format!("{base}/{name}"),
    };
    if rel.is_empty() {
        return Ok(StandaloneOpenTarget::Root);
    }
    match fs.stat(&rel) {
        Ok(stat) if stat.is_dir => Ok(StandaloneOpenTarget::Browser(rel)),
        Ok(_) if chan_workspace::fs_ops::is_editable_text(&rel) || fs.sniff_is_text(&rel) => {
            Ok(StandaloneOpenTarget::Editor(rel))
        }
        Ok(_) => Ok(StandaloneOpenTarget::Reveal {
            dir: parent_rel(&rel),
            select: rel,
        }),
        Err(error) if missing == chan_library::MissingPath::Refuse => {
            Err(format!("cannot open {rel}: {error}"))
        }
        Err(_) => {
            fs.create_file(&rel, "")
                .map_err(|e| format!("create {rel}: {e}"))?;
            Ok(StandaloneOpenTarget::Editor(rel))
        }
    }
}

/// The window command an already-resolved [`StandaloneOpenTarget`] becomes,
/// plus the path to name in the acknowledgement. Split from
/// [`open_path_standalone`] because the escape route from a WORKSPACE window
/// resolves and sends from a different place, and the two must never drift:
/// an escaped `cs open` lands exactly as the same command typed inside a
/// standalone window would.
fn standalone_open_command(
    target: StandaloneOpenTarget,
    destination: Option<TabDestination>,
    focus: bool,
) -> (WindowCommand, String) {
    match target {
        StandaloneOpenTarget::Root => (
            WindowCommand::OpenBrowser {
                focus,
                path: String::new(),
                select: None,
                enter: true,
                destination,
            },
            "/".to_string(),
        ),
        StandaloneOpenTarget::Browser(rel) => (
            WindowCommand::OpenBrowser {
                focus,
                path: rel.clone(),
                select: None,
                enter: true,
                destination,
            },
            rel,
        ),
        StandaloneOpenTarget::Editor(rel) => (
            WindowCommand::OpenFile {
                focus,
                path: rel.clone(),
                destination,
            },
            rel,
        ),
        StandaloneOpenTarget::Reveal { dir, select } => (
            WindowCommand::OpenBrowser {
                focus,
                path: dir,
                select: Some(select.clone()),
                enter: false,
                destination,
            },
            select,
        ),
    }
}

/// [`open_path`] over the standalone filesystem surface: the same decision
/// tree, resolved through the `/`-rooted capability instead of a workspace
/// root, then sent to the calling window.
#[allow(clippy::too_many_arguments)]
pub(crate) fn open_path_standalone(
    files: &crate::state::StandaloneFilesState,
    window_id: &str,
    requested: &Path,
    destination: Option<TabDestination>,
    focus: bool,
    missing: chan_library::MissingPath,
    session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
) -> Result<String, String> {
    let target = standalone_open_target(&files.fs, requested, missing)?;
    let (command, summary) = standalone_open_command(target, destination, focus);
    send_window_command_if_live(session_registry, window_id, command, events_tx)?;
    Ok(format!("open request queued for {summary}"))
}

/// A host-routed open's acknowledgment and destination.
#[derive(Debug)]
pub(crate) struct RoutedOpen {
    pub(crate) message: String,
    pub(crate) window: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum OpenRoutingError {
    #[error("{0}")]
    Refused(String),
    #[error("open task panicked: {0}")]
    ProbeFailed(tokio::task::JoinError),
}

/// Probe on the blocking pool, then route an escaping path through the host.
/// `None` leaves resolution to the workspace opener, including errors other
/// than an escape. A hostless tenant refuses with `chan serve PATH` guidance.
/// `missing` reaches the tenant that resolves the path.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn route_open_if_outside_workspace(
    unserve: &UnserveScope,
    workspace_root: &Path,
    path: &Path,
    caller_window_id: &str,
    focus: bool,
    missing: chan_library::MissingPath,
    session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
) -> Result<Option<RoutedOpen>, OpenRoutingError> {
    let root = workspace_root.to_path_buf();
    let requested = path.to_path_buf();
    let probe = tokio::task::spawn_blocking(move || abs_to_workspace_rel(&root, &requested))
        .await
        .map_err(OpenRoutingError::ProbeFailed)?;
    if probe != Err(WorkspaceRelError::Escape) {
        return Ok(None);
    }
    let host = match unserve {
        UnserveScope::Host(weak) => weak.upgrade(),
        UnserveScope::Standalone { .. } | UnserveScope::Unsupported => None,
    };
    let Some(host) = host else {
        return Err(OpenRoutingError::Refused(escape_guidance(path)));
    };
    match host
        .open_outside_workspace(path, caller_window_id, missing, focus)
        .await
    {
        Ok(ack) => {
            // A browser-origin window without a live page is offered by the
            // page that asked for it: a tab is the browser surface, and only the
            // page knows its own origin (behind a gateway the server does
            // not). Best effort -- the ack already names the window, and the
            // launcher lists it either way.
            if let Some(target) = &ack.open_in_browser {
                let _ = send_window_command_if_live(
                    session_registry,
                    caller_window_id,
                    WindowCommand::OpenWindow {
                        focus,
                        window: ack.window_id.clone(),
                        prefix: target.prefix.clone(),
                        token: target.token.clone(),
                        path: ack.path.clone(),
                    },
                    events_tx,
                );
            }
            Ok(Some(RoutedOpen {
                message: describe_outside_open(&ack),
                window: ack.window_id,
            }))
        }
        Err(chan_library::Error::Config(_)) => {
            Err(OpenRoutingError::Refused(escape_guidance(path)))
        }
        Err(error) => Err(OpenRoutingError::Refused(error.to_string())),
    }
}

/// What `cs` prints for a routed open. It names the window, because the file
/// did NOT land where the command was typed, and says when that window is
/// still opening, because the user is about to look for it.
fn describe_outside_open(ack: &chan_library::OpenOutsideAck) -> String {
    let mut message = format!(
        "open request queued for {} in standalone window {}",
        ack.path, ack.window_id
    );
    if ack.minted {
        message.push_str(" (opening)");
    }
    if let Some(workspace) = &ack.inside_workspace {
        message.push_str(&format!(
            "; that path is in workspace '{workspace}', open a window there for the indexed view"
        ));
    }
    message
}

/// Open `requested` in a standalone window of `host` for the desktop's handoff
/// open-path request: the window the host reuses or mints, the resolution of
/// [`StandaloneFilesResolver::open_frame`], so the path lands as `cs open PATH`
/// typed in that window would. The answer is the line `cs` prints for a routed
/// open; `Err` is the sentence to print instead.
pub(crate) async fn open_path_for_handoff(
    host: &chan_library::WorkspaceHost,
    requested: &Path,
) -> Result<String, String> {
    if !requested.is_absolute() {
        return Err(format!("{} is not an absolute path", requested.display()));
    }
    match host.open_in_standalone_window(requested).await {
        // The standalone surface spells a path from its `/` root without the
        // slash, and the root itself as `/`; a line read outside chan names
        // the absolute path it was given.
        Ok(ack) => Ok(describe_outside_open(&chan_library::OpenOutsideAck {
            path: if ack.path.starts_with('/') {
                ack.path.clone()
            } else {
                format!("/{}", ack.path)
            },
            ..ack
        })),
        Err(chan_library::Error::Config(_)) => Err(format!(
            "cannot open {}: this desktop serves no standalone filesystem",
            requested.display()
        )),
        Err(error) => Err(format!("cannot open {}: {error}", requested.display())),
    }
}

/// The refusal for an escaping path with no surface to route it to.
fn escape_guidance(path: &Path) -> String {
    format!(
        "path escapes workspace root, and this host serves no filesystem to open it in. \
         Run 'chan serve {}' to load it as a workspace window.",
        path.display()
    )
}

/// The tenant's standalone filesystem surface, as chan-library reaches it.
/// Resolving stays HERE, on the tenant that mounted the capability; the host
/// only routes, and never learns what a machine path means.
pub(crate) struct StandaloneFilesResolver(pub(crate) Arc<crate::state::StandaloneFilesState>);

impl chan_library::StandaloneFiles for StandaloneFilesResolver {
    fn open_frame(
        &self,
        window_id: &str,
        requested: &Path,
        missing: chan_library::MissingPath,
        focus: bool,
    ) -> Result<chan_library::StandaloneOpenFrame, String> {
        let target = standalone_open_target(&self.0.fs, requested, missing)?;
        // No destination: the caller's pane and side name geometry in the
        // window the command came FROM, which is not the window this lands in.
        let (command, path) = standalone_open_command(target, None, focus);
        Ok(chan_library::StandaloneOpenFrame {
            frame: serialize_window_command(window_id, command)?,
            path,
        })
    }

    fn term_new_frame(&self, window_id: &str, cwd: &Path) -> Result<String, String> {
        let cwd = standalone_term_cwd(&self.0, cwd)?;
        serialize_window_command(
            window_id,
            WindowCommand::OpenTermNew {
                focus: true,
                cwd: Some(cwd),
                tab_name: None,
                tab_group: None,
                spawn_command: None,
                env: BTreeMap::new(),
                destination: None,
            },
        )
    }
}

/// Why an absolute path could not be expressed relative to a workspace root.
///
/// [`Escape`](Self::Escape) is separated from the rest because it is the one
/// failure that is not a failure: the path is fine, it just belongs to another
/// surface. Workspace Open over HTTP and the control socket routes it there;
/// other resolution failures stay with the workspace opener.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceRelError {
    /// The CLI absolutizes before sending; a relative path is a caller error.
    NotAbsolute,
    /// The path (or its parent, for a name that does not exist yet) is real
    /// and canonical, and sits outside this workspace root.
    Escape,
    /// The path, its parent, or the root itself could not be canonicalized.
    Unresolvable(String),
}

impl std::fmt::Display for WorkspaceRelError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAbsolute => formatter.write_str("control path must be absolute"),
            Self::Escape => formatter.write_str("path escapes workspace root"),
            Self::Unresolvable(message) => formatter.write_str(message),
        }
    }
}

fn abs_to_workspace_rel(root: &Path, requested: &Path) -> Result<String, WorkspaceRelError> {
    if !requested.is_absolute() {
        return Err(WorkspaceRelError::NotAbsolute);
    }
    let root_canon = root.canonicalize().map_err(|e| {
        WorkspaceRelError::Unresolvable(format!("canonicalize workspace root: {e}"))
    })?;
    let existing_or_parent = if requested.exists() {
        requested
    } else {
        requested
            .parent()
            .ok_or_else(|| WorkspaceRelError::Unresolvable("path has no parent".to_string()))?
    };
    let canon = existing_or_parent
        .canonicalize()
        .map_err(|e| WorkspaceRelError::Unresolvable(format!("canonicalize path: {e}")))?;
    if !canon.starts_with(&root_canon) {
        return Err(WorkspaceRelError::Escape);
    }
    let candidate =
        if requested.exists() {
            canon
        } else {
            canon.join(requested.file_name().ok_or_else(|| {
                WorkspaceRelError::Unresolvable("path has no file name".to_string())
            })?)
        };
    let rel = candidate
        .strip_prefix(&root_canon)
        .map_err(|_| WorkspaceRelError::Escape)?;
    Ok(path_to_posix(rel))
}

fn path_to_posix(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn parent_rel(rel: &str) -> String {
    rel.rsplit_once('/')
        .map(|(parent, _)| parent.to_string())
        .unwrap_or_default()
}

#[cfg(all(test, unix))]
#[path = "control_socket_status_tests.rs"]
mod program_status_tests;

#[cfg(all(test, unix))]
#[path = "control_socket_request_status_tests.rs"]
mod request_status_tests;

#[cfg(all(test, unix))]
pub(crate) use tests::{machine_path, standalone_host, standalone_windows, FakeHost};

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    use serde_json::Value;

    #[test]
    fn creator_window_commands_serialize_background_focus_default() {
        let commands = [
            WindowCommand::OpenWindow {
                focus: false,
                window: "w-new".into(),
                prefix: "/terminal".into(),
                token: "token".into(),
                path: "/tmp/a.md".into(),
            },
            WindowCommand::OpenFile {
                focus: false,
                path: "a.md".into(),
                destination: None,
            },
            WindowCommand::OpenBrowser {
                focus: false,
                path: "notes".into(),
                select: None,
                enter: false,
                destination: None,
            },
            WindowCommand::OpenGraph {
                focus: false,
                path: None,
                is_dir: false,
                destination: None,
            },
            WindowCommand::OpenGraphLink {
                focus: false,
                link: "chan://graph".into(),
                destination: None,
            },
            WindowCommand::OpenTermNew {
                focus: false,
                cwd: None,
                tab_name: None,
                tab_group: None,
                spawn_command: None,
                env: BTreeMap::new(),
                destination: None,
            },
            WindowCommand::OpenDashboard {
                focus: false,
                carousel_index: None,
                carousel_off: false,
                destination: None,
            },
            WindowCommand::TeamSpawned {
                focus: false,
                group: "agents".into(),
                members: Vec::new(),
                destination: None,
            },
        ];
        let failures: Vec<_> = commands
            .into_iter()
            .filter_map(|command| {
                let value = serde_json::to_value(command).unwrap();
                (value["focus"] != false)
                    .then(|| format!("{}: focus={}", value["command"], value["focus"]))
            })
            .collect();
        assert!(
            failures.is_empty(),
            "window commands missing background default:\n{}",
            failures.join("\n")
        );
    }

    async fn focused_workspace_frame(
        request: impl FnOnce(&Path) -> ControlRequest,
        expected_command: &str,
    ) {
        let (_cfg, root, cell) = bound_empty_cell();
        std::fs::write(root.path().join("note.md"), "# note\n").expect("note");
        let ctx = test_ctx(cell, ControlTenant::Workspace);
        let _guard = ctx.session_registry.join("w-focus", true, None).guard;
        let mut frames = ctx.events_tx.subscribe();
        let response = handle_request(request(root.path()), &ctx).await;
        assert!(
            matches!(response, ControlResponse::Ok { .. }),
            "{expected_command}: {response:?}"
        );
        let frame: Value = serde_json::from_str(&frames.try_recv().expect("frame")).expect("json");
        assert_eq!(frame["command"], expected_command);
        assert_eq!(frame["focus"], true, "{expected_command}: {frame}");
    }

    #[tokio::test]
    async fn default_workspace_handlers_send_background_frames() {
        let (_cfg, root, cell) = bound_empty_cell();
        let note = root.path().join("note.md");
        std::fs::write(&note, "# note\n").expect("note");
        let ctx = test_ctx(cell, ControlTenant::Workspace);
        let _guard = ctx.session_registry.join("w-default", true, None).guard;
        let mut frames = ctx.events_tx.subscribe();
        let requests = [
            (
                ControlRequest::OpenPath {
                    window_id: "w-default".into(),
                    path: note,
                    focus: false,
                    destination: None,
                },
                "open_file",
            ),
            (
                ControlRequest::OpenGraphLink {
                    window_id: "w-default".into(),
                    link: "chan://graph".into(),
                    focus: false,
                    destination: None,
                },
                "open_graph_link",
            ),
            (
                ControlRequest::OpenGraph {
                    window_id: "w-default".into(),
                    path: None,
                    focus: false,
                    destination: None,
                },
                "open_graph",
            ),
            (
                ControlRequest::OpenDashboard {
                    window_id: "w-default".into(),
                    carousel_index: None,
                    carousel_off: false,
                    focus: false,
                    destination: None,
                },
                "open_dashboard",
            ),
            (
                ControlRequest::OpenTermNew {
                    window_id: "w-default".into(),
                    path: None,
                    focus: false,
                    tab_name: Some("build".into()),
                    tab_group: None,
                    command: None,
                    env: BTreeMap::new(),
                    destination: None,
                },
                "open_term_new",
            ),
        ];
        for (request, expected_command) in requests {
            let response = handle_request(request, &ctx).await;
            assert!(
                matches!(response, ControlResponse::Ok { .. }),
                "{expected_command}: {response:?}"
            );
            let frame: Value =
                serde_json::from_str(&frames.try_recv().expect("frame")).expect("json");
            assert_eq!(frame["command"], expected_command);
            assert_eq!(frame["focus"], false, "{expected_command}: {frame}");
        }
    }

    #[tokio::test]
    async fn focused_file_handler_sends_focused_frame() {
        focused_workspace_frame(
            |root| ControlRequest::OpenPath {
                window_id: "w-focus".into(),
                path: root.join("note.md"),
                focus: true,
                destination: None,
            },
            "open_file",
        )
        .await;
    }

    #[tokio::test]
    async fn focused_graph_link_handler_sends_focused_frame() {
        focused_workspace_frame(
            |_| ControlRequest::OpenGraphLink {
                window_id: "w-focus".into(),
                link: "chan://graph".into(),
                focus: true,
                destination: None,
            },
            "open_graph_link",
        )
        .await;
    }

    #[tokio::test]
    async fn focused_graph_handler_sends_focused_frame() {
        focused_workspace_frame(
            |_| ControlRequest::OpenGraph {
                window_id: "w-focus".into(),
                path: None,
                focus: true,
                destination: None,
            },
            "open_graph",
        )
        .await;
    }

    #[tokio::test]
    async fn focused_dashboard_handler_sends_focused_frame() {
        focused_workspace_frame(
            |_| ControlRequest::OpenDashboard {
                window_id: "w-focus".into(),
                carousel_index: None,
                carousel_off: false,
                focus: true,
                destination: None,
            },
            "open_dashboard",
        )
        .await;
    }

    #[tokio::test]
    async fn focused_terminal_handler_sends_focused_frame() {
        focused_workspace_frame(
            |_| ControlRequest::OpenTermNew {
                window_id: "w-focus".into(),
                path: None,
                focus: true,
                tab_name: Some("build".into()),
                tab_group: None,
                command: None,
                env: BTreeMap::new(),
                destination: None,
            },
            "open_term_new",
        )
        .await;
    }

    #[tokio::test]
    async fn team_handler_forwards_focus_for_new_and_load() {
        for (op, focus) in [
            (TeamOp::New, true),
            (TeamOp::New, false),
            (TeamOp::Load, true),
            (TeamOp::Load, false),
        ] {
            let (_cfg, _root, cell) = bound_cell_with_shell_team("saved-team");
            let (_terminal_root, registry) = empty_registry();
            let ctx = test_ctx(cell, ControlTenant::Workspace);
            ctx.terminal_registry
                .set(Arc::new(registry))
                .expect("terminal registry");
            let _guard = ctx.session_registry.join("w-focus", true, None).guard;
            let mut frames = ctx.events_tx.subscribe();
            let response = handle_request(
                ControlRequest::TerminalTeam {
                    focus,
                    dir: if op == TeamOp::New {
                        "agents"
                    } else {
                        "saved-team"
                    }
                    .into(),
                    op,
                    config_toml: (op == TeamOp::New).then(|| SHELL_TEAM_TOML.into()),
                    brief_content: None,
                    script: false,
                    window_id: Some("w-focus".into()),
                    destination: None,
                    tabs: true,
                },
                &ctx,
            )
            .await;
            assert!(
                matches!(response, ControlResponse::Ok { .. }),
                "team: {response:?}"
            );
            let frame: Value =
                serde_json::from_str(&frames.try_recv().expect("team frame")).expect("json");
            assert_eq!(frame["command"], "team_spawned");
            assert_eq!(frame["focus"], focus, "{op:?}: {frame}");
        }
    }

    fn private_tempdir() -> std::io::Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        Ok(dir)
    }

    #[tokio::test]
    async fn unix_transport_bind_sets_socket_mode_0600() {
        let dir = private_tempdir().unwrap();
        let path = dir.path().join("chan-control-mode.sock");
        let _listener = transport::bind(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[tokio::test]
    async fn unix_transport_pathname_limit_matches_real_binds() {
        use std::os::unix::ffi::OsStrExt;

        let maximum =
            max_socket_pathname_bytes().expect("pathname limit for the shipped Unix target");
        let root = tempfile::Builder::new()
            .prefix("cs-")
            .tempdir_in("/tmp")
            .unwrap();
        for component in ["a", "\u{e9}"] {
            let dir = root.path().join(component);
            std::fs::create_dir(&dir).unwrap();
            let available = maximum
                .checked_sub(dir.as_os_str().as_bytes().len() + 1)
                .expect("temporary path must leave space for padding");
            assert!(available > 0, "the padded filename must not be empty");
            let path = dir.join("s".repeat(available));
            assert_eq!(path.as_os_str().as_bytes().len(), maximum);
            let listener = transport::bind(&path).expect("exact pathname maximum must bind");
            drop(listener);
            std::fs::remove_file(&path).unwrap();
            let too_long = dir.join("s".repeat(available + 1));
            assert_eq!(too_long.as_os_str().as_bytes().len(), maximum + 1);
            let error = match transport::bind(&too_long) {
                Err(error) => error,
                Ok(_) => panic!("maximum plus one unexpectedly bound"),
            };
            assert_eq!(error.to_string(), "path must be shorter than SUN_LEN");
            assert_eq!(
                socket_path_length_hint(&too_long, &error),
                format!(" ({} bytes; maximum {maximum} pathname bytes)", maximum + 1)
            );
        }
    }

    #[tokio::test]
    async fn failed_stable_bind_keeps_the_lock_inode_and_releases_ownership() {
        use std::os::unix::fs::MetadataExt;

        let dir = private_tempdir().unwrap();
        let path = dir.path().join("s".repeat(120));
        let lock_path = path.with_extension("lock");
        let before = take_stable_lock(&path).expect("initial lock");
        let inode = before.metadata().unwrap().ino();
        drop(before);
        let error = start_stable(
            path.clone(),
            test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace),
        )
        .expect_err("overlong path cannot bind");
        assert_eq!(error.to_string(), "path must be shorter than SUN_LEN");
        assert_eq!(
            std::fs::metadata(&lock_path)
                .expect("lock file stays")
                .ino(),
            inode
        );
        let next = take_stable_lock(&path).expect("failed bind released its flock");
        assert_eq!(next.metadata().unwrap().ino(), inode);
        let owned = start_stable(
            path.clone(),
            test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace),
        )
        .expect_err("the retained inode is still the ownership lock");
        assert_eq!(owned.kind(), std::io::ErrorKind::AddrInUse);
        assert!(
            socket_path_length_hint(&path, &owned).is_empty(),
            "a lock refusal is not a length refusal"
        );
    }

    #[tokio::test]
    async fn short_invalid_socket_path_has_no_length_hint() {
        let dir = private_tempdir().unwrap();
        let path = dir.path().join("bad\0name");
        let error = match transport::bind(&path) {
            Err(error) => error,
            Ok(_) => panic!("a path with an interior NUL bound"),
        };
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(path.as_os_str().as_encoded_bytes().len() < max_socket_pathname_bytes().unwrap());
        assert!(socket_path_length_hint(&path, &error).is_empty());
    }

    #[tokio::test]
    async fn control_bind_refuses_a_directory_other_users_can_write() {
        let dir = private_tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let path = dir.path().join("chan-control-untrusted.sock");
        let result = start(
            path,
            test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace),
        );
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("bind accepted a world-writable directory"),
        };
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error
            .to_string()
            .contains(&dir.path().display().to_string()));
    }

    #[tokio::test]
    async fn control_bind_refuses_a_directory_another_user_owns() {
        use std::os::unix::fs::MetadataExt;

        let dir = Path::new("/tmp");
        assert_ne!(
            std::fs::symlink_metadata(dir).unwrap().uid(),
            rustix::process::geteuid().as_raw(),
            "this test requires a /tmp owned by another user"
        );
        let path = tempfile::NamedTempFile::new_in(dir)
            .unwrap()
            .into_temp_path();
        let result = start(
            path.to_path_buf(),
            test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace),
        );
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("bind accepted a foreign-owned directory"),
        };
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("/tmp"));
    }

    #[test]
    fn looks_like_html_matches_documents_not_fragments() {
        assert!(looks_like_html(b"<!DOCTYPE html><html></html>"));
        assert!(looks_like_html(b"<html lang=\"en\">"));
        assert!(looks_like_html(b"  \n\t<HTML>"));
        // A UTF-8 BOM before the doctype is skipped.
        assert!(looks_like_html(b"\xEF\xBB\xBF<!doctype html>"));
        // A bare fragment stays plain text (the user forces it with --html).
        assert!(!looks_like_html(b"<p>hi</p>"));
        assert!(!looks_like_html(b"plain text"));
        assert!(!looks_like_html(b""));
    }

    #[test]
    fn detect_clipboard_mime_orders_image_html_text() {
        assert_eq!(
            detect_clipboard_mime(b"\x89PNG\r\n\x1a\n..."),
            Some("image/png")
        );
        assert_eq!(
            detect_clipboard_mime(b"<!doctype html><html>"),
            Some("text/html")
        );
        assert_eq!(
            detect_clipboard_mime(b"just some words"),
            Some("text/plain;charset=utf-8")
        );
        // Non-text, non-image bytes (a NUL) type as nothing: force with --mime.
        assert_eq!(detect_clipboard_mime(&[0x00, 0x01, 0x02]), None);
    }

    #[tokio::test]
    async fn clipboard_copy_rejects_oversized_payload() {
        // A payload one byte past the cap is refused before the round-trip, so
        // an over-cap `cs copy` never fans out to the `/ws` subscribers.
        let (events_tx, _rx) = broadcast::channel(1);
        let window_bus = Arc::new(crate::window_bus::WindowBus::new());
        let oversized =
            base64::engine::general_purpose::STANDARD.encode(vec![0u8; MAX_CLIPBOARD_BYTES + 1]);
        let resp =
            handle_clipboard_copy("w".into(), oversized, None, &events_tx, &window_bus).await;
        match resp {
            ControlResponse::Error { message } => {
                assert!(
                    message.contains("too large"),
                    "unexpected message: {message}"
                )
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn clipboard_copy_rejects_non_utf8_forced_text() {
        // A forced `--mime text/plain` on binary bytes is refused rather than
        // lossy-decoded to U+FFFD on the clipboard while reporting success.
        let (events_tx, _rx) = broadcast::channel(1);
        let window_bus = Arc::new(crate::window_bus::WindowBus::new());
        let data_b64 = base64::engine::general_purpose::STANDARD.encode([0xff, 0xfe, 0xfd]);
        let resp = handle_clipboard_copy(
            "w".into(),
            data_b64,
            Some("text/plain".into()),
            &events_tx,
            &window_bus,
        )
        .await;
        match resp {
            ControlResponse::Error { message } => {
                assert!(message.contains("not valid UTF-8"), "unexpected: {message}")
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn clipboard_round_trip_elapses_to_the_typed_timeout() {
        // No SPA ever replies: the paused clock auto-advances past the 30s
        // reply window and the round-trip answers the typed Timeout (the CLI
        // maps it to exit 124), naming both stall causes - not the generic
        // Error a disconnected window would get.
        let (events_tx, _rx) = broadcast::channel(4);
        let window_bus = Arc::new(crate::window_bus::WindowBus::new());
        let resp =
            handle_clipboard_paste("w-1".into(), PastePrefer::Auto, &events_tx, &window_bus).await;
        match resp {
            ControlResponse::Timeout { message } => {
                assert!(message.contains("within 30s"), "unexpected: {message}");
                assert!(
                    message.contains("native clipboard backend"),
                    "unexpected: {message}"
                );
                assert!(
                    message.contains("clipboard permission may be stalled"),
                    "unexpected: {message}"
                );
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn clipboard_paste_passes_the_windows_error_through() {
        // The SPA answered `{ error }` (a real denial, e.g. the user clicked
        // Cancel on the paste card): the message rides through verbatim as an
        // Error, NOT a Timeout - the CLI exits 1 with the window's own words.
        let (events_tx, mut events_rx) = broadcast::channel(4);
        let window_bus = Arc::new(crate::window_bus::WindowBus::new());
        let bus = Arc::clone(&window_bus);
        let round_trip = tokio::spawn(async move {
            handle_clipboard_paste("w-1".into(), PastePrefer::Auto, &events_tx, &bus).await
        });
        let raw = events_rx.recv().await.expect("frame on /ws broadcast");
        let frame: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(frame["command"], "clipboard_read");
        assert_eq!(frame["window_id"], "w-1");
        let id = frame["request_id"]
            .as_str()
            .expect("request_id")
            .to_string();
        assert!(window_bus.complete(
            &id,
            serde_json::json!({ "error": "paste cancelled in the window" })
        ));
        match round_trip.await.unwrap() {
            ControlResponse::Error { message } => {
                assert_eq!(message, "paste cancelled in the window")
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn window_command_frame_serializes_with_the_prefix_the_ws_pump_scans() {
        // The `/ws` pump (`routes::ws::window_command_target`) reads the target
        // window off the fixed `{"type":"window_command","window_id":"<id>",`
        // prefix to avoid re-parsing a multi-MB clipboard payload per socket. A
        // field reorder/rename here would silently defeat that targeting, so
        // pin the serialized prefix.
        let frame = WindowCommandFrame {
            frame_type: "window_command",
            window_id: "workspace-aa-0".to_string(),
            command: WindowCommand::ClipboardWrite {
                request_id: "r1".into(),
                mime: "image/png".into(),
                data_b64: "AAAA".into(),
            },
        };
        let s = serde_json::to_string(&frame).unwrap();
        assert!(
            s.starts_with(r#"{"type":"window_command","window_id":"workspace-aa-0","#),
            "frame prefix drifted: {s}"
        );
    }

    #[test]
    fn export_job_frame_pins_the_frozen_contract() {
        // Contract B: `command: "export-job"` (hyphenated, via the explicit
        // serde rename) with payload keys `id` / `path` / `format` / `out`.
        // The SPA's window-command listener matches these exact strings.
        let frame = WindowCommandFrame {
            frame_type: "window_command",
            window_id: "w-1".to_string(),
            command: WindowCommand::ExportJob {
                id: "win-r1".into(),
                path: "notes/doc.md".into(),
                format: "pdf".into(),
                out: "notes/doc.pdf".into(),
                guarded_upload: true,
            },
        };
        let v = serde_json::to_value(&frame).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "type": "window_command",
                "window_id": "w-1",
                "command": "export-job",
                "id": "win-r1",
                "path": "notes/doc.md",
                "format": "pdf",
                "out": "notes/doc.pdf",
                "guarded_upload": true,
            })
        );
    }

    #[test]
    fn default_export_out_swaps_the_extension_in_place() {
        assert_eq!(default_export_out("notes/doc.md", "pdf"), "notes/doc.pdf");
        assert_eq!(default_export_out("doc", "pdf"), "doc.pdf");
        // Only the last extension swaps; the directory part is untouched.
        assert_eq!(default_export_out("a/b.tar.gz", "pdf"), "a/b.tar.pdf");
    }

    #[test]
    fn resolve_export_window_picks_the_latest_live_participant() {
        let registry = SessionRegistry::new();
        assert_eq!(
            resolve_export_window(&registry, None).unwrap_err(),
            EXPORT_NO_RENDERER
        );

        let registry = Arc::new(SessionRegistry::new());
        let _a = registry.join("w-a", true, None).guard;
        let b = registry.join("w-b", true, None).guard;
        assert_eq!(resolve_export_window(&registry, None).unwrap(), "w-b");

        // w-b's socket drops: it leaves Live (grace clock) and the latest
        // remaining LIVE participant wins.
        drop(b);
        assert_eq!(resolve_export_window(&registry, None).unwrap(), "w-a");
    }

    #[test]
    fn export_uses_the_callers_live_window_before_a_later_joiner() {
        let registry = Arc::new(SessionRegistry::new());
        let _first = registry.join("w-first", true, None).guard;
        let _later = registry.join("w-later", true, None).guard;
        assert_eq!(
            resolve_export_window(&registry, Some("w-first")).unwrap(),
            "w-first"
        );
    }

    #[tokio::test]
    async fn export_with_no_live_window_answers_the_no_renderer_error() {
        let (events_tx, _rx) = broadcast::channel(1);
        let window_bus = Arc::new(crate::window_bus::WindowBus::new());
        let registry = Arc::new(SessionRegistry::new());
        let resp = handle_export(
            "notes/doc.md".into(),
            "pdf".into(),
            None,
            None,
            &registry,
            &events_tx,
            &window_bus,
        )
        .await;
        match resp {
            ControlResponse::Error { message } => assert_eq!(message, EXPORT_NO_RENDERER),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn export_falls_back_from_a_gone_caller_and_names_the_renderer() {
        let (events_tx, mut events_rx) = broadcast::channel(4);
        let window_bus = Arc::new(crate::window_bus::WindowBus::new());
        let registry = Arc::new(SessionRegistry::new());
        let gone = registry.join("w-gone", true, None).guard;
        drop(gone);
        let _live = registry.join("w-fallback", true, None).guard;
        let bus = Arc::clone(&window_bus);
        let registry_for_job = Arc::clone(&registry);
        let job = tokio::spawn(async move {
            handle_export(
                "notes/doc.md".into(),
                "pdf".into(),
                None,
                Some("w-gone".into()),
                &registry_for_job,
                &events_tx,
                &bus,
            )
            .await
        });
        let frame: Value =
            serde_json::from_str(&events_rx.recv().await.expect("fallback export frame")).unwrap();
        assert_eq!(frame["window_id"], "w-fallback");
        assert!(window_bus.complete(
            frame["id"].as_str().expect("job id"),
            serde_json::json!({ "ok": true, "out": "notes/doc.pdf" }),
        ));
        let response = serde_json::to_value(job.await.unwrap()).unwrap();
        assert_eq!(response["status"], "export");
        assert_eq!(response["out_path"], "notes/doc.pdf");
        assert_eq!(response["window_id"], "w-fallback");
    }

    #[tokio::test]
    async fn export_round_trip_completes_with_the_renderer_reply() {
        let (events_tx, mut events_rx) = broadcast::channel(4);
        let window_bus = Arc::new(crate::window_bus::WindowBus::new());
        let bus = Arc::clone(&window_bus);
        let (session_registry, _guard) = live_window("w-1");
        let round_trip = tokio::spawn(async move {
            export_round_trip(
                "w-1",
                "notes/doc.md".into(),
                "pdf".into(),
                "notes/doc.pdf".into(),
                &session_registry,
                &events_tx,
                &bus,
            )
            .await
        });
        // The pushed frame carries the bus id under `id` (frozen contract);
        // completing that id unblocks the round-trip with the reply payload.
        let raw = events_rx.recv().await.expect("frame on /ws broadcast");
        let frame: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(frame["command"], "export-job");
        assert_eq!(frame["window_id"], "w-1");
        assert_eq!(frame["path"], "notes/doc.md");
        assert_eq!(frame["out"], "notes/doc.pdf");
        let id = frame["id"].as_str().expect("id key").to_string();
        assert!(window_bus.complete(
            &id,
            serde_json::json!({ "ok": true, "out": "notes/doc.pdf" })
        ));
        match round_trip.await.unwrap() {
            ControlResponse::Export { out_path, .. } => assert_eq!(out_path, "notes/doc.pdf"),
            other => panic!("expected Export, got {other:?}"),
        }
    }

    fn commit_test_pdf(job: &Arc<crate::window_bus::ExportJob>) -> tempfile::TempDir {
        let cfg = private_tempdir().unwrap();
        let root = private_tempdir().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let mut permit = None;
        workspace
            .write_atomic_stream("a.pdf", chan_workspace::AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"%PDF-test")?;
                permit = Some(job.begin_commit("a.pdf")?);
                Ok(())
            })
            .unwrap();
        permit.as_mut().unwrap().mark_committed();
        drop(permit);
        assert_eq!(
            std::fs::read(root.path().join("a.pdf")).unwrap(),
            b"%PDF-test"
        );
        root
    }

    #[tokio::test]
    async fn committed_export_answers_success_after_a_failing_renderer_reply() {
        let (events_tx, mut events) = broadcast::channel(4);
        let bus = Arc::new(crate::window_bus::WindowBus::new());
        let (registry, _guard) = live_window("w-committed");
        let task = tokio::spawn({
            let bus = Arc::clone(&bus);
            async move {
                export_round_trip(
                    "w-committed",
                    "a.md".into(),
                    "pdf".into(),
                    "a.pdf".into(),
                    &registry,
                    &events_tx,
                    &bus,
                )
                .await
            }
        });
        let frame = recv_command(&mut events, "export-job").await;
        let id = frame["id"].as_str().unwrap();
        let _root = commit_test_pdf(&bus.export_job(id).unwrap());
        assert!(bus.complete(
            id,
            serde_json::json!({ "ok": false, "error": "upload retry refused" })
        ));
        assert!(matches!(
            task.await.unwrap(),
            ControlResponse::Export { out_path, window_id: Some(window_id) }
                if out_path == "a.pdf" && window_id == "w-committed"
        ));
        assert!(bus.export_job(id).is_none(), "reply must retire the job");
        assert!(
            events.try_recv().is_err(),
            "reply must not send another window command"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn committed_export_answers_success_at_the_quiet_bound() {
        let (events_tx, mut events) = broadcast::channel(4);
        let bus = Arc::new(crate::window_bus::WindowBus::new());
        let (registry, _guard) = live_window("w-committed");
        let task = tokio::spawn({
            let bus = Arc::clone(&bus);
            async move {
                export_round_trip(
                    "w-committed",
                    "a.md".into(),
                    "pdf".into(),
                    "a.pdf".into(),
                    &registry,
                    &events_tx,
                    &bus,
                )
                .await
            }
        });
        let frame = recv_command(&mut events, "export-job").await;
        let id = frame["id"].as_str().unwrap();
        let _root = commit_test_pdf(&bus.export_job(id).unwrap());
        tokio::time::advance(crate::window_bus::EXPORT_QUIET_TIMEOUT).await;
        assert!(matches!(
            task.await.unwrap(),
            ControlResponse::Export { out_path, window_id: Some(window_id) }
                if out_path == "a.pdf" && window_id == "w-committed"
        ));
        assert!(bus.export_job(id).is_none(), "bound must retire the job");
        assert_eq!(recv_command(&mut events, "export-stop").await["id"], id);
        assert!(events.try_recv().is_err(), "bound sends one stop");
    }

    #[tokio::test]
    async fn committed_export_answers_success_after_caller_eof() {
        let (events_tx, mut events) = broadcast::channel(4);
        let bus = Arc::new(crate::window_bus::WindowBus::new());
        let (registry, _guard) = live_window("w-committed");
        let (eof_tx, eof_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn({
            let bus = Arc::clone(&bus);
            async move {
                let mut eof = Box::pin(async move {
                    let _ = eof_rx.await;
                });
                export_round_trip_until_client_eof(
                    "w-committed",
                    "a.md".into(),
                    "pdf".into(),
                    "a.pdf".into(),
                    ExportRuntime {
                        session_registry: &registry,
                        events_tx: &events_tx,
                        window_bus: &bus,
                    },
                    &mut eof,
                )
                .await
            }
        });
        let frame = recv_command(&mut events, "export-job").await;
        let id = frame["id"].as_str().unwrap();
        let _root = commit_test_pdf(&bus.export_job(id).unwrap());
        eof_tx.send(()).unwrap();
        assert!(matches!(
            task.await.unwrap(),
            ControlResponse::Export { out_path, window_id: Some(window_id) }
                if out_path == "a.pdf" && window_id == "w-committed"
        ));
        assert!(bus.export_job(id).is_none(), "EOF must retire the job");
        assert_eq!(recv_command(&mut events, "export-stop").await["id"], id);
        assert!(events.try_recv().is_err(), "EOF sends one stop");
    }

    #[tokio::test]
    async fn a_failed_commit_answers_at_once_and_stops_the_export() {
        let (events_tx, mut events) = broadcast::channel(4);
        let bus = Arc::new(crate::window_bus::WindowBus::new());
        let (registry, _guard) = live_window("w-failed");
        let mut task = tokio::spawn({
            let bus = Arc::clone(&bus);
            async move {
                export_round_trip(
                    "w-failed",
                    "a.md".into(),
                    "pdf".into(),
                    "a.pdf".into(),
                    &registry,
                    &events_tx,
                    &bus,
                )
                .await
            }
        });
        let frame = recv_command(&mut events, "export-job").await;
        let id = frame["id"].as_str().unwrap();
        let job = bus.export_job(id).unwrap();
        let cfg = private_tempdir().unwrap();
        let root = private_tempdir().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let mut permit = None;
        let result = workspace.write_atomic_stream(
            "a.pdf",
            chan_workspace::AtomicWriteKind::Bytes,
            |sink| {
                sink.write_chunk(b"%PDF-test")?;
                permit = Some(job.begin_commit("a.pdf")?);
                Err(chan_workspace::ChanError::Io(
                    "injected commit failure".into(),
                ))
            },
        );
        assert!(result.is_err(), "upload must keep its write error");
        permit
            .as_mut()
            .unwrap()
            .mark_failed(result.unwrap_err().to_string());
        drop(permit);
        let started = std::time::Instant::now();
        let response = tokio::time::timeout(std::time::Duration::from_secs(2), &mut task).await;
        eprintln!(
            "failed_commit_response_elapsed_ms={}",
            started.elapsed().as_millis()
        );
        assert!(response.is_ok(), "failed commit kept export parked");
        match response.unwrap().unwrap() {
            ControlResponse::Error { message } => {
                assert!(message.contains("injected commit failure"), "{message}");
                assert!(
                    message.contains("a.pdf") && message.contains("may hold the file"),
                    "{message}"
                );
            }
            other => panic!("expected failed export error, got {other:?}"),
        }
        assert!(
            job.begin_commit("a.pdf").is_err(),
            "second commit must be refused"
        );
        assert!(bus.export_job(id).is_none(), "failed export must retire");
        assert_eq!(recv_command(&mut events, "export-stop").await["id"], id);
        assert!(events.try_recv().is_err(), "failed export sends one stop");
    }

    #[tokio::test(start_paused = true)]
    async fn export_without_a_renderer_reply_has_a_typed_bound_naming_the_window() {
        let (events_tx, mut events_rx) = broadcast::channel(4);
        let window_bus = Arc::new(crate::window_bus::WindowBus::new());
        let (session_registry, _guard) = live_window("w-stalled");
        let response = export_round_trip(
            "w-stalled",
            "notes/doc.md".into(),
            "pdf".into(),
            "notes/doc.pdf".into(),
            &session_registry,
            &events_tx,
            &window_bus,
        )
        .await;
        match response {
            ControlResponse::Timeout { message } => {
                assert!(message.contains("w-stalled"), "{message}");
                assert!(message.contains("90s"), "{message}");
            }
            other => panic!("expected typed Timeout, got {other:?}"),
        }
        let frame: Value = serde_json::from_str(&events_rx.try_recv().expect("export frame"))
            .expect("export frame JSON");
        assert_eq!(frame["command"], "export-job");
        assert!(!window_bus.complete(
            frame["id"].as_str().expect("job id"),
            serde_json::json!({ "ok": true, "out": "notes/doc.pdf" }),
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn export_refuses_a_window_whose_last_socket_closed_before_dispatch() {
        let (events_tx, mut events_rx) = broadcast::channel(4);
        let window_bus = Arc::new(crate::window_bus::WindowBus::new());
        let (session_registry, guard) = live_window("w-gone");
        drop(guard);
        let response = export_round_trip(
            "w-gone",
            "notes/doc.md".into(),
            "pdf".into(),
            "notes/doc.pdf".into(),
            &session_registry,
            &events_tx,
            &window_bus,
        )
        .await;
        match response {
            ControlResponse::Error { message } => {
                assert!(message.contains("w-gone"), "{message}");
                assert!(message.contains("not connected"), "{message}");
            }
            other => panic!("expected immediate refusal, got {other:?}"),
        }
        assert!(events_rx.try_recv().is_err(), "no frame should be sent");
    }

    #[tokio::test(start_paused = true)]
    async fn export_page_progress_resets_the_quiet_bound() {
        let (events_tx, mut events) = broadcast::channel(8);
        let bus = Arc::new(crate::window_bus::WindowBus::new());
        let (registry, _guard) = live_window("w-progress");
        let task = tokio::spawn({
            let bus = Arc::clone(&bus);
            async move {
                export_round_trip(
                    "w-progress",
                    "a.md".into(),
                    "pdf".into(),
                    "a.pdf".into(),
                    &registry,
                    &events_tx,
                    &bus,
                )
                .await
            }
        });
        let frame = recv_command(&mut events, "export-job").await;
        let id = frame["id"].as_str().unwrap();
        tokio::time::advance(std::time::Duration::from_secs(80)).await;
        assert!(bus.page_finished(id, 1));
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_secs(80)).await;
        assert!(
            !task.is_finished(),
            "completed page did not reset the quiet bound"
        );
        assert!(bus.page_finished(id, 2));
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_secs(91)).await;
        assert!(
            matches!(task.await.unwrap(), ControlResponse::Timeout { message } if message.contains("90s quiet"))
        );
        assert!(!bus.page_finished(id, 3));
    }

    #[tokio::test(start_paused = true)]
    async fn export_absolute_bound_wins_even_with_page_progress() {
        let (events_tx, mut events) = broadcast::channel(8);
        let bus = Arc::new(crate::window_bus::WindowBus::new());
        let (registry, _guard) = live_window("w-absolute");
        let task = tokio::spawn({
            let bus = Arc::clone(&bus);
            async move {
                export_round_trip(
                    "w-absolute",
                    "a.md".into(),
                    "pdf".into(),
                    "a.pdf".into(),
                    &registry,
                    &events_tx,
                    &bus,
                )
                .await
            }
        });
        let frame = recv_command(&mut events, "export-job").await;
        let id = frame["id"].as_str().unwrap();
        for count in 1..=11 {
            tokio::time::advance(std::time::Duration::from_secs(80)).await;
            assert!(bus.page_finished(id, count));
            tokio::task::yield_now().await;
        }
        tokio::time::advance(std::time::Duration::from_secs(21)).await;
        tokio::task::yield_now().await;
        assert!(
            task.is_finished(),
            "page progress extended the absolute cap past 15m"
        );
        assert!(
            matches!(task.await.unwrap(), ControlResponse::Timeout { message } if message.contains("15m absolute"))
        );
    }

    #[tokio::test]
    async fn a_committed_export_at_the_bound_still_stops_its_window() {
        let (events_tx, mut events) = broadcast::channel(4);
        let (registry, _guard) = live_window("w-committed");
        let bus = Arc::new(crate::window_bus::WindowBus::new());
        let (id, _reply, _progress) = bus.register_export("a.pdf".into());
        let job = bus.export_job(&id).unwrap();
        let mut permit = job.begin_commit("a.pdf").unwrap();
        permit.mark_committed();
        drop(permit);
        let committed = bus.retire_export(&id).await || job.committed();
        let response = finish_export_at_bound(
            "w-committed",
            &id,
            "a.pdf",
            "90s quiet",
            committed,
            job.failure(),
            ExportRuntime {
                session_registry: &registry,
                events_tx: &events_tx,
                window_bus: &bus,
            },
        );
        assert!(
            matches!(response, ControlResponse::Export { out_path, .. } if out_path == "a.pdf")
        );
        let stop = recv_command(&mut events, "export-stop").await;
        assert_eq!(stop["id"], id);
        assert!(!bus.complete(&id, serde_json::json!({ "ok": true, "out": "late.pdf" })));
    }

    #[tokio::test]
    async fn an_export_whose_handler_is_dropped_retires_and_stops_its_window() {
        let (events_tx, mut events) = broadcast::channel(4);
        let (registry, _guard) = live_window("w-dropped");
        let bus = Arc::new(crate::window_bus::WindowBus::new());
        let task_bus = Arc::clone(&bus);
        let task = tokio::spawn(async move {
            export_round_trip(
                "w-dropped",
                "notes/doc.md".into(),
                "pdf".into(),
                "notes/doc.pdf".into(),
                &registry,
                &events_tx,
                &task_bus,
            )
            .await
        });
        let frame = recv_command(&mut events, "export-job").await;
        let id = frame["id"].as_str().expect("export id").to_string();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            bus.export_job(&id).is_none(),
            "a dropped handler left its export job active"
        );
        let stop = recv_command(&mut events, "export-stop").await;
        assert_eq!(stop["id"], id, "a dropped handler sent no export-stop");
        assert!(
            !bus.complete(
                &id,
                serde_json::json!({ "ok": true, "out": "notes/doc.pdf" })
            ),
            "a dropped handler accepted a late reply"
        );
    }

    #[test]
    fn export_reply_maps_failures_to_errors() {
        // The renderer's own message wins when it sent one.
        match export_reply_response(
            &serde_json::json!({ "ok": false, "error": "unknown format: docx" }),
        ) {
            ControlResponse::Error { message } => assert_eq!(message, "unknown format: docx"),
            other => panic!("expected Error, got {other:?}"),
        }
        // Malformed replies (no `ok`, or ok without `out`) are errors, never
        // a silent success: the CLI prints `out_path` verbatim.
        assert!(matches!(
            export_reply_response(&serde_json::json!({})),
            ControlResponse::Error { .. }
        ));
        assert!(matches!(
            export_reply_response(&serde_json::json!({ "ok": true })),
            ControlResponse::Error { .. }
        ));
    }

    /// Fresh ControlSocketCtx around the given workspace cell: empty
    /// terminal-registry cell, fresh buses, fresh presence map.
    pub(super) fn test_ctx(
        workspace_cell: Arc<RwLock<Option<WorkspaceCell>>>,
        tenant: ControlTenant,
    ) -> ControlSocketCtx {
        let (events_tx, _) = broadcast::channel(1);
        ControlSocketCtx {
            library_id: None,
            workspace_cell,
            events_tx,
            self_writes: Arc::new(crate::self_writes::SelfWrites::new()),
            terminal_registry: Arc::new(std::sync::OnceLock::new()),
            survey_bus: Arc::new(crate::survey::SurveyBus::new()),
            window_bus: Arc::new(crate::window_bus::WindowBus::new()),
            session_registry: Arc::new(SessionRegistry::new()),
            client_sessions: Default::default(),
            handover_bus: Arc::new(HandoverBus::new()),
            // No desktop attached in unit tests: lifecycle ops refuse and
            // the title map stays empty.
            desktop: crate::desktop_window_ops::DesktopBridge::default(),
            tenant,
            // Unit tests don't exercise unserve; refuse it explicitly.
            unserve: UnserveScope::Unsupported,
            // No filesystem surface: the tests that need one build it.
            standalone_files: None,
            tunnel_max_live: crate::config::TunnelConfig::default().max_live(),
        }
    }

    /// Drive the generic one-request connection path over an in-memory stream.
    async fn serve_test_connection(stream: tokio::io::DuplexStream, ctx: ControlSocketCtx) {
        let (read, write) = tokio::io::split(stream);
        serve_connection_parts(read, write, ctx).await;
    }

    #[tokio::test]
    async fn host_unserve_bound_is_scoped_to_one_task() {
        let full = HOST_UNSERVE_TIMEOUT;
        let short = std::time::Duration::from_secs(1);
        assert_eq!(host_unserve_bound(), full);
        HOST_UNSERVE_TEST_BOUND
            .scope(short, async {
                assert_eq!(host_unserve_bound(), short);
                assert_eq!(
                    tokio::spawn(async { host_unserve_bound() }).await.unwrap(),
                    full
                );
            })
            .await;
        assert_eq!(host_unserve_bound(), full);
    }

    #[tokio::test]
    async fn unserve_standalone_fires_shutdown_on_matching_root() {
        let dir = private_tempdir().expect("root");
        let (tx, rx) = tokio::sync::watch::channel(false);
        let scope = UnserveScope::Standalone {
            root: dir.path().to_path_buf(),
            shutdown_tx: Arc::new(tx),
            editors: Arc::default(),
        };
        let resp = handle_unserve(
            &scope,
            dir.path(),
            false,
            chan_workspace::UnsavedText::Refuse,
        )
        .await;
        assert!(matches!(resp, ControlResponse::Ok { .. }));
        assert!(*rx.borrow(), "matching root fires the shutdown signal");
    }

    #[tokio::test]
    async fn unserve_standalone_refuses_a_foreign_root() {
        let served = private_tempdir().expect("served");
        let other = private_tempdir().expect("other");
        let (tx, rx) = tokio::sync::watch::channel(false);
        let scope = UnserveScope::Standalone {
            root: served.path().to_path_buf(),
            shutdown_tx: Arc::new(tx),
            editors: Arc::default(),
        };
        let resp = handle_unserve(
            &scope,
            other.path(),
            false,
            chan_workspace::UnsavedText::Refuse,
        )
        .await;
        assert!(matches!(resp, ControlResponse::Error { .. }));
        assert!(!*rx.borrow(), "a foreign root must NOT fire shutdown");
    }

    /// A standalone serve's close holds its editors as a host's close does:
    /// while a document's text has reached neither its file nor its record,
    /// it refuses with the path named, sends no shutdown, and the session
    /// stays live and takes the next edit.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standalone_close_refuses_over_text_in_neither_file_nor_record() {
        use std::os::unix::fs::PermissionsExt;
        let home = private_tempdir().expect("home");
        let root = home.path().join("workspace");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("note.md"), "hello").unwrap();
        let library = chan_workspace::Library::open_at(home.path().join("library.toml")).unwrap();
        library.register_workspace(&root).unwrap();
        let workspace = library.open_workspace(&root).unwrap();
        let mut app = crate::build_app(
            library,
            workspace,
            &chan_library::ServeConfig {
                addr: ([127, 0, 0, 1], 0).into(),
                prefix: "/standalone-close".into(),
                no_token: true,
                idle_timeout: None,
                open_browser: false,
                search_aggression: None,
                settings_disabled: false,
                verbose: false,
            },
            crate::DesktopBridge::default(),
            chan_library::UnserveMode::Standalone,
            None,
        )
        .await
        .expect("workspace tenant starts");
        let state = app.state.clone();
        let workspace = state.try_workspace().unwrap();
        let records = workspace.paths().editor_sessions.join("v1/documents");
        std::fs::create_dir_all(&records).unwrap();
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "note.md", "window-1", None)
            .await
            .unwrap();
        let _frames = doc.take_frames();
        drop(workspace);
        let edit = |at: u64, text: &str| {
            vec![crate::doc_sessions::changes::UpdateJson {
                client_id: "c1".into(),
                changes: serde_json::from_value(serde_json::json!([at, [0, text]])).unwrap(),
            }]
        };
        let mode = |dir: &Path, mode| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(&root, 0o555);
        mode(&records, 0o555);
        let privileged = std::fs::write(root.join("probe"), b"").is_ok()
            || std::fs::write(records.join("probe"), b"").is_ok();
        doc.push(0, None, edit(5, " unkept")).unwrap();
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            handle_unserve(
                &state.unserve,
                &root,
                false,
                chan_workspace::UnsavedText::Refuse,
            ),
        )
        .await
        .expect("the close answered");
        let shut = *state.shutdown_rx.borrow();
        let held = state
            .doc_sessions
            .get("note.md")
            .map(|session| session.http_read_view().content);
        let pushed = doc.push(1, None, edit(12, "!"));
        mode(&root, 0o755);
        mode(&records, 0o755);
        app.tasks.shutdown().await;
        if privileged {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        assert!(
            matches!(&answer, ControlResponse::Error { message }
                if message.contains("unsaved text: note.md")),
            "the standalone close answered {answer:?}"
        );
        assert_eq!(
            (shut, held.as_deref(), pushed.is_ok()),
            (false, Some("hello unkept"), true),
            "(shutdown sent, the held text, the next edit taken)"
        );
    }

    /// A standalone `chan serve`'s forget that discards unsaved text goes
    /// ahead over text in neither its file nor its record: it answers that
    /// it unserves and sends the shutdown. Its hold on the editors is kept
    /// to the process's end, so they stay frozen once the tenant's own
    /// closes have ended.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standalone_forget_that_discards_goes_ahead_and_keeps_the_editors_frozen() {
        use std::os::unix::fs::PermissionsExt;
        let home = private_tempdir().expect("home");
        let root = home.path().join("workspace");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("note.md"), "hello").unwrap();
        let library = chan_workspace::Library::open_at(home.path().join("library.toml")).unwrap();
        library.register_workspace(&root).unwrap();
        let workspace = library.open_workspace(&root).unwrap();
        let mut app = crate::build_app(
            library,
            workspace,
            &chan_library::ServeConfig {
                addr: ([127, 0, 0, 1], 0).into(),
                prefix: "/standalone-discard".into(),
                no_token: true,
                idle_timeout: None,
                open_browser: false,
                search_aggression: None,
                settings_disabled: false,
                verbose: false,
            },
            crate::DesktopBridge::default(),
            chan_library::UnserveMode::Standalone,
            None,
        )
        .await
        .expect("workspace tenant starts");
        let state = app.state.clone();
        let workspace = state.try_workspace().unwrap();
        let records = workspace.paths().editor_sessions.join("v1/documents");
        std::fs::create_dir_all(&records).unwrap();
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "note.md", "window-1", None)
            .await
            .unwrap();
        let _frames = doc.take_frames();
        drop(workspace);
        let mode = |dir: &Path, mode| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(&root, 0o555);
        mode(&records, 0o555);
        let privileged = std::fs::write(root.join("probe"), b"").is_ok()
            || std::fs::write(records.join("probe"), b"").is_ok();
        doc.push(
            0,
            None,
            vec![crate::doc_sessions::changes::UpdateJson {
                client_id: "c1".into(),
                changes: serde_json::from_value(serde_json::json!([5, [0, " unkept"]])).unwrap(),
            }],
        )
        .unwrap();
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            handle_unserve(
                &state.unserve,
                &root,
                true,
                chan_workspace::UnsavedText::Discard,
            ),
        )
        .await
        .expect("the forget answered");
        let shut = *state.shutdown_rx.borrow();
        app.tasks.shutdown().await;
        let frozen = state.doc_sessions.freezes().held();
        mode(&root, 0o755);
        mode(&records, 0o755);
        if privileged {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        assert!(
            matches!(&answer, ControlResponse::Ok { message } if message.starts_with("unserving")),
            "the standalone forget that discards answered {answer:?}"
        );
        assert_eq!(
            (shut, frozen),
            (true, true),
            "(shutdown sent, the editors still frozen once the tenant's closes ended)"
        );
    }

    /// The control socket waits for a host's close or removal at least as
    /// long as the desktop handoff waits for the same request: the tenant
    /// tasks' grace, the teardown's release wait and each hop the host
    /// bounds that may ask the workspace's filesystem, the hold on the
    /// editors and, for a removal, its unregister.
    #[cfg(any(unix, windows))]
    #[test]
    fn the_control_sockets_wait_for_a_host_close_covers_its_hops() {
        for remove in [false, true] {
            let request = crate::handoff::Request::CloseWorkspace {
                protocol: crate::handoff::PROTOCOL_VERSION,
                cli_version: "9.9.9".into(),
                workspace_path: "/srv/notes".into(),
                remove,
                discard_unsaved: false,
            };
            assert!(
                HOST_UNSERVE_TIMEOUT >= request.reply_budget(),
                "the control socket's wait {HOST_UNSERVE_TIMEOUT:?} for a {} is shorter than \
                 the handoff's {:?}",
                if remove { "removal" } else { "close" },
                request.reply_budget()
            );
        }
    }

    #[tokio::test]
    async fn unserve_unsupported_refuses() {
        let dir = private_tempdir().expect("root");
        let resp = handle_unserve(
            &UnserveScope::Unsupported,
            dir.path(),
            false,
            chan_workspace::UnsavedText::Refuse,
        )
        .await;
        assert!(matches!(resp, ControlResponse::Error { .. }));
    }

    /// A host that would end live terminals refuses a close and a removal in
    /// one message. A `chan` of another build may read the refusal by the
    /// token in `error`, so the message is compared whole.
    #[tokio::test]
    async fn a_host_refusal_names_live_terminals_for_a_close_and_a_removal() {
        let host: Arc<dyn chan_library::HostControl> = Arc::new(FakeHost {
            teardown_refusal: Some(2),
            ..FakeHost::new(0)
        });
        let scope = UnserveScope::Host(Arc::downgrade(&host));
        for remove in [false, true] {
            match handle_unserve(
                &scope,
                Path::new("/srv/notes"),
                remove,
                chan_workspace::UnsavedText::Refuse,
            )
            .await
            {
                ControlResponse::Error { message } => assert_eq!(
                    message, r#"{"error":"live_terminals","active_terminals":2}"#,
                    "remove: {remove}"
                ),
                other => panic!("a refused teardown (remove: {remove}) answered {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn identify_classifies_standalone_desktop_and_devserver() {
        async fn kind_of(ctx: &ControlSocketCtx) -> ServeKind {
            match handle_request(ControlRequest::Identify, ctx).await {
                ControlResponse::Ok { message } => {
                    serde_json::from_str::<Identity>(&message)
                        .expect("identity json")
                        .kind
                }
                other => panic!("expected Ok identity, got {other:?}"),
            }
        }
        let cell = Arc::new(RwLock::new(None));

        // Hosted tenant, no desktop window-ops channel => devserver.
        let mut ctx = test_ctx(cell.clone(), ControlTenant::Workspace);
        ctx.library_id = Some("lib-devserver".into());
        assert_eq!(kind_of(&ctx).await, ServeKind::Devserver);
        let ControlResponse::Ok { message } = handle_request(ControlRequest::Identify, &ctx).await
        else {
            panic!("identify did not answer");
        };
        assert_eq!(
            serde_json::from_str::<Identity>(&message)
                .unwrap()
                .library_id
                .as_deref(),
            Some("lib-devserver")
        );

        // A standalone `serve` (its own shutdown scope) => standalone.
        let mut ctx = test_ctx(cell.clone(), ControlTenant::Workspace);
        let (tx, _rx) = tokio::sync::watch::channel(false);
        ctx.unserve = UnserveScope::Standalone {
            root: std::path::PathBuf::from("/tmp/standalone"),
            shutdown_tx: Arc::new(tx),
            editors: Arc::default(),
        };
        assert_eq!(kind_of(&ctx).await, ServeKind::Standalone);

        // A hosted tenant WITH a live desktop window-ops channel => desktop.
        let mut ctx = test_ctx(cell, ControlTenant::Workspace);
        let titles = ctx.desktop.window_titles.clone();
        let (ops_tx, _ops_rx) = tokio::sync::mpsc::channel(1);
        ctx.desktop = crate::desktop_window_ops::DesktopBridge {
            window_ops: Some(ops_tx),
            window_titles: titles,
        };
        assert_eq!(kind_of(&ctx).await, ServeKind::Desktop);
    }

    #[test]
    fn stable_socket_name_is_deterministic_and_tenant_scoped() {
        // Same identity + prefix on every boot => the exact path already baked
        // into open shells' $CHAN_CONTROL_SOCKET; a different tenant prefix
        // gets its own socket.
        assert_eq!(
            stable_socket_name("lib-00ff", "/blog"),
            stable_socket_name("lib-00ff", "/blog")
        );
        assert_ne!(
            stable_socket_name("lib-00ff", "/blog"),
            stable_socket_name("lib-00ff", "/api/terminal")
        );
        assert_ne!(
            stable_socket_name("lib-00ff", "/blog"),
            stable_socket_name("lib-11aa", "/blog")
        );
        // The identity round-trips through a user-editable config file; it
        // only ever reaches the filename as a hash, so even a hostile one
        // yields a well-formed name.
        let name = stable_socket_name("../we ird/☃id", "/p");
        assert!(name.starts_with("chan-control-s"), "{name}");
        assert!(name.ends_with(".sock"), "{name}");
        assert!(!name.contains('/') && !name.contains(' '), "{name}");
        // The `s` marker keeps an all-digits identity from minting a
        // pid-shaped name (`chan-control-<digits>-...`), which discovery
        // would then skip in its stable-candidate pass.
        let name = stable_socket_name("123456", "/p");
        assert!(name.starts_with("chan-control-s"), "{name}");
    }

    #[test]
    fn stable_socket_name_fits_macos_socket_dirs() {
        // sockaddr_un's sun_path caps the WHOLE socket path at 104 bytes on
        // macOS (SUN_LEN; 108 on Linux), and macOS temp dirs are long
        // (/var/folders/<2>/<31>/T/<tempdir> burns 55-60 bytes). The name
        // budget below keeps the stable path bindable there; overflowing it
        // makes every devserver control socket fail to bind on macOS.
        let name = stable_socket_name("lib-0011223344556677", "/some/long/workspace/prefix");
        assert!(
            name.len() <= 40,
            "stable socket name must stay within the macOS path budget ({} chars): {name}",
            name.len()
        );
    }

    /// One `Identify` round-trip over a live control socket, speaking the
    /// line-framed wire directly (chan-server links chan-shell without its
    /// client feature, so tests write the frame by hand).
    #[cfg(unix)]
    async fn identify_round_trip(socket: &std::path::Path) -> ControlResponse {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let stream = tokio::net::UnixStream::connect(socket)
            .await
            .expect("connect control socket");
        let (read, mut write) = stream.into_split();
        write
            .write_all(b"{\"type\":\"identify\"}\n")
            .await
            .expect("write identify");
        let mut line = String::new();
        BufReader::new(read)
            .read_line(&mut line)
            .await
            .expect("read identify reply");
        serde_json::from_str(&line).expect("control response json")
    }

    #[cfg(unix)]
    async fn control_request_deadline_case(drip: bool) {
        use std::time::Duration;
        use tokio::io::AsyncReadExt;

        tokio::time::timeout(Duration::from_secs(15), async {
            let dir = private_tempdir().unwrap();
            let socket = dir.path().join("control.sock");
            let mut listener = transport::bind(&socket).unwrap();
            let mut client = tokio::net::UnixStream::connect(&socket).await.unwrap();
            let conn = listener.accept().await.unwrap();
            let ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace);
            client.writable().await.unwrap();
            tokio::time::pause();
            let mut serving = Box::pin(serve_connection(conn, ctx));
            assert!(futures::poll!(serving.as_mut()).is_pending());
            tokio::time::advance(Duration::from_secs(5)).await;
            if drip {
                assert_eq!(client.try_write(b"{\"type\":").unwrap(), 8);
            }
            assert!(futures::poll!(serving.as_mut()).is_pending());
            tokio::time::advance(Duration::from_secs(4)).await;
            if drip {
                assert_eq!(client.try_write(b"\"identify\"").unwrap(), 10);
            }
            assert!(
                futures::poll!(serving.as_mut()).is_pending(),
                "first-line deadline fired early"
            );
            tokio::time::advance(Duration::from_secs(1)).await;
            // Let the runtime process the expired timer within its clock granularity.
            tokio::time::timeout(Duration::from_millis(10), serving.as_mut())
                .await
                .expect("first-line read survived its ten-second total deadline");
            tokio::time::resume();
            drop(serving);
            let mut bytes = Vec::new();
            match client.read_to_end(&mut bytes).await {
                Ok(_) => assert!(bytes.is_empty(), "expiry closes without a reply"),
                Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset),
            }
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_request_deadline_closes_a_silent_client() {
        control_request_deadline_case(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_request_deadline_is_not_reset_by_partial_input() {
        control_request_deadline_case(true).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_request_deadline_serves_an_immediate_request() {
        use std::time::Duration;
        tokio::time::timeout(Duration::from_secs(3), async {
            let dir = private_tempdir().unwrap();
            let ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace);
            let handle = start(dir.path().join("control.sock"), ctx).unwrap();
            assert!(matches!(
                identify_round_trip(handle.socket_path()).await,
                ControlResponse::Ok { .. }
            ));
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_request_deadline_does_not_limit_a_parked_handover() {
        use std::time::Duration;
        tokio::time::timeout(Duration::from_secs(15), async {
            let dir = private_tempdir().unwrap();
            let socket = dir.path().join("control.sock");
            let mut listener = transport::bind(&socket).unwrap();
            let mut client = tokio::net::UnixStream::connect(&socket).await.unwrap();
            let conn = listener.accept().await.unwrap();
            let ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace);
            let _leader = ctx.session_registry.join("leader", true, None).guard;
            let _follower = ctx.session_registry.join("follower", false, None).guard;
            let mut events = ctx.events_tx.subscribe();
            let mut request = serde_json::to_vec(&ControlRequest::SessionHandover {
                window_id: "follower".into(),
                to: None,
                accept: false,
                reject: false,
                timeout_secs: 600,
                cancel_on_eof: false,
            })
            .unwrap();
            request.push(b'\n');
            client.write_all(&request).await.unwrap();
            let mut serving = Box::pin(serve_connection(conn, ctx));
            tokio::select! {
                event = events.recv() => {
                    let prompt: serde_json::Value = serde_json::from_str(&event.unwrap()).unwrap();
                    assert_eq!(prompt["command"], "handover_prompt");
                }
                () = serving.as_mut() => panic!("handover completed before its prompt"),
            }
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(11)).await;
            assert!(
                futures::poll!(serving.as_mut()).is_pending(),
                "first-line deadline ended an already-dispatched handover"
            );
            tokio::time::resume();
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_unmount_ends_a_parked_handover() {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let dir = private_tempdir().unwrap();
            let ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace);
            let _leader = ctx.session_registry.join("leader", true, None).guard;
            let _follower = ctx.session_registry.join("follower", false, None).guard;
            let mut events = ctx.events_tx.subscribe();
            let handle = start(dir.path().join("control.sock"), ctx).unwrap();
            let mut client = tokio::net::UnixStream::connect(handle.socket_path())
                .await
                .unwrap();
            let mut request = serde_json::to_vec(&ControlRequest::SessionHandover {
                window_id: "follower".into(),
                to: None,
                accept: false,
                reject: false,
                timeout_secs: 600,
                cancel_on_eof: false,
            })
            .unwrap();
            request.push(b'\n');
            client.write_all(&request).await.unwrap();
            let prompt: serde_json::Value =
                serde_json::from_str(&events.recv().await.unwrap()).unwrap();
            assert_eq!(prompt["command"], "handover_prompt");
            drop(handle);
            let mut line = String::new();
            let read = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                BufReader::new(client).read_line(&mut line),
            )
            .await;
            assert_eq!(
                read.expect("unmounted control connection remained parked")
                    .unwrap(),
                0
            );
        })
        .await
        .unwrap();
    }

    fn no_token_serve_config() -> chan_library::ServeConfig {
        chan_library::ServeConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            no_token: true,
            prefix: "/held".to_string(),
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        }
    }

    /// A control removal (`chan workspace forget` through the host that holds
    /// the workspace) wipes the workspace's editor recovery records and
    /// drafts, so while the record store holds a record it is refused: the
    /// answer names the store and the discard, the workspace stays
    /// registered and its record stays. A removal that discards the text
    /// goes ahead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_control_removal_refuses_while_the_record_store_holds_unsaved_text() {
        let cfg = private_tempdir().unwrap();
        let root = private_tempdir().unwrap();
        std::fs::write(root.path().join("a.md"), "hello").unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        let stored = lib.register_workspace(root.path()).unwrap().root_path;
        let (record, store) = {
            let workspace = lib.open_workspace(root.path()).unwrap();
            let record = crate::doc_sessions::leave_dirty_record_in(
                &workspace,
                "a.md",
                serde_json::json!([5, [0, "Y"]]),
            )
            .await;
            (record, workspace.paths().editor_sessions.clone())
        };
        let host = Arc::new(chan_library::WorkspaceHost::new(
            lib.clone(),
            crate::route_builder(),
        ));
        let control: Arc<dyn chan_library::HostControl> = host.clone();
        let scope = UnserveScope::Host(Arc::downgrade(&control));
        match handle_unserve(&scope, &stored, true, chan_workspace::UnsavedText::Refuse).await {
            ControlResponse::Error { message } => assert!(
                message.starts_with(&format!("removing {}: unsaved text:", stored.display()))
                    && message.contains(store.to_str().unwrap())
                    && message.contains("v1/documents/a.md.json")
                    && message.contains("--discard-unsaved"),
                "{message}"
            ),
            other => panic!("the refused removal answered {other:?}"),
        }
        assert_eq!(lib.list_workspaces().len(), 1);
        assert!(record.is_file());
        assert!(matches!(
            handle_unserve(&scope, &stored, true, chan_workspace::UnsavedText::Discard).await,
            ControlResponse::Ok { .. }
        ));
        assert!(lib.list_workspaces().is_empty());
        assert!(
            !record.exists(),
            "the removal that discards kept the record"
        );
    }

    /// A control forget of a workspace whose root does not answer (a stalled
    /// mount) answers at the removal's bound with the retry words, as a forget
    /// there always has: nothing it asks before the host's removal waits on
    /// the root.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_control_forget_of_a_stalled_root_answers_at_its_bound() {
        use chan_workspace::paths::root_stall;
        let cfg = private_tempdir().unwrap();
        let root = private_tempdir().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        let stored = lib.register_workspace(root.path()).unwrap().root_path;
        let host = Arc::new(chan_library::WorkspaceHost::new(
            lib,
            crate::route_builder(),
        ));
        let control: Arc<dyn chan_library::HostControl> = host.clone();
        let scope = UnserveScope::Host(Arc::downgrade(&control));
        let stall = root_stall::stall(root.path());
        let asked = stored.clone();
        let response = crate::devserver::hung_root_support::completes_beside(
            &stall,
            "a control forget of a stalled root",
            async move {
                HOST_UNSERVE_TEST_BOUND
                    .scope(
                        std::time::Duration::from_secs(1),
                        handle_unserve(&scope, &asked, true, chan_workspace::UnsavedText::Refuse),
                    )
                    .await
            },
        )
        .await;
        match response {
            ControlResponse::Error { message } => assert_eq!(
                message,
                format!(
                    "removing {}: workspace is still releasing; retry",
                    stored.display()
                ),
                "the forget's answer at its bound"
            ),
            other => panic!("the forget's answer at its bound: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_control_removal_whose_unregister_hangs_answers_at_its_bound() {
        use chan_workspace::paths::root_stall;
        let cfg = private_tempdir().unwrap();
        let root = private_tempdir().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        let stored = lib.register_workspace(root.path()).unwrap().root_path;
        let host = Arc::new(chan_library::WorkspaceHost::new(
            lib,
            crate::route_builder(),
        ));
        let control: Arc<dyn chan_library::HostControl> = host.clone();
        let scope = UnserveScope::Host(Arc::downgrade(&control));
        let stall = root_stall::stall_matching(root.path(), &[root_stall::UNREGISTER_WORKSPACE]);
        let asked = stored.clone();
        let response = crate::devserver::hung_root_support::completes_beside(
            &stall,
            "a control removal whose unregister hangs",
            async move {
                HOST_UNSERVE_TEST_BOUND
                    .scope(
                        std::time::Duration::from_secs(1),
                        handle_unserve(&scope, &asked, true, chan_workspace::UnsavedText::Refuse),
                    )
                    .await
            },
        )
        .await;
        match response {
            ControlResponse::Error { message } => assert_eq!(
                message,
                format!(
                    "removing {}: workspace is still releasing; retry",
                    stored.display()
                ),
                "the removal's answer at its bound"
            ),
            other => panic!("the removal's answer at its bound: {other:?}"),
        }
        assert_eq!(stall.entered().len(), 1, "the unregister remains held");
        let opening = Arc::clone(&host);
        let root_for_open = stored.clone();
        let outcome = crate::devserver::hung_root_support::completes_beside(
            &stall,
            "an open after a timed out control removal",
            async move {
                opening
                    .open_or_get_registered_workspace(&root_for_open, no_token_serve_config())
                    .await
            },
        )
        .await;
        assert!(
            matches!(
                outcome,
                Err(chan_library::Error::Core(
                    chan_workspace::ChanError::WorkspaceAlreadyOpen
                ))
            ),
            "the removal's later open did not refuse at the held permit"
        );
    }

    async fn assert_control_lookup_bound(remove: bool, doing: &str, label: &str) {
        use chan_workspace::paths::root_stall;
        let cfg = private_tempdir().unwrap();
        let root = private_tempdir().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        let host = Arc::new(chan_library::WorkspaceHost::new(
            lib,
            crate::route_builder(),
        ));
        let control: Arc<dyn chan_library::HostControl> = host.clone();
        let scope = UnserveScope::Host(Arc::downgrade(&control));
        let stall = root_stall::stall_after(root.path(), 1);
        let asked = root.path().to_path_buf();
        let response =
            crate::devserver::hung_root_support::completes_beside(&stall, label, async move {
                HOST_UNSERVE_TEST_BOUND
                    .scope(
                        std::time::Duration::from_secs(1),
                        handle_unserve(&scope, &asked, remove, chan_workspace::UnsavedText::Refuse),
                    )
                    .await
            })
            .await;
        match response {
            ControlResponse::Error { message } => assert_eq!(
                message,
                format!(
                    "{doing} {}: workspace is still releasing; retry",
                    root.path().display()
                ),
                "the {doing} lookup's answer at its bound"
            ),
            other => panic!("the lookup's answer at its bound: {other:?}"),
        }
        assert_eq!(stall.entered().len(), 1, "the lookup remains held");
        #[cfg(unix)]
        {
            let alias_dir = private_tempdir().unwrap();
            let alias = alias_dir.path().join("same-root");
            std::os::unix::fs::symlink(root.path(), &alias).unwrap();
            let opening = Arc::clone(&host);
            let outcome = crate::devserver::hung_root_support::completes_beside(
                &stall,
                "an open after a timed out control lookup",
                async move {
                    opening
                        .open_or_get_registered_workspace(&alias, no_token_serve_config())
                        .await
                },
            )
            .await;
            assert!(
                matches!(
                    outcome,
                    Err(chan_library::Error::Core(
                        chan_workspace::ChanError::WorkspaceNotRegistered(_)
                    ))
                ),
                "the {doing} lookup's later open was held behind the old root lock"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_control_close_whose_lookup_hangs_answers_at_its_bound() {
        assert_control_lookup_bound(false, "unmounting", "a control close whose lookup hangs")
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_control_removal_whose_lookup_hangs_answers_at_its_bound() {
        assert_control_lookup_bound(true, "removing", "a control removal whose lookup hangs").await;
    }

    /// A removal over the control socket beside an earlier removal whose
    /// caller left while its unregister was held says the words the root's
    /// row reads.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_control_removal_beside_an_abandoned_unregister_says_still_releasing() {
        use chan_workspace::paths::root_stall;
        let cfg = private_tempdir().unwrap();
        let root = private_tempdir().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        let stored = lib.register_workspace(root.path()).unwrap().root_path;
        let host = Arc::new(chan_library::WorkspaceHost::new(
            lib,
            crate::route_builder(),
        ));
        let control: Arc<dyn chan_library::HostControl> = host.clone();
        let scope = UnserveScope::Host(Arc::downgrade(&control));
        let stall = root_stall::stall_matching(root.path(), &[root_stall::UNREGISTER_WORKSPACE]);
        let removing = Arc::clone(&host);
        let removed = stored.clone();
        let first =
            tokio::spawn(async move { removing.remove_workspace_for_root(&removed, false).await });
        assert!(
            stall.wait_entered(std::time::Duration::from_secs(10)),
            "fixture: the first removal never reached its unregister"
        );
        first.abort();
        assert!(
            first.await.unwrap_err().is_cancelled(),
            "fixture: the first removal answered"
        );
        let again = stored.clone();
        let response = crate::devserver::hung_root_support::completes_beside(
            &stall,
            "a control removal beside an abandoned unregister",
            async move {
                handle_unserve(&scope, &again, true, chan_workspace::UnsavedText::Refuse).await
            },
        )
        .await;
        match response {
            ControlResponse::Error { message } => assert_eq!(
                message,
                format!(
                    "removing {}: workspace is still releasing; retry",
                    stored.display()
                )
            ),
            other => panic!("a removal still releasing answered {other:?}"),
        }
    }

    /// A close over the control socket of a mounted workspace whose teardown
    /// is still held at the close's bound says the words the root's row
    /// reads, after the path, with nothing mounted behind the answer.
    ///
    /// The teardown is held by an open of the mounted root whose caller left
    /// in its revalidation: the check's clone keeps the workspace.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_control_close_whose_teardown_is_still_held_says_still_releasing() {
        use chan_workspace::paths::root_stall;
        let cfg = private_tempdir().unwrap();
        let root = private_tempdir().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        let stored = lib.register_workspace(root.path()).unwrap().root_path;
        let host = Arc::new(chan_library::WorkspaceHost::new(
            lib,
            crate::route_builder(),
        ));
        host.test_set_shutdown_release_budget(std::time::Duration::from_millis(200));
        let config = chan_library::ServeConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            no_token: true,
            prefix: "/held".to_string(),
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        host.open_or_get_registered_workspace(&stored, config.clone())
            .await
            .expect("mount the workspace");
        let control: Arc<dyn chan_library::HostControl> = host.clone();
        let scope = UnserveScope::Host(Arc::downgrade(&control));
        let stall = root_stall::stall_matching(root.path(), &[root_stall::REVALIDATE_ROOT]);
        let opening = Arc::clone(&host);
        let opening_root = stored.clone();
        let caller = tokio::spawn(async move {
            opening
                .open_or_get_registered_workspace(&opening_root, config)
                .await
        });
        assert!(
            stall.wait_entered(std::time::Duration::from_secs(10)),
            "fixture: the open never reached its revalidation"
        );
        caller.abort();
        assert!(
            caller.await.unwrap_err().is_cancelled(),
            "fixture: the open answered"
        );

        let response = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            handle_unserve(&scope, &stored, false, chan_workspace::UnsavedText::Refuse),
        )
        .await
        .expect("a control close whose teardown is held did not answer at its bound");
        let mounted = host.mounted_prefixes().unwrap();
        let row = host.canonical_root_status(&stored).1;
        drop(stall);
        match response {
            ControlResponse::Error { message } => assert_eq!(
                message,
                format!(
                    "unmounting {}: workspace is still releasing; retry",
                    stored.display()
                )
            ),
            other => panic!("a close whose teardown is still held answered {other:?}"),
        }
        assert!(
            mounted.is_empty(),
            "a close answered still releasing left {mounted:?} mounted"
        );
        assert_eq!(
            row.as_deref(),
            Some("workspace is still releasing; retry"),
            "the answer is not the row's words"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_close_reply_survives_its_own_unmount() {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let dir = private_tempdir().unwrap();
            let fake = Arc::new(FakeHost::new(0));
            let host: Arc<dyn chan_library::HostControl> = fake.clone();
            let mut ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace);
            ctx.unserve = UnserveScope::Host(Arc::downgrade(&host));
            let handle = start(dir.path().join("control.sock"), ctx).unwrap();
            let mut client = tokio::net::UnixStream::connect(handle.socket_path())
                .await
                .unwrap();
            *fake.control.lock().unwrap() = Some(handle);
            let mut request = serde_json::to_vec(&ControlRequest::Close {
                path: dir.path().to_path_buf(),
                remove: false,
                discard_unsaved: false,
            })
            .unwrap();
            request.push(b'\n');
            client.write_all(&request).await.unwrap();
            let mut line = String::new();
            assert!(
                BufReader::new(client).read_line(&mut line).await.unwrap() > 0,
                "unmount dropped its own close reply"
            );
            let response: ControlResponse = serde_json::from_str(&line).unwrap();
            assert!(
                matches!(response, ControlResponse::Ok { .. }),
                "{response:?}"
            );
            assert!(fake.control.lock().unwrap().is_none());
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stable_bind_takes_over_a_dead_servers_node_and_serves_old_clients() {
        // A crashed server leaves its socket node behind (Drop never ran) and
        // holds no flock. The next boot must take the path over, and a client
        // holding the OLD $CHAN_CONTROL_SOCKET value must reach the NEW server.
        let dir = private_tempdir().expect("socket dir");
        let path = dir.path().join(stable_socket_name("lib-test", "/blog"));
        drop(std::os::unix::net::UnixListener::bind(&path).expect("stale node"));
        assert!(path.exists(), "the stale node survives its listener");

        let cell = Arc::new(RwLock::new(None));
        let handle = start_stable(
            path.clone(),
            test_ctx(cell.clone(), ControlTenant::Workspace),
        )
        .expect("take over the dead server's stable path");
        assert!(matches!(
            identify_round_trip(&path).await,
            ControlResponse::Ok { .. }
        ));

        // A clean shutdown then releases the path for the next incarnation.
        drop(handle);
        let _next = start_stable(path.clone(), test_ctx(cell, ControlTenant::Workspace))
            .expect("rebind on the same stable path");
        assert!(matches!(
            identify_round_trip(&path).await,
            ControlResponse::Ok { .. }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stable_bind_refuses_to_clobber_a_live_server() {
        let dir = private_tempdir().expect("socket dir");
        let path = dir.path().join(stable_socket_name("lib-test", "/blog"));
        let cell = Arc::new(RwLock::new(None));
        let _live = start_stable(
            path.clone(),
            test_ctx(cell.clone(), ControlTenant::Workspace),
        )
        .expect("first bind");

        let err = start_stable(path.clone(), test_ctx(cell, ControlTenant::Workspace))
            .expect_err("a live stable socket must not be clobbered");
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);

        // The live server keeps serving on its socket.
        assert!(matches!(
            identify_round_trip(&path).await,
            ControlResponse::Ok { .. }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stable_bind_absorbs_a_transient_lock_holder() {
        // A dead server's flock can linger in a forked child until it execs
        // (the inherited fd shares the open file description). A holder that
        // vanishes within the takeover's retry budget must not fail the bind.
        let dir = private_tempdir().expect("socket dir");
        let path = dir.path().join(stable_socket_name("lib-test", "/blog"));
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let holder = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(PathBuf::from(lock_path))
            .expect("open the lock sibling");
        holder
            .try_lock()
            .expect("holder flocks before the takeover");

        // Release the holder the moment the takeover is observed retrying. This
        // keeps the test independent of how promptly the machine schedules its
        // two threads.
        //
        // `Option::take` drops the File -- and so releases the flock --
        // on the FIRST failed attempt and never again, so the sequence is
        // fixed on any host: attempt 1 fails, holder vanishes, a later
        // attempt inside the same budget succeeds.
        //
        // This still fails when a takeover does NOT absorb a holder that
        // vanishes inside the budget: drop the retry loop and the hook
        // never fires, the holder never releases, and the bind returns
        // AddrInUse.
        let mut holder = Some(holder);
        let _hook = on_lock_attempt_failed(Box::new(move || {
            holder.take();
        }));

        let cell = Arc::new(RwLock::new(None));
        let _handle = start_stable(path.clone(), test_ctx(cell, ControlTenant::Workspace))
            .expect("takeover absorbs a holder that vanishes within the retry budget");
        assert!(matches!(
            identify_round_trip(&path).await,
            ControlResponse::Ok { .. }
        ));
    }

    #[test]
    fn parent_rel_returns_empty_for_root_file() {
        assert_eq!(parent_rel("a.png"), "");
        assert_eq!(parent_rel("notes/a.png"), "notes");
    }

    #[test]
    fn abs_to_workspace_rel_bounds_paths_to_the_workspace_root() {
        // A workspace transfer must stay within the workspace root: in-root
        // paths relativize, an escape is rejected, and the root itself (where
        // `.` resolves) is the empty rel.
        let root = private_tempdir().unwrap();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        std::fs::write(root.path().join("notes/a.md"), b"x").unwrap();

        assert_eq!(
            abs_to_workspace_rel(root.path(), &root.path().join("notes/a.md")).unwrap(),
            "notes/a.md"
        );
        assert_eq!(abs_to_workspace_rel(root.path(), root.path()).unwrap(), "");

        let outside = private_tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"x").unwrap();
        let err = abs_to_workspace_rel(root.path(), &outside.path().join("secret")).unwrap_err();
        // Typed, so `cs open` can route an escape instead of refusing it -- and
        // still the exact string every other caller has always sent.
        assert_eq!(err, WorkspaceRelError::Escape);
        assert_eq!(err.to_string(), "path escapes workspace root");

        // A relative path is refused -- the CLI always absolutizes first.
        assert_eq!(
            abs_to_workspace_rel(root.path(), std::path::Path::new("notes/a.md")).unwrap_err(),
            WorkspaceRelError::NotAbsolute
        );
        // A missing PARENT is unresolvable, not an escape: there is nothing to
        // route, so this stays an error on every surface.
        let missing =
            abs_to_workspace_rel(root.path(), &root.path().join("nope/x.md")).unwrap_err();
        assert!(
            matches!(missing, WorkspaceRelError::Unresolvable(ref m) if m.contains("canonicalize path")),
            "{missing:?}"
        );
    }

    #[tokio::test]
    async fn handle_request_reports_poisoned_workspace_cell() {
        let workspace_cell: Arc<RwLock<Option<WorkspaceCell>>> = Arc::new(RwLock::new(None));
        let poisoned = workspace_cell.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.write().expect("poison setup");
            panic!("poison workspace cell");
        })
        .join();
        let ctx = test_ctx(workspace_cell.clone(), ControlTenant::Workspace);

        let response = handle_request(
            ControlRequest::OpenPath {
                focus: false,
                window_id: "window-a".to_string(),
                path: PathBuf::from("/tmp/note.md"),
                destination: None,
            },
            &ctx,
        )
        .await;

        match response {
            ControlResponse::Error { message } => {
                assert_eq!(message, "workspace cell lock poisoned");
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
    }

    /// How long a [`HeldCell`] keeps the write guard when nobody lets it go.
    /// A reader that waits for the cell on the runtime's only worker parks
    /// the test itself, so the hold has to end on its own for such a run to
    /// end red and not hung.
    const HELD_AT_MOST: std::time::Duration = std::time::Duration::from_secs(2);

    /// How long unrelated async work is given to make progress beside a
    /// held cell: well past any scheduling delay, and well inside
    /// [`HELD_AT_MOST`], so a parked worker cannot meet it.
    const PROGRESS_WITHIN: std::time::Duration = std::time::Duration::from_secs(1);

    /// The workspace cell's write guard held on another thread, as a storage
    /// reset or a metadata import holds it.
    struct HeldCell {
        release: std::sync::mpsc::Sender<()>,
        writer: std::thread::JoinHandle<()>,
    }

    impl HeldCell {
        fn hold(cell: &Arc<RwLock<Option<WorkspaceCell>>>) -> Self {
            let cell = Arc::clone(cell);
            let (ready, held) = std::sync::mpsc::sync_channel(0);
            let (release, released) = std::sync::mpsc::channel();
            let writer = std::thread::spawn(move || {
                let _guard = cell.write().expect("workspace cell writer");
                ready.send(()).expect("signal the held write guard");
                let _ = released.recv_timeout(HELD_AT_MOST);
            });
            held.recv().expect("the writer holds the workspace cell");
            Self { release, writer }
        }

        fn let_go(self) {
            let _ = self.release.send(());
            self.writer.join().expect("workspace cell writer");
        }
    }

    /// A task that reports once a short timer of its own has fired, which
    /// it cannot do while the runtime's only worker is parked.
    fn unrelated_progress() -> tokio::sync::oneshot::Receiver<()> {
        let (fired, progress) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let _ = fired.send(());
        });
        progress
    }

    /// The sentence the HTTP handlers answer beside a held cell.
    async fn http_busy_sentence() -> String {
        let response = crate::error::err_state(&crate::state::StateAccessError::Busy);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the busy refusal's body");
        let body: Value = serde_json::from_slice(&body).expect("the busy refusal's json");
        body["error"]
            .as_str()
            .expect("the busy refusal's sentence")
            .to_string()
    }

    /// Run `request` on a workspace tenant whose cell is held, on the
    /// runtime's only worker, and return its answer once unrelated async
    /// work has made progress beside it. The request is scheduled first: a
    /// wait for the cell there parks the worker, and the timer behind it
    /// cannot fire.
    async fn answer_beside_a_held_cell(request: ControlRequest) -> ControlResponse {
        let (_cfg, _root, cell) = bound_empty_cell();
        let ctx = test_ctx(Arc::clone(&cell), ControlTenant::Workspace);
        let held = HeldCell::hold(&cell);
        let answer = tokio::spawn(async move { handle_request(request, &ctx).await });
        let progress = tokio::time::timeout(PROGRESS_WITHIN, unrelated_progress()).await;
        let answer = tokio::time::timeout(PROGRESS_WITHIN, answer).await;
        held.let_go();
        assert!(
            matches!(progress, Ok(Ok(()))),
            "a command's wait for the workspace cell starved unrelated async progress"
        );
        answer
            .expect("the command did not answer beside a held cell")
            .expect("the command's task")
    }

    /// While a storage reset or a metadata import holds the workspace cell,
    /// a command that needs the workspace answers at once the sentence the
    /// HTTP handlers answer, and keeps no runtime worker waiting.
    #[tokio::test(flavor = "current_thread")]
    async fn a_command_beside_a_held_workspace_cell_answers_busy_at_once() {
        let response = answer_beside_a_held_cell(ControlRequest::OpenGraph {
            focus: false,
            window_id: "window-a".to_string(),
            path: None,
            destination: None,
        })
        .await;
        match response {
            ControlResponse::Error { message } => {
                assert_eq!(
                    message,
                    "workspace busy: workspace state is temporarily unavailable; retry in a moment"
                );
                assert_eq!(
                    message,
                    http_busy_sentence().await,
                    "the socket's busy sentence is not the HTTP handlers'"
                );
            }
            other => panic!("a command beside a held cell answered {other:?}"),
        }
    }

    /// A window close that cannot look for the window's saved layout,
    /// because the cell is held, answers busy and not that no such window
    /// or layout exists.
    #[tokio::test(flavor = "current_thread")]
    async fn a_window_close_beside_a_held_workspace_cell_does_not_answer_no_window() {
        let response = answer_beside_a_held_cell(ControlRequest::WindowClose {
            id: "window-a".to_string(),
            force: false,
        })
        .await;
        match response {
            ControlResponse::Error { message } => assert_eq!(
                message,
                "workspace busy: workspace state is temporarily unavailable; retry in a moment",
                "a window close beside a held cell answered another error"
            ),
            other => panic!("a window close beside a held cell answered {other:?}"),
        }
    }

    /// Identify beside a held cell waits for it off the runtime's worker,
    /// and answers the workspace's root and metadata key once the cell is
    /// let go, so the CLI still finds the process that serves a workspace.
    #[tokio::test(flavor = "current_thread")]
    async fn identify_beside_a_held_workspace_cell_waits_off_the_worker_and_answers_the_workspace()
    {
        let (_cfg, _root, cell) = bound_empty_cell();
        let (root, key) = {
            let cell = cell.read().unwrap();
            let workspace = &cell.as_ref().expect("a bound cell").workspace;
            (
                workspace.canonical_root().to_string_lossy().into_owned(),
                workspace.metadata_key().to_string(),
            )
        };
        let ctx = test_ctx(Arc::clone(&cell), ControlTenant::Workspace);
        let held = HeldCell::hold(&cell);
        let answer =
            tokio::spawn(async move { handle_request(ControlRequest::Identify, &ctx).await });
        let progress = tokio::time::timeout(PROGRESS_WITHIN, unrelated_progress()).await;
        let answered_while_held = answer.is_finished();
        held.let_go();
        assert!(
            matches!(progress, Ok(Ok(()))),
            "Identify's wait for the workspace cell starved unrelated async progress"
        );
        assert!(
            !answered_while_held,
            "Identify answered beside a held cell, before it could read the workspace"
        );
        let response = tokio::time::timeout(std::time::Duration::from_secs(10), answer)
            .await
            .expect("Identify did not answer once the cell was let go")
            .expect("Identify's task");
        let ControlResponse::Ok { message } = response else {
            panic!("Identify answered {response:?}");
        };
        let identity: Value = serde_json::from_str(&message).expect("the identity's json");
        assert_eq!(
            (
                identity["workspace_root"].as_str(),
                identity["metadata_key"].as_str()
            ),
            (Some(root.as_str()), Some(key.as_str())),
            "Identify did not answer the workspace it serves: {identity}"
        );
    }

    #[test]
    fn workspace_search_runs_off_runtime_thread() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_cfg, _root, cell) = bound_empty_cell();
            let ctx = test_ctx(cell, ControlTenant::Workspace);
            let response = crate::state::test_support::assert_uses_blocking_pool(handle_request(
                ControlRequest::WorkspaceSearch {
                    request: chan_workspace::WorkspaceSearchRequest {
                        query: Some("needle".into()),
                        domains: vec![chan_workspace::WorkspaceSearchDomain::Content],
                        ..Default::default()
                    },
                },
                &ctx,
            ))
            .await;
            let ControlResponse::Ok { message } = response else {
                panic!("search failed: {response:?}");
            };
            let result: serde_json::Value = serde_json::from_str(&message).unwrap();
            assert!(result.is_object());
        });
    }

    #[tokio::test]
    async fn workspace_commands_refuse_clearly_on_a_terminal_tenant() {
        // A standalone terminal tenant has no workspace BY DESIGN; the
        // refusal must say that (pinned wording) instead of the
        // transient-sounding "workspace cell unavailable".
        let workspace_cell: Arc<RwLock<Option<WorkspaceCell>>> = Arc::new(RwLock::new(None));
        let ctx = test_ctx(workspace_cell, ControlTenant::TerminalOnly);

        let response = handle_request(
            ControlRequest::WorkspaceSearch {
                request: chan_workspace::WorkspaceSearchRequest {
                    query: Some("anything".into()),
                    domains: vec![chan_workspace::WorkspaceSearchDomain::Content],
                    ..chan_workspace::WorkspaceSearchRequest::default()
                },
            },
            &ctx,
        )
        .await;

        match response {
            ControlResponse::Error { message } => {
                assert!(
                    message.contains("cs search is only available in a workspace window"),
                    "{message}"
                );
                assert!(
                    message.contains("this is a standalone terminal"),
                    "{message}"
                );
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
    }

    #[tokio::test]
    async fn cs_open_on_a_terminal_tenant_guides_to_chan_open() {
        // `cs open PATH` from a standalone terminal has no workspace to open
        // into; instead of the generic refusal, handle_request surfaces the
        // friendly `chan serve PATH` guidance (the gate runs before any
        // workspace resolution).
        let workspace_cell: Arc<RwLock<Option<WorkspaceCell>>> = Arc::new(RwLock::new(None));
        let ctx = test_ctx(workspace_cell, ControlTenant::TerminalOnly);

        let response = handle_request(
            ControlRequest::OpenPath {
                focus: false,
                window_id: "terminal-win-0".into(),
                path: PathBuf::from("/home/u/notes"),
                destination: None,
            },
            &ctx,
        )
        .await;

        match response {
            ControlResponse::Error { message } => {
                assert!(message.contains("chan serve /home/u/notes"), "{message}");
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
    }

    #[tokio::test]
    async fn upload_download_on_a_terminal_tenant_signal_the_window_cwd_scoped() {
        // `cs upload` / `cs download` from a standalone terminal WORK
        // (cwd / shell-uid scoped) instead of refusing. The CLI absolutized the
        // path; the control socket signals the window with it, leading `/`
        // stripped, rather than refusing as a workspace-only command. A live
        // /ws subscriber stands in for the connected window.
        let dir = private_tempdir().unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, b"x").unwrap();

        let workspace_cell: Arc<RwLock<Option<WorkspaceCell>>> = Arc::new(RwLock::new(None));
        let ctx = test_ctx(workspace_cell, ControlTenant::TerminalOnly);
        let _window = ctx
            .session_registry
            .join("terminal-win-0", true, None)
            .guard;
        let mut rx = ctx.events_tx.subscribe();

        // Download a file: window is signalled with is_dir=false and the path
        // stripped of its leading slash.
        let response = handle_request(
            ControlRequest::Download {
                window_id: "terminal-win-0".into(),
                path: file.clone(),
            },
            &ctx,
        )
        .await;
        match response {
            ControlResponse::Ok { message } => {
                assert!(message.contains("download request queued"), "{message}")
            }
            other => panic!("unexpected non-ok response: {other:?}"),
        }
        let frame = rx.try_recv().expect("download window command broadcast");
        let stripped_file = file.to_string_lossy().trim_start_matches('/').to_string();
        assert!(frame.contains("download"), "frame: {frame}");
        assert!(frame.contains("\"root\":\"filesystem\""), "frame: {frame}");
        assert!(
            frame.contains(&stripped_file),
            "frame missing stripped path: {frame}"
        );

        // Upload targets the directory itself.
        let response = handle_request(
            ControlRequest::Upload {
                window_id: "terminal-win-0".into(),
                path: dir.path().to_path_buf(),
            },
            &ctx,
        )
        .await;
        match response {
            ControlResponse::Ok { message } => {
                assert!(message.contains("upload request queued"), "{message}")
            }
            other => panic!("unexpected non-ok response: {other:?}"),
        }
        let frame = rx.try_recv().expect("upload window command broadcast");
        let stripped_dir = dir
            .path()
            .to_string_lossy()
            .trim_start_matches('/')
            .to_string();
        assert!(frame.contains("upload"), "frame: {frame}");
        assert!(frame.contains("\"root\":\"filesystem\""), "frame: {frame}");
        assert!(frame.contains(&stripped_dir), "frame: {frame}");
    }

    #[tokio::test]
    async fn standalone_transfers_normalize_a_lexical_dot_component() {
        // `cs upload .` / `cs download .` absolutize lexically to `<cwd>/.`.
        // The desktop's native-transfer validator refuses any `.` / `..`
        // part, so a forwarded literal dot fails the whole transfer; the
        // standalone leg must signal the window with the resolved directory.
        let dir = private_tempdir().unwrap();
        let dotted = dir.path().join(".");
        // Lexical, not canonical: the typed directory minus the dot.
        let canonical_str = dir.path().to_string_lossy().to_string();
        let stripped = canonical_str.trim_start_matches('/').to_string();

        let workspace_cell: Arc<RwLock<Option<WorkspaceCell>>> = Arc::new(RwLock::new(None));
        let ctx = test_ctx(workspace_cell, ControlTenant::TerminalOnly);
        let _window = ctx
            .session_registry
            .join("terminal-win-0", true, None)
            .guard;
        let mut rx = ctx.events_tx.subscribe();

        let response = handle_request(
            ControlRequest::Upload {
                window_id: "terminal-win-0".into(),
                path: dotted.clone(),
            },
            &ctx,
        )
        .await;
        match response {
            ControlResponse::Ok { message } => {
                assert!(message.contains(&canonical_str), "{message}")
            }
            other => panic!("unexpected non-ok response: {other:?}"),
        }
        let frame = rx.try_recv().expect("upload window command broadcast");
        assert!(frame.contains(&stripped), "frame: {frame}");
        assert!(!frame.contains("/.\""), "dot component survived: {frame}");

        let response = handle_request(
            ControlRequest::Download {
                window_id: "terminal-win-0".into(),
                path: dotted,
            },
            &ctx,
        )
        .await;
        match response {
            ControlResponse::Ok { message } => {
                assert!(message.contains("download request queued"), "{message}")
            }
            other => panic!("unexpected non-ok response: {other:?}"),
        }
        let frame = rx.try_recv().expect("download window command broadcast");
        assert!(frame.contains(&stripped), "frame: {frame}");
        assert!(!frame.contains("/.\""), "dot component survived: {frame}");
    }

    #[cfg(unix)]
    #[test]
    fn standalone_download_symlinks_signal_archive_names_without_dereferencing() {
        let dir = private_tempdir().unwrap();
        let (tx, mut rx) = broadcast::channel(8);
        for name in ["dangling", "directory"] {
            let target = if name == "dangling" {
                dir.path().join("missing")
            } else {
                dir.path().to_path_buf()
            };
            let link = dir.path().join(name);
            std::os::unix::fs::symlink(target, &link).unwrap();
            download_path_standalone("window", &link, &tx).unwrap();
            let frame: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
            assert_eq!(frame["path"], strip_leading_slash(&link));
            assert_eq!(
                frame["is_dir"], true,
                "the saved filename must use the archive suffix"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn standalone_transfers_keep_a_symlinked_name_and_normalize_parent_dots() {
        // A symlinked destination is signalled under the name the user typed
        // (the download is saved by that name), `..` components are resolved
        // lexically, and a missing parent still yields a clean path for the
        // transfer route to refuse on its own terms.
        let dir = private_tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("f.txt"), b"x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let workspace_cell: Arc<RwLock<Option<WorkspaceCell>>> = Arc::new(RwLock::new(None));
        let ctx = test_ctx(workspace_cell, ControlTenant::TerminalOnly);
        let _window = ctx
            .session_registry
            .join("terminal-win-0", true, None)
            .guard;
        let mut rx = ctx.events_tx.subscribe();

        let link_str = link.to_string_lossy().to_string();
        let real_str = real.to_string_lossy().to_string();
        let response = handle_request(
            ControlRequest::Download {
                window_id: "terminal-win-0".into(),
                path: link.join("f.txt"),
            },
            &ctx,
        )
        .await;
        assert!(
            matches!(response, ControlResponse::Ok { .. }),
            "{response:?}"
        );
        let frame = rx.try_recv().expect("download window command broadcast");
        assert!(
            frame.contains(&format!("{}/f.txt", link_str.trim_start_matches('/'))),
            "frame: {frame}"
        );
        assert!(
            !frame.contains(&format!("{}/f.txt", real_str.trim_start_matches('/'))),
            "frame: {frame}"
        );

        let response = handle_request(
            ControlRequest::Upload {
                window_id: "terminal-win-0".into(),
                path: dir.path().join("real").join("sub").join(".."),
            },
            &ctx,
        )
        .await;
        assert!(
            matches!(response, ControlResponse::Ok { .. }),
            "{response:?}"
        );
        let frame = rx.try_recv().expect("upload window command broadcast");
        assert!(
            frame.contains(&real_str.trim_start_matches('/').to_string()),
            "frame: {frame}"
        );
        assert!(
            !frame.contains("/..\""),
            "parent component survived: {frame}"
        );

        let response = handle_request(
            ControlRequest::Upload {
                window_id: "terminal-win-0".into(),
                path: dir.path().join("nope").join("."),
            },
            &ctx,
        )
        .await;
        assert!(
            matches!(response, ControlResponse::Ok { .. }),
            "{response:?}"
        );
        let frame = rx.try_recv().expect("upload window command broadcast");
        assert!(
            frame.contains(&format!(
                "{}/nope",
                dir.path().to_string_lossy().trim_start_matches('/')
            )),
            "frame: {frame}"
        );
        assert!(!frame.contains("/.\""), "dot component survived: {frame}");
    }

    #[tokio::test]
    async fn the_same_out_of_root_download_succeeds_from_workspace_and_terminal_windows() {
        let (_cfg, _root, workspace_cell) = bound_empty_cell();
        let outside = private_tempdir().unwrap();
        let file = outside.path().join("artifact.bin");
        std::fs::write(&file, b"payload").unwrap();

        for (tenant, cell, window_id) in [
            (ControlTenant::Workspace, workspace_cell, "workspace-win"),
            (
                ControlTenant::TerminalOnly,
                Arc::new(RwLock::new(None)),
                "terminal-win",
            ),
        ] {
            let ctx = test_ctx(cell, tenant);
            let _window = ctx.session_registry.join(window_id, true, None).guard;
            let mut rx = ctx.events_tx.subscribe();
            let response = handle_request(
                ControlRequest::Download {
                    window_id: window_id.into(),
                    path: file.clone(),
                },
                &ctx,
            )
            .await;

            assert!(matches!(response, ControlResponse::Ok { .. }));
            let frame: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
            assert_eq!(frame["command"], "download");
            assert_eq!(frame["root"], "filesystem");
            assert_eq!(frame["is_dir"], false);
        }
    }

    #[tokio::test]
    async fn window_list_without_a_host_is_empty() {
        // The library owns the window set; `cs window list` reads it through
        // the host handle (`assemble_window_records`). A control socket with
        // no host (a standalone serve, or any host-less tenant) has no library
        // window set, so the honest answer is an empty array -- not a refusal.
        let workspace_cell: Arc<RwLock<Option<WorkspaceCell>>> = Arc::new(RwLock::new(None));
        let ctx = test_ctx(workspace_cell, ControlTenant::TerminalOnly);

        let response = handle_request(ControlRequest::WindowList, &ctx).await;

        match response {
            ControlResponse::Ok { message } => {
                let rows: Value = serde_json::from_str(&message).expect("rows JSON");
                assert_eq!(rows, serde_json::json!([]));
            }
            other => panic!("unexpected non-ok response: {other:?}"),
        }
    }

    #[tokio::test]
    async fn open_term_new_on_a_terminal_tenant_opens_without_workspace() {
        // `cs terminal new` (no path) must WORK on a standalone terminal
        // window: it's window routing, not a workspace op. A live /ws
        // subscriber stands in for the connected SPA window so
        // send_window_command succeeds.
        let workspace_cell: Arc<RwLock<Option<WorkspaceCell>>> = Arc::new(RwLock::new(None));
        let ctx = test_ctx(workspace_cell, ControlTenant::TerminalOnly);
        let _window = ctx
            .session_registry
            .join("terminal-win-0", true, None)
            .guard;
        let mut rx = ctx.events_tx.subscribe();

        let response = handle_request(
            ControlRequest::OpenTermNew {
                focus: false,
                window_id: "terminal-win-0".into(),
                path: None,
                tab_name: None,
                tab_group: None,
                command: Some("./run-my-agent.sh".into()),
                env: [("CHAN_AGENT".into(), "codex".into())].into(),
                destination: Some(TabDestination {
                    pane_id: Some("pane-2".into()),
                    side: Some(chan_shell::PaneSide::B),
                }),
            },
            &ctx,
        )
        .await;

        match response {
            ControlResponse::Ok { message } => assert_eq!(message, "terminal request queued"),
            other => panic!("unexpected non-ok response: {other:?}"),
        }
        // The window command was broadcast to the (stand-in) connected window.
        let frame = rx.try_recv().expect("window command broadcast");
        assert!(frame.contains("open_term_new"), "frame: {frame}");
        assert!(frame.contains("terminal-win-0"), "frame: {frame}");
        let frame: Value = serde_json::from_str(&frame).expect("window command json");
        assert_eq!(frame["destination"]["pane_id"], "pane-2");
        assert_eq!(frame["destination"]["side"], "b");
        assert_eq!(frame["spawn_command"], "./run-my-agent.sh");
        assert_eq!(frame["env"]["CHAN_AGENT"], "codex");
    }

    #[tokio::test]
    async fn open_term_new_with_path_on_a_terminal_tenant_rejects() {
        // This standalone terminal serves no filesystem for resolving PATH. Reject with the pinned message instead of silently dropping the requested cwd.
        let workspace_cell: Arc<RwLock<Option<WorkspaceCell>>> = Arc::new(RwLock::new(None));
        let ctx = test_ctx(workspace_cell, ControlTenant::TerminalOnly);

        let response = handle_request(
            ControlRequest::OpenTermNew {
                focus: false,
                window_id: "terminal-win-0".into(),
                path: Some(std::path::PathBuf::from("notes")),
                tab_name: None,
                tab_group: None,
                command: None,
                env: BTreeMap::new(),
                destination: None,
            },
            &ctx,
        )
        .await;

        match response {
            ControlResponse::Error { message } => {
                assert!(
                    message
                        .contains("cs terminal new PATH is only available in a workspace window or a standalone terminal whose host serves a filesystem"),
                    "{message}"
                );
                assert!(
                    message.contains("this is a standalone terminal"),
                    "{message}"
                );
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
    }

    #[tokio::test]
    async fn queued_opener_requires_the_exact_target_window() {
        let workspace_cell: Arc<RwLock<Option<WorkspaceCell>>> = Arc::new(RwLock::new(None));
        let ctx = test_ctx(workspace_cell, ControlTenant::TerminalOnly);
        let _other = ctx.session_registry.join("window-other", true, None).guard;
        let mut rx = ctx.events_tx.subscribe();

        let response = handle_request(
            ControlRequest::OpenDashboard {
                focus: false,
                window_id: "window-offline".into(),
                carousel_index: None,
                carousel_off: false,
                destination: Some(TabDestination {
                    pane_id: Some("pane-2".into()),
                    side: Some(chan_shell::PaneSide::B),
                }),
            },
            &ctx,
        )
        .await;

        match response {
            ControlResponse::Error { message } => {
                assert!(message.contains("window-offline"), "{message}");
                assert!(message.contains("not connected"), "{message}");
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "another connected window must not make the target deliverable"
        );
    }

    #[test]
    fn open_path_refusing_missing_creates_nothing() {
        let cfg = private_tempdir().expect("config dir");
        let root = private_tempdir().expect("workspace root");
        let lib =
            chan_workspace::Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path())
            .expect("register workspace");
        let workspace = lib.open_workspace(root.path()).expect("open workspace");
        let self_writes = crate::self_writes::SelfWrites::new();
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");

        let err = open_path(
            &workspace,
            &self_writes,
            "window-a",
            &root.path().join("fresh.md"),
            None,
            false,
            chan_library::MissingPath::Refuse,
            &session_registry,
            &tx,
        )
        .expect_err("a missing path is refused");

        assert!(err.starts_with("cannot open fresh.md:"), "{err}");
        assert!(!workspace.exists("fresh.md"), "nothing created");
        assert!(rx.try_recv().is_err(), "no window command may queue");
    }

    #[test]
    fn open_path_creates_markdown_and_broadcasts_window_command() {
        let cfg = private_tempdir().expect("config dir");
        let root = private_tempdir().expect("workspace root");
        std::fs::create_dir_all(root.path().join("notes")).expect("notes dir");
        let lib =
            chan_workspace::Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path())
            .expect("register workspace");
        let workspace = lib.open_workspace(root.path()).expect("open workspace");
        let self_writes = crate::self_writes::SelfWrites::new();
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");

        let message = open_path(
            &workspace,
            &self_writes,
            "window-a",
            &root.path().join("notes/new.md"),
            Some(TabDestination {
                pane_id: Some("pane-2".into()),
                side: Some(chan_shell::PaneSide::B),
            }),
            false,
            chan_library::MissingPath::Create,
            &session_registry,
            &tx,
        )
        .expect("open path");

        assert!(message.contains("notes/new.md"));
        assert!(workspace.exists("notes/new.md"));
        let frame: Value = serde_json::from_str(&rx.try_recv().expect("window command"))
            .expect("window command json");
        assert_eq!(frame["type"], "window_command");
        assert_eq!(frame["window_id"], "window-a");
        assert_eq!(frame["command"], "open_file");
        assert_eq!(frame["focus"], false);
        assert_eq!(frame["path"], "notes/new.md");
        assert_eq!(frame["destination"]["pane_id"], "pane-2");
        assert_eq!(frame["destination"]["side"], "b");
    }

    #[test]
    fn open_path_notes_the_window_it_opens_into() {
        let cfg = private_tempdir().expect("config dir");
        let root = private_tempdir().expect("workspace root");
        std::fs::create_dir_all(root.path().join("notes")).expect("notes dir");
        let lib =
            chan_workspace::Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path())
            .expect("register workspace");
        let workspace = lib.open_workspace(root.path()).expect("open workspace");
        let self_writes = crate::self_writes::SelfWrites::new();
        let (tx, _rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");

        open_path(
            &workspace,
            &self_writes,
            "window-a",
            &root.path().join("notes/new.md"),
            None,
            false,
            chan_library::MissingPath::Create,
            &session_registry,
            &tx,
        )
        .expect("open path");
        assert_eq!(
            self_writes.origin("notes/new.md"),
            crate::self_writes::SelfWriteOrigin::Window("window-a".into()),
            "the note did not carry the window it opened into"
        );
    }

    #[test]
    fn open_path_forwards_explicit_focus_to_the_file_frame() {
        let (_cfg, root, workspace) = test_workspace();
        std::fs::write(root.path().join("note.md"), "hello").expect("note");
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");
        open_path(
            &workspace,
            &crate::self_writes::SelfWrites::new(),
            "window-a",
            &root.path().join("note.md"),
            None,
            true,
            chan_library::MissingPath::Refuse,
            &session_registry,
            &tx,
        )
        .expect("open path");
        let frame: Value = serde_json::from_str(&rx.try_recv().expect("frame")).expect("json");
        assert_eq!(frame["command"], "open_file");
        assert_eq!(frame["focus"], true);
    }

    #[test]
    fn open_path_keeps_focus_for_each_file_class() {
        let (_cfg, root, workspace) = test_workspace();
        let dir = root.path().join("notes");
        std::fs::create_dir(&dir).expect("dir");
        let text = root.path().join("note.md");
        std::fs::write(&text, "hello").expect("text");
        let image = root.path().join("photo.png");
        std::fs::write(&image, b"\x89PNG\r\n\x1a\n").expect("image");
        let (tx, mut rx) = broadcast::channel(8);
        let (sessions, _guard) = live_window("window-a");
        let writes = crate::self_writes::SelfWrites::new();
        for focus in [false, true] {
            let missing = root.path().join(format!("fresh-{focus}.md"));
            for (path, command) in [
                (root.path(), "open_browser"),
                (dir.as_path(), "open_browser"),
                (text.as_path(), "open_file"),
                (image.as_path(), "open_browser"),
                (missing.as_path(), "open_file"),
            ] {
                open_path(
                    &workspace,
                    &writes,
                    "window-a",
                    path,
                    None,
                    focus,
                    chan_library::MissingPath::Create,
                    &sessions,
                    &tx,
                )
                .expect("open");
                let frame: Value =
                    serde_json::from_str(&rx.try_recv().expect("frame")).expect("json");
                assert_eq!(frame["command"], command, "{}: {frame}", path.display());
                assert_eq!(frame["focus"], focus, "{}: {frame}", path.display());
            }
        }
    }

    #[test]
    fn open_path_enters_existing_directory() {
        let cfg = private_tempdir().expect("config dir");
        let root = private_tempdir().expect("workspace root");
        std::fs::create_dir_all(root.path().join("notes/sub")).expect("sub dir");
        let lib =
            chan_workspace::Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path())
            .expect("register workspace");
        let workspace = lib.open_workspace(root.path()).expect("open workspace");
        let self_writes = crate::self_writes::SelfWrites::new();
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");

        let message = open_path(
            &workspace,
            &self_writes,
            "window-a",
            &root.path().join("notes/sub"),
            None,
            false,
            chan_library::MissingPath::Create,
            &session_registry,
            &tx,
        )
        .expect("open path");

        assert!(message.contains("notes/sub"));
        let frame: Value = serde_json::from_str(&rx.try_recv().expect("window command"))
            .expect("window command json");
        assert_eq!(frame["type"], "window_command");
        assert_eq!(frame["window_id"], "window-a");
        assert_eq!(frame["command"], "open_browser");
        assert_eq!(frame["path"], "notes/sub");
        assert_eq!(frame["select"], Value::Null);
        assert_eq!(frame["enter"], true);
    }

    /// An existing plaintext file with a non-`.md` extension opens in the
    /// editor because the content-aware gate admits text independently of its
    /// extension.
    #[test]
    fn open_path_opens_existing_text_file() {
        let cfg = private_tempdir().expect("config dir");
        let root = private_tempdir().expect("workspace root");
        std::fs::write(root.path().join("notes.txt"), b"plain text\n").expect("seed txt");
        let lib =
            chan_workspace::Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path())
            .expect("register workspace");
        let workspace = lib.open_workspace(root.path()).expect("open workspace");
        let self_writes = crate::self_writes::SelfWrites::new();
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");

        let message = open_path(
            &workspace,
            &self_writes,
            "window-a",
            &root.path().join("notes.txt"),
            None,
            false,
            chan_library::MissingPath::Create,
            &session_registry,
            &tx,
        )
        .expect("open path");

        assert!(message.contains("notes.txt"));
        let frame: Value = serde_json::from_str(&rx.try_recv().expect("window command"))
            .expect("window command json");
        assert_eq!(frame["command"], "open_file");
        assert_eq!(frame["path"], "notes.txt");
    }

    /// An extensionless file whose CONTENT sniffs as text opens too: the gate
    /// peeks the bytes, it is not extension-only. Proves the content peek.
    #[test]
    fn open_path_opens_extensionless_text_by_content_sniff() {
        let cfg = private_tempdir().expect("config dir");
        let root = private_tempdir().expect("workspace root");
        std::fs::write(root.path().join("LICENSE"), b"All rights reserved.\n").expect("seed file");
        let lib =
            chan_workspace::Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path())
            .expect("register workspace");
        let workspace = lib.open_workspace(root.path()).expect("open workspace");
        let self_writes = crate::self_writes::SelfWrites::new();
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");

        let message = open_path(
            &workspace,
            &self_writes,
            "window-a",
            &root.path().join("LICENSE"),
            None,
            false,
            chan_library::MissingPath::Create,
            &session_registry,
            &tx,
        )
        .expect("open path");

        assert!(message.contains("LICENSE"));
        let frame: Value = serde_json::from_str(&rx.try_recv().expect("window command"))
            .expect("window command json");
        assert_eq!(frame["command"], "open_file");
        assert_eq!(frame["path"], "LICENSE");
    }

    /// An existing binary file is revealed in its parent directory.
    #[test]
    fn open_path_reveals_binary_file() {
        let cfg = private_tempdir().expect("config dir");
        let root = private_tempdir().expect("workspace root");
        std::fs::create_dir_all(root.path().join("media")).expect("media dir");
        std::fs::write(root.path().join("media/data.bin"), [0u8, 1, 2, 3]).expect("seed binary");
        let lib =
            chan_workspace::Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path())
            .expect("register workspace");
        let workspace = lib.open_workspace(root.path()).expect("open workspace");
        let self_writes = crate::self_writes::SelfWrites::new();
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");

        let message = open_path(
            &workspace,
            &self_writes,
            "window-a",
            &root.path().join("media/data.bin"),
            Some(TabDestination {
                pane_id: Some("pane-2".into()),
                side: Some(chan_shell::PaneSide::B),
            }),
            false,
            chan_library::MissingPath::Create,
            &session_registry,
            &tx,
        )
        .expect("open path");

        assert!(message.contains("media/data.bin"));
        let frame: Value = serde_json::from_str(&rx.try_recv().expect("window command"))
            .expect("window command json");
        assert_eq!(frame["command"], "open_browser");
        assert_eq!(frame["path"], "media");
        assert_eq!(frame["select"], "media/data.bin");
        assert!(frame.get("enter").is_none());
        assert_eq!(frame["destination"]["pane_id"], "pane-2");
        assert_eq!(frame["destination"]["side"], "b");
    }

    /// A nonexistent path (any plaintext name, not just `.md`) is created empty
    /// and opened in the editor.
    #[test]
    fn open_path_creates_nonexistent_plaintext() {
        let cfg = private_tempdir().expect("config dir");
        let root = private_tempdir().expect("workspace root");
        std::fs::create_dir_all(root.path().join("notes")).expect("notes dir");
        let lib =
            chan_workspace::Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path())
            .expect("register workspace");
        let workspace = lib.open_workspace(root.path()).expect("open workspace");
        let self_writes = crate::self_writes::SelfWrites::new();
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");

        let message = open_path(
            &workspace,
            &self_writes,
            "window-a",
            &root.path().join("notes/foo.log"),
            None,
            false,
            chan_library::MissingPath::Create,
            &session_registry,
            &tx,
        )
        .expect("open path");

        assert!(message.contains("notes/foo.log"));
        assert!(workspace.exists("notes/foo.log"));
        assert_eq!(workspace.read_text("notes/foo.log").expect("read"), "");
        let frame: Value = serde_json::from_str(&rx.try_recv().expect("window command"))
            .expect("window command json");
        assert_eq!(frame["command"], "open_file");
        assert_eq!(frame["path"], "notes/foo.log");
    }

    fn test_workspace() -> (tempfile::TempDir, tempfile::TempDir, Arc<Workspace>) {
        let cfg = private_tempdir().expect("config dir");
        let root = private_tempdir().expect("workspace root");
        let lib =
            chan_workspace::Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path())
            .expect("register workspace");
        let workspace = lib.open_workspace(root.path()).expect("open workspace");
        (cfg, root, workspace)
    }

    fn live_window(
        window_id: &str,
    ) -> (Arc<SessionRegistry>, crate::session_presence::SessionGuard) {
        let registry = Arc::new(SessionRegistry::new());
        let guard = registry.join(window_id, true, None).guard;
        (registry, guard)
    }

    pub(super) fn empty_registry() -> (tempfile::TempDir, TerminalRegistry) {
        registry_under(crate::config::TerminalConfig::default())
    }

    /// `empty_registry` with program status on, for the tests of that
    /// feature: it is off unless a config says otherwise.
    #[cfg(unix)]
    pub(super) fn status_registry() -> (tempfile::TempDir, TerminalRegistry) {
        use crate::config::TerminalConfig;
        registry_under(TerminalConfig {
            program_status: true,
            ..TerminalConfig::default()
        })
    }

    fn registry_under(
        terminal: crate::config::TerminalConfig,
    ) -> (tempfile::TempDir, TerminalRegistry) {
        use crate::terminal_sessions::RegistryConfig;
        let root = private_tempdir().expect("workspace root");
        let registry = TerminalRegistry::new(RegistryConfig {
            workspace_root: root.path().to_path_buf(),
            mcp_socket_path: None,
            control_socket: chan_library::terminal_sessions::ControlSocketEnv::None,
            terminal,
        });
        (root, registry)
    }

    #[test]
    fn open_graph_focus_is_forwarded_for_a_directory() {
        let (_cfg, root, workspace) = test_workspace();
        std::fs::create_dir_all(root.path().join("notes/sub")).expect("sub dir");
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");

        let message = open_graph(
            &workspace,
            "window-a",
            Some(&root.path().join("notes/sub")),
            None,
            true,
            &session_registry,
            &tx,
        )
        .expect("open graph");

        assert!(message.contains("notes/sub"));
        let frame: Value = serde_json::from_str(&rx.try_recv().expect("window command"))
            .expect("window command json");
        assert_eq!(frame["command"], "open_graph");
        assert_eq!(frame["path"], "notes/sub");
        assert_eq!(frame["is_dir"], true);
        assert_eq!(frame["focus"], true);
    }

    #[test]
    fn open_graph_without_a_path_targets_the_whole_graph() {
        let (_cfg, _root, workspace) = test_workspace();
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");

        open_graph(
            &workspace,
            "window-a",
            None,
            None,
            false,
            &session_registry,
            &tx,
        )
        .expect("open graph");

        let frame: Value = serde_json::from_str(&rx.try_recv().expect("window command"))
            .expect("window command json");
        assert_eq!(frame["command"], "open_graph");
        assert_eq!(frame["path"], Value::Null);
        assert_eq!(frame["is_dir"], false);
    }

    #[test]
    fn open_graph_link_focus_is_forwarded() {
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");
        let link = "chan://graph?s=dir%3Acrates%2Fchan-tunnel-proto%2Fsrc&m=s&f=2ltmaifds&n=crates%2Fchan-tunnel-proto%2Fsrc%2Fh2_duplex.rs";

        let message = open_graph_link("window-a", link, None, true, &session_registry, &tx)
            .expect("open graph link");

        assert_eq!(message, "graph link request queued");
        let frame: Value = serde_json::from_str(&rx.try_recv().expect("window command"))
            .expect("window command json");
        assert_eq!(frame["command"], "open_graph_link");
        assert_eq!(frame["link"], link);
        assert_eq!(frame["focus"], true);
    }

    #[test]
    fn open_term_new_focus_is_forwarded_with_parent_directory_for_a_file() {
        let (_cfg, root, workspace) = test_workspace();
        std::fs::create_dir_all(root.path().join("notes")).expect("notes dir");
        std::fs::write(root.path().join("notes/today.md"), "x").expect("write file");
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");

        open_term_new(
            &workspace,
            "window-a",
            Some(&root.path().join("notes/today.md")),
            TerminalOpenSpec {
                focus: true,
                tab_name: Some("build".into()),
                tab_group: Some("foobar".into()),
                command: Some("codex".into()),
                env: [("MODE".into(), "review".into())].into(),
                destination: None,
            },
            &session_registry,
            &tx,
        )
        .expect("open term new");

        let frame: Value = serde_json::from_str(&rx.try_recv().expect("window command"))
            .expect("window command json");
        assert_eq!(frame["command"], "open_term_new");
        assert_eq!(frame["cwd"], "notes");
        assert_eq!(frame["tab_name"], "build");
        assert_eq!(frame["tab_group"], "foobar");
        assert_eq!(frame["spawn_command"], "codex");
        assert_eq!(frame["env"]["MODE"], "review");
        assert_eq!(frame["focus"], true);
    }

    #[test]
    fn open_dashboard_focus_is_forwarded_with_carousel_index() {
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");

        open_dashboard(
            "window-a",
            Some(2),
            false,
            None,
            true,
            &session_registry,
            &tx,
        )
        .expect("open dashboard");

        let frame: Value = serde_json::from_str(&rx.try_recv().expect("window command"))
            .expect("window command json");
        assert_eq!(frame["command"], "open_dashboard");
        assert_eq!(frame["carousel_index"], 2);
        assert_eq!(frame["focus"], true);
        // carousel_off omitted from the wire when false (is_false skip).
        assert_eq!(frame["carousel_off"], Value::Null);
    }

    #[test]
    fn open_dashboard_carries_carousel_off_when_set() {
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");

        open_dashboard("window-a", None, true, None, false, &session_registry, &tx)
            .expect("open dashboard");

        let frame: Value = serde_json::from_str(&rx.try_recv().expect("window command"))
            .expect("window command json");
        assert_eq!(frame["command"], "open_dashboard");
        assert_eq!(frame["carousel_off"], true);
    }

    #[test]
    fn term_write_requires_a_selector() {
        let (_root, registry) = empty_registry();
        let err = term_write(&registry, None, None, "ls", None).expect_err("no selector");
        assert!(err.contains("selector"), "got: {err}");
    }

    #[test]
    fn term_write_reports_no_match_on_an_empty_registry() {
        let (_root, registry) = empty_registry();
        let err = term_write(&registry, Some("nope"), None, "ls", None).expect_err("no match");
        assert!(err.contains("no live terminal session"), "got: {err}");
    }

    /// A registry holding one live PTY session per requested tab name, all in
    /// `group`. The handles are returned so the sessions stay attached for the
    /// life of the test.
    fn registry_with_sessions(
        names: &[&str],
        group: &str,
    ) -> (
        tempfile::TempDir,
        TerminalRegistry,
        Vec<crate::terminal_sessions::AttachHandle>,
    ) {
        use crate::terminal_sessions::CreateOptions;
        let (root, registry) = empty_registry();
        let handles = names
            .iter()
            .map(|name| {
                registry
                    .create(CreateOptions {
                        size: portable_pty::PtySize {
                            rows: 24,
                            cols: 80,
                            pixel_width: 0,
                            pixel_height: 0,
                        },
                        tab_name: Some((*name).to_string()),
                        tab_group: Some(group.to_string()),
                        window_id: Some("window-test".into()),
                        mcp_env: false,
                        cwd: None,
                        command: None,
                        env: Default::default(),
                        profile: None,
                    })
                    .expect("spawn pty")
            })
            .collect();
        (root, registry, handles)
    }

    #[test]
    fn term_write_reports_the_position_for_a_single_target() {
        let (_root, registry, _handles) = registry_with_sessions(&["Solo"], "probe");
        assert_eq!(
            term_write(&registry, Some("Solo"), None, "first", None),
            Ok("queued at position 1".to_string())
        );
        assert_eq!(
            term_write(&registry, Some("Solo"), None, "second", None),
            Ok("queued at position 2".to_string()),
            "the position counts pending messages"
        );
    }

    #[test]
    fn term_write_refuses_an_oversized_direct_control_body() {
        let (_root, registry, _handles) = registry_with_sessions(&["Solo"], "probe");
        let error = term_write(
            &registry,
            Some("Solo"),
            None,
            &"x".repeat(MAX_TERMINAL_WRITE_BYTES + 1),
            None,
        )
        .expect_err("oversized body");
        assert!(error.contains("max 4096 bytes"), "{error}");
        assert!(error.contains("file"), "{error}");

        assert_eq!(
            term_write(
                &registry,
                Some("Solo"),
                None,
                &"x".repeat(MAX_TERMINAL_WRITE_BYTES),
                None,
            ),
            Ok("queued at position 1".to_string())
        );
    }

    #[test]
    fn term_write_fans_out_to_a_group_without_a_position() {
        let (_root, registry, _handles) = registry_with_sessions(&["A", "B"], "fanout");
        assert_eq!(
            term_write(&registry, None, Some("fanout"), "poke", None),
            Ok("queued to 2 terminal session(s)".to_string()),
            "a multi-target write has no single position to report"
        );
        // The name axis still narrows the group to one target.
        assert_eq!(
            term_write(&registry, Some("A"), Some("fanout"), "poke", None),
            Ok("queued at position 2".to_string())
        );
    }

    #[test]
    fn term_write_reports_the_queue_cap_and_drops_nothing_silently() {
        let (_root, registry, _handles) = registry_with_sessions(&["Full"], "cap");
        for position in 1..=WRITE_QUEUE_CAP_MSG {
            assert_eq!(
                term_write(&registry, Some("Full"), None, "poke", None),
                Ok(format!("queued at position {position}"))
            );
        }
        let err = term_write(&registry, Some("Full"), None, "poke", None).expect_err("at cap");
        assert!(err.contains("queue cap"), "got: {err}");
        assert!(err.contains("nothing queued"), "got: {err}");
    }

    #[test]
    fn term_scrollback_requires_a_tab_name() {
        let (_root, registry) = empty_registry();
        let err = term_scrollback(&registry, "   ").expect_err("blank name");
        assert!(err.contains("needs a tab name"), "got: {err}");
    }

    #[test]
    fn term_scrollback_reports_no_match_on_an_empty_registry() {
        let (_root, registry) = empty_registry();
        let err = term_scrollback(&registry, "@@Nope").expect_err("no match");
        assert!(err.contains("no live terminal session"), "got: {err}");
    }

    #[test]
    fn resolve_pane_window_prefers_window_id_then_resolves_tab_name() {
        let (_root, registry) = empty_registry();
        let registry = Arc::new(registry);
        // An explicit window_id wins outright (no registry lookup).
        assert_eq!(
            resolve_pane_window(Some("win-x".into()), None, Some(&registry)).unwrap(),
            "win-x"
        );
        // Neither a window_id nor a tab_name -> a clear "need a target" error.
        assert!(resolve_pane_window(None, None, Some(&registry)).is_err());
        // A tab selector that matches no live window -> error.
        assert!(resolve_pane_window(None, Some("@@Nope"), Some(&registry)).is_err());
        // A session bound to a window, owning a tab: --tab-name resolves it.
        let _h = registry
            .create(CreateOptions {
                size: PtySize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: Some("@@Alice".into()),
                tab_group: None,
                window_id: Some("win-b".into()),
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .expect("spawn session");
        assert_eq!(
            resolve_pane_window(None, Some("@@Alice"), Some(&registry)).unwrap(),
            "win-b"
        );
    }

    #[test]
    fn term_list_has_no_groups_without_sessions() {
        let (_root, registry) = empty_registry();
        let json = term_list(&registry, &[]).expect("term list");
        let value: Value = serde_json::from_str(&json).expect("json");
        assert_eq!(value["groups"], serde_json::json!({}));
    }

    #[cfg(unix)]
    #[test]
    fn term_list_reports_program_snapshot_from_terminal_output() {
        let (_root, registry) = status_registry();
        let handle = registry
            .create(CreateOptions {
                size: PtySize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: Some("status".into()),
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: Some("read -r line".into()),
                env: Default::default(),
                profile: None,
            })
            .expect("spawn");
        assert!(registry.inject_output(handle.id(), b"\x1b]7501;state=done:msg=dGV4dA==\x07"));
        let mut snapshot = handle.program_status();
        let expected = serde_json::to_value(&**snapshot.borrow_and_update()).expect("snapshot");
        let value: Value =
            serde_json::from_str(&term_list(&registry, &[]).expect("list")).expect("JSON");
        let row = &value["groups"]["default"][0];
        assert_eq!(
            row["program_status"], expected,
            "list preserves full program value"
        );
        assert_eq!(
            row["window_status"], "none",
            "window status keeps its meaning"
        );
        handle.set_focused(true);
        let value: Value =
            serde_json::from_str(&term_list(&registry, &[]).expect("list")).expect("JSON");
        assert_eq!(
            value["groups"]["default"][0]["program_status"]["records"][0]["seen"],
            true
        );
        registry.close(handle.id(), crate::terminal_sessions::CloseReason::Explicit);
        registry.remove(handle.id());
    }

    #[test]
    fn term_list_reports_live_pane_side_placement() {
        let (_root, registry) = empty_registry();
        let handle = registry
            .create(CreateOptions {
                size: PtySize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: Some("placed".into()),
                tab_group: None,
                window_id: Some("win-2".into()),
                mcp_env: false,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .expect("spawn session");
        registry
            .update_live_metadata(handle.id(), "renamed".into(), Some("default".into()))
            .expect("rename live metadata");
        assert!(registry.update_session_layout(
            handle.id(),
            Some("pane-4".into()),
            Some(chan_shell::PaneSide::B),
            Some("tab-7".into()),
        ));

        let json = term_list(&registry, &[]).expect("term list");
        let value: Value = serde_json::from_str(&json).expect("json");
        let row = &value["groups"]["default"][0];
        assert_eq!(row["name"], "renamed");
        assert_eq!(row["spawn_name"], "placed");
        assert_eq!(row["pane"], "pane-4");
        assert_eq!(row["side"], "b");
        assert_eq!(row["tab"], "tab-7");
    }

    fn window_record(
        window_id: &str,
        kind: crate::WindowKind,
        connected: bool,
        control: bool,
    ) -> WindowRecord {
        WindowRecord {
            window_id: window_id.into(),
            library_id: "local".into(),
            kind,
            title: String::new(),
            ordinal: 1,
            label: String::new(),
            workspace_path: None,
            prefix: String::new(),
            token: String::new(),
            persisted: true,
            connected,
            holders: None,
            active_transfer: false,
            control,
            tmux: None,
            hidden: false,
            origin: crate::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        }
    }

    #[test]
    fn term_list_reports_the_pending_queue_depth() {
        // The only way to watch a drain from outside a browser: the SPA badge
        // reads the same logical message count off the WS `queue` frame.
        let (_root, registry, _handles) = registry_with_sessions(&["Watched"], "depth");
        let depth_of = |raw: &str| -> u64 {
            let value: Value = serde_json::from_str(raw).expect("json");
            value["groups"]["depth"][0]["queue_depth"]
                .as_u64()
                .expect("queue_depth")
        };
        assert_eq!(depth_of(&term_list(&registry, &[]).expect("term list")), 0);
        term_write(&registry, Some("Watched"), None, "poke", None).expect("queued");
        term_write(&registry, Some("Watched"), None, "poke", None).expect("queued");
        assert_eq!(depth_of(&term_list(&registry, &[]).expect("term list")), 2);
    }

    #[test]
    fn term_list_exposes_the_derived_agent_per_session() {
        // The discovery half of the submit-chord authority: a sender reads
        // the target's agent off the list instead of guessing it. CHAN_AGENT
        // in the spawn env names the agent without spawning a real agent CLI.
        let (_root, registry) = empty_registry();
        use crate::terminal_sessions::CreateOptions;
        for (name, agent_env) in [("poked", Some("codex")), ("plain", None)] {
            registry
                .create(CreateOptions {
                    size: portable_pty::PtySize {
                        rows: 24,
                        cols: 80,
                        pixel_width: 0,
                        pixel_height: 0,
                    },
                    tab_name: Some((*name).to_string()),
                    tab_group: None,
                    window_id: None,
                    mcp_env: false,
                    cwd: None,
                    command: None,
                    env: agent_env
                        .map(|a| [("CHAN_AGENT".to_string(), a.to_string())].into())
                        .unwrap_or_default(),
                    profile: None,
                })
                .expect("spawn session");
        }
        let json = term_list(&registry, &[]).expect("term list");
        let value: Value = serde_json::from_str(&json).expect("json");
        let entries = value["groups"]["default"]
            .as_array()
            .expect("default group");
        let agent_of = |n: &str| {
            entries
                .iter()
                .find(|e| e["name"] == n)
                .unwrap_or_else(|| panic!("entry {n} missing: {value}"))["agent"]
                .clone()
        };
        assert_eq!(agent_of("poked"), serde_json::json!("codex"));
        assert_eq!(agent_of("plain"), serde_json::json!(null));
    }

    #[test]
    fn term_write_reports_a_submit_divergence_in_the_ack() {
        // The authority half's visible edge: when the sender's --submit agent
        // is not what the target runs, the ack says what was applied; a
        // matching request stays a bare "queued at position N".
        let (_root, registry) = empty_registry();
        use crate::terminal_sessions::CreateOptions;
        let spawn = |name: &str, agent_env: Option<&str>| {
            registry
                .create(CreateOptions {
                    size: portable_pty::PtySize {
                        rows: 24,
                        cols: 80,
                        pixel_width: 0,
                        pixel_height: 0,
                    },
                    tab_name: Some(name.to_string()),
                    tab_group: None,
                    window_id: None,
                    mcp_env: false,
                    cwd: None,
                    command: None,
                    env: agent_env
                        .map(|a| [("CHAN_AGENT".to_string(), a.to_string())].into())
                        .unwrap_or_default(),
                    profile: None,
                })
                .expect("spawn session")
        };
        spawn("Watched", Some("codex"));
        spawn("Sh", None);

        let reply = term_write(
            &registry,
            Some("Watched"),
            None,
            "poke",
            Some(SubmitAgent::Claude),
        )
        .expect("queued");
        assert_eq!(
            reply,
            "queued at position 1; Watched was spawned as codex: the claude chord was applied as requested"
        );

        let reply = term_write(
            &registry,
            Some("Watched"),
            None,
            "poke",
            Some(SubmitAgent::Codex),
        )
        .expect("queued");
        assert_eq!(reply, "queued at position 2", "a match adds no note");

        let reply = term_write(
            &registry,
            Some("Sh"),
            None,
            "poke",
            Some(SubmitAgent::Claude),
        )
        .expect("queued");
        assert_eq!(
            reply,
            "queued at position 1; Sh derives no agent: the claude chord was applied as requested",
            "a target deriving nothing is still encoded for, and the ack says so"
        );
    }

    // The sender's agent is always encodable, so this path answers Ok even
    // when a target derives nothing and never answers
    // `ControlResponse::SubmitRefused`.
    #[test]
    fn term_write_answers_ok_and_names_every_disagreement() {
        let (_root, registry) = empty_registry();
        use crate::terminal_sessions::CreateOptions;
        let spawn = |name: &str, agent_env: Option<&str>, group: Option<&str>| {
            registry
                .create(CreateOptions {
                    size: portable_pty::PtySize {
                        rows: 24,
                        cols: 80,
                        pixel_width: 0,
                        pixel_height: 0,
                    },
                    tab_name: Some(name.to_string()),
                    tab_group: group.map(str::to_string),
                    window_id: None,
                    mcp_env: false,
                    cwd: None,
                    command: None,
                    env: agent_env
                        .map(|a| [("CHAN_AGENT".to_string(), a.to_string())].into())
                        .unwrap_or_default(),
                    profile: None,
                })
                .expect("spawn session")
        };
        spawn("@@A", Some("claude"), Some("team"));
        spawn("@@B", Some("codex"), Some("team"));
        spawn("@@C", None, Some("team"));

        let response = term_write_response(
            &registry,
            None,
            Some("team"),
            "poke",
            Some(SubmitAgent::Claude),
        );
        match response {
            ControlResponse::Ok { message } => assert_eq!(
                message,
                "queued to 3 terminal session(s); @@B was spawned as codex: the claude chord was applied as requested; @@C derives no agent: the claude chord was applied as requested",
                "one chord for the whole group, with both disagreeing members named"
            ),
            other => panic!("expected Ok, got {other:?}"),
        }

        assert!(matches!(
            term_write_response(
                &registry,
                Some("@@B"),
                None,
                "poke",
                Some(SubmitAgent::Claude),
            ),
            ControlResponse::Ok { .. }
        ));
        assert!(matches!(
            term_write_response(
                &registry,
                Some("@@A"),
                None,
                "poke",
                Some(SubmitAgent::Claude),
            ),
            ControlResponse::Ok { .. }
        ));
    }

    #[test]
    fn term_list_carries_window_kind_and_status() {
        let (_root, registry) = empty_registry();
        // A session in an alive workspace window, one in an offline standalone
        // terminal window, one whose window row is gone (orphaned), and a
        // windowless headless session.
        for (name, win) in [
            ("alive", Some("win-alive")),
            ("offline", Some("win-offline")),
            ("ghost", Some("win-gone")),
            ("headless", None),
        ] {
            registry
                .create(CreateOptions {
                    size: PtySize {
                        cols: 80,
                        rows: 24,
                        pixel_width: 0,
                        pixel_height: 0,
                    },
                    tab_name: Some(name.into()),
                    tab_group: None,
                    window_id: win.map(str::to_string),
                    mcp_env: false,
                    cwd: None,
                    command: None,
                    env: Default::default(),
                    profile: None,
                })
                .expect("spawn session");
        }
        let records = [
            window_record("win-alive", crate::WindowKind::Workspace, true, false),
            window_record("win-offline", crate::WindowKind::Terminal, false, false),
        ];
        let json = term_list(&registry, &records).expect("term list");
        let value: Value = serde_json::from_str(&json).expect("json");
        let entries = value["groups"]["default"]
            .as_array()
            .expect("default group")
            .clone();
        let entry = |n: &str| {
            entries
                .iter()
                .find(|e| e["name"] == n)
                .unwrap_or_else(|| panic!("entry {n} missing: {value}"))
                .clone()
        };
        let alive = entry("alive");
        assert_eq!(alive["window"], "win-alive");
        assert_eq!(alive["window_kind"], "workspace");
        assert_eq!(alive["window_status"], "alive");
        let offline = entry("offline");
        assert_eq!(offline["window_kind"], "standalone-terminal");
        assert_eq!(offline["window_status"], "offline");
        let ghost = entry("ghost");
        assert_eq!(ghost["window"], "win-gone");
        assert_eq!(ghost["window_kind"], "orphaned");
        assert_eq!(ghost["window_status"], "orphaned");
        let headless = entry("headless");
        assert_eq!(headless["window"], Value::Null);
        assert_eq!(headless["window_kind"], "none");
    }

    /// A host stub for the `cs window rm` guard and the `cs tunnel` handler: a
    /// fixed live-terminal count, a flag recording whether the authoritative
    /// discard ran, and a real tunnel registry (the tunnel tests attach to it
    /// exactly as the WebSocket routes do).
    pub(crate) struct FakeHost {
        live: usize,
        discarded: std::sync::atomic::AtomicBool,
        control: std::sync::Mutex<Option<ControlHandle>>,
        pub(super) tunnels: Arc<chan_revtunnel::server::TunnelRegistry>,
        hosts_tunnels: bool,
        /// What `open_outside_workspace` answers: `None` stands for a host
        /// with no filesystem surface to route to.
        outside: Option<(String, String, bool, Option<String>)>,
        open_in_browser: Option<(String, String)>,
        open_requests: std::sync::Mutex<Vec<(PathBuf, String)>>,
        open_focus: std::sync::Mutex<Vec<bool>>,
        /// What each open asked the resolving tenant to do with a missing path.
        open_missing: std::sync::Mutex<Vec<chan_library::MissingPath>>,
        refuse_open: std::sync::atomic::AtomicBool,
        /// The live-terminal count a close and a removal are refused for:
        /// `None` stands for a host with nothing to refuse them over.
        teardown_refusal: Option<usize>,
        /// The window records the host lists.
        rows: Vec<WindowRecord>,
        /// What a discard answers: `false` stands for a row already gone.
        discards: bool,
    }

    impl FakeHost {
        pub(super) fn new(live: usize) -> Self {
            Self {
                live,
                discarded: std::sync::atomic::AtomicBool::new(false),
                control: std::sync::Mutex::new(None),
                tunnels: chan_revtunnel::server::TunnelRegistry::new(),
                hosts_tunnels: true,
                outside: None,
                open_in_browser: None,
                open_requests: std::sync::Mutex::new(Vec::new()),
                open_focus: std::sync::Mutex::new(Vec::new()),
                open_missing: std::sync::Mutex::new(Vec::new()),
                refuse_open: std::sync::atomic::AtomicBool::new(false),
                teardown_refusal: None,
                rows: Vec::new(),
                discards: true,
            }
        }

        pub(crate) fn routing(path: &str, window: &str, browser: Option<(String, String)>) -> Self {
            Self {
                outside: Some((path.into(), window.into(), browser.is_some(), None)),
                open_in_browser: browser,
                ..Self::new(0)
            }
        }

        pub(crate) fn open_requests(&self) -> Vec<(PathBuf, String)> {
            self.open_requests.lock().unwrap().clone()
        }

        pub(crate) fn open_focus(&self) -> Vec<bool> {
            self.open_focus.lock().unwrap().clone()
        }

        pub(crate) fn open_missing(&self) -> Vec<chan_library::MissingPath> {
            self.open_missing.lock().unwrap().clone()
        }

        pub(crate) fn refuse_opens(&self) {
            self.refuse_open
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        fn refused_teardown(&self) -> Option<chan_library::WorkspaceLifecycleOutcome> {
            self.teardown_refusal.map(|active_terminals| {
                chan_library::WorkspaceLifecycleOutcome::Refused { active_terminals }
            })
        }
    }

    #[async_trait::async_trait]
    impl chan_library::HostControl for FakeHost {
        async fn close_workspace_for_root(
            &self,
            _root: &std::path::Path,
            _force: bool,
        ) -> Result<chan_library::WorkspaceLifecycleOutcome, chan_library::Error> {
            if let Some(refused) = self.refused_teardown() {
                return Ok(refused);
            }
            let handle = self.control.lock().unwrap().take();
            if let Some(handle) = handle {
                drop(handle);
                // Teardown yields before returning to the connection that
                // requested it, so reply survival cannot depend on scheduling.
                tokio::task::yield_now().await;
                Ok(chan_library::WorkspaceLifecycleOutcome::Completed)
            } else {
                Ok(chan_library::WorkspaceLifecycleOutcome::NotFound)
            }
        }
        async fn remove_workspace_for_root(
            &self,
            _root: &std::path::Path,
            _force: bool,
            _unsaved: chan_workspace::UnsavedText,
        ) -> Result<chan_library::WorkspaceLifecycleOutcome, chan_library::Error> {
            Ok(self
                .refused_teardown()
                .unwrap_or(chan_library::WorkspaceLifecycleOutcome::NotFound))
        }
        fn assemble_window_records(&self) -> Vec<WindowRecord> {
            self.rows.clone()
        }
        fn managed_window_exists(
            &self,
            _library_id: &str,
            _tenant_prefix: &str,
            _window_id: &str,
        ) -> Result<bool, chan_library::Error> {
            unreachable!("control-socket fixture does not serve managed pages")
        }
        fn discard_window(&self, _window_id: &str) -> Result<bool, chan_library::Error> {
            self.discarded
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(self.discards)
        }
        fn live_terminal_count(&self, _window_id: &str) -> usize {
            self.live
        }
        fn tunnel_registry(&self) -> Arc<chan_revtunnel::server::TunnelRegistry> {
            Arc::clone(&self.tunnels)
        }
        fn hosts_tunnels(&self) -> bool {
            self.hosts_tunnels
        }
        async fn open_outside_workspace(
            &self,
            requested: &std::path::Path,
            caller_window_id: &str,
            missing: chan_library::MissingPath,
            focus: bool,
        ) -> Result<chan_library::OpenOutsideAck, chan_library::Error> {
            self.open_requests
                .lock()
                .unwrap()
                .push((requested.to_path_buf(), caller_window_id.into()));
            self.open_missing.lock().unwrap().push(missing);
            self.open_focus.lock().unwrap().push(focus);
            if self.refuse_open.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(chan_library::Error::Config(
                    "this host serves no standalone filesystem".into(),
                ));
            }
            match &self.outside {
                Some((path, window_id, minted, inside_workspace)) => {
                    Ok(chan_library::OpenOutsideAck {
                        path: path.clone(),
                        window_id: window_id.clone(),
                        minted: *minted,
                        inside_workspace: inside_workspace.clone(),
                        open_in_browser: self.open_in_browser.as_ref().map(|(prefix, token)| {
                            chan_library::BrowserWindowTarget {
                                prefix: prefix.clone(),
                                token: token.clone(),
                            }
                        }),
                    })
                }
                None => Err(chan_library::Error::Config(
                    "this host serves no standalone filesystem".into(),
                )),
            }
        }
    }

    async fn run_window_rm(live: usize, force: bool) -> (ControlResponse, Arc<FakeHost>) {
        let cell = Arc::new(RwLock::new(None));
        let mut ctx = test_ctx(cell, ControlTenant::Workspace);
        let fake = Arc::new(FakeHost::new(live));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        ctx.unserve = UnserveScope::Host(Arc::downgrade(&host));
        let resp = handle_request(
            ControlRequest::WindowClose {
                id: "w-1".into(),
                force,
            },
            &ctx,
        )
        .await;
        (resp, fake)
    }

    #[tokio::test]
    async fn window_rm_guards_live_terminals_without_force() {
        let (resp, fake) = run_window_rm(2, false).await;
        match resp {
            ControlResponse::Error { message } => {
                assert!(message.contains("2 live terminal"), "got: {message}")
            }
            other => panic!("expected guard error, got {other:?}"),
        }
        assert!(
            !fake.discarded.load(std::sync::atomic::Ordering::SeqCst),
            "the guard must refuse before discarding"
        );
    }

    #[tokio::test]
    async fn window_rm_with_force_discards_despite_live_terminals() {
        let (resp, fake) = run_window_rm(2, true).await;
        assert!(matches!(resp, ControlResponse::Ok { .. }), "got: {resp:?}");
        assert!(
            fake.discarded.load(std::sync::atomic::Ordering::SeqCst),
            "--force must reach the authoritative discard"
        );
    }

    #[tokio::test]
    async fn window_rm_removes_an_offline_row_with_no_live_terminals() {
        // The headline bug: an offline/dead row (no live terminals) is removable
        // without --force, via the host's authoritative discard.
        let (resp, fake) = run_window_rm(0, false).await;
        match resp {
            ControlResponse::Ok { message } => {
                assert!(message.contains("removed window w-1"), "got: {message}")
            }
            other => panic!("expected ok, got {other:?}"),
        }
        assert!(
            fake.discarded.load(std::sync::atomic::Ordering::SeqCst),
            "an offline row must be discarded"
        );
    }

    /// The sentence a desktop stand-in refuses a gesture with.
    const LAST_WINDOW_REFUSAL: &str = "this is chan's last shown window: closing it would quit \
         chan and end 2 other running terminal session(s); show or open another window first";

    /// `cs window rm` with a desktop attached that answers the bridge's Close
    /// with `answer`. Also returns whether the host had discarded the row when
    /// the desktop was asked, `None` when it never was.
    async fn run_window_rm_beside_a_desktop(
        fake: FakeHost,
        force: bool,
        answer: Result<bool, String>,
    ) -> (ControlResponse, Arc<FakeHost>, Option<bool>) {
        let cell = Arc::new(RwLock::new(None));
        let mut ctx = test_ctx(cell, ControlTenant::Workspace);
        let fake = Arc::new(fake);
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        ctx.unserve = UnserveScope::Host(Arc::downgrade(&host));
        let (ops_tx, mut ops_rx) = tokio::sync::mpsc::channel(1);
        ctx.desktop = crate::desktop_window_ops::DesktopBridge {
            window_ops: Some(ops_tx),
            window_titles: ctx.desktop.window_titles.clone(),
        };
        let seen = Arc::clone(&fake);
        let desktop = tokio::spawn(async move {
            match ops_rx.recv().await {
                Some(DesktopWindowOp::Close { reply, .. }) => {
                    let discarded = seen.discarded.load(std::sync::atomic::Ordering::SeqCst);
                    let _ = reply.send(answer);
                    Some(discarded)
                }
                _ => None,
            }
        });
        let resp = handle_request(
            ControlRequest::WindowClose {
                id: "w-1".into(),
                force,
            },
            &ctx,
        )
        .await;
        drop(ctx);
        let asked = desktop.await.expect("desktop stand-in");
        (resp, fake, asked)
    }

    /// The desktop is asked before the host discards anything, and its
    /// refusal of chan's last shown window is the answer, with or without
    /// `--force`: forcing overrides the window's own shells, not this.
    #[tokio::test]
    async fn window_rm_stops_on_the_desktops_last_window_refusal_with_or_without_force() {
        for (live, force) in [(0, false), (2, true)] {
            let (resp, fake, asked) = run_window_rm_beside_a_desktop(
                FakeHost::new(live),
                force,
                Err(LAST_WINDOW_REFUSAL.into()),
            )
            .await;
            assert_eq!(
                asked,
                Some(false),
                "force={force}: the desktop must answer before the host discards"
            );
            match resp {
                ControlResponse::Error { message } => assert_eq!(message, LAST_WINDOW_REFUSAL),
                other => panic!("force={force}: expected the refusal, got {other:?}"),
            }
            assert!(
                !fake.discarded.load(std::sync::atomic::Ordering::SeqCst),
                "force={force}: a refused removal discarded the row"
            );
        }
    }

    /// A removal the desktop lets through still reaches the host's discard,
    /// and a row the desktop already discarded, which the host listed before
    /// the desktop ran, reads as removed rather than as unknown.
    #[tokio::test]
    async fn window_rm_beside_a_desktop_removes_the_row_it_listed() {
        let (resp, fake, asked) =
            run_window_rm_beside_a_desktop(FakeHost::new(0), false, Ok(true)).await;
        assert_eq!(asked, Some(false));
        assert!(fake.discarded.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            matches!(&resp, ControlResponse::Ok { message } if message == "removed window w-1"),
            "got {resp:?}"
        );

        let listed = FakeHost {
            rows: vec![window_record(
                "w-1",
                crate::WindowKind::Terminal,
                false,
                false,
            )],
            discards: false,
            ..FakeHost::new(0)
        };
        let (resp, _, _) = run_window_rm_beside_a_desktop(listed, false, Ok(false)).await;
        assert!(
            matches!(&resp, ControlResponse::Ok { message } if message == "removed window w-1"),
            "a hidden row the desktop discarded read as {resp:?}"
        );
    }

    fn window_new_test_ctx() -> (
        ControlSocketCtx,
        tokio::sync::mpsc::Receiver<crate::desktop_window_ops::DesktopWindowOp>,
    ) {
        let mut ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::TerminalOnly);
        let (ops_tx, ops_rx) = tokio::sync::mpsc::channel(1);
        ctx.desktop.window_ops = Some(ops_tx);
        (ctx, ops_rx)
    }

    fn window_new_test_reply(
        ops_rx: &mut tokio::sync::mpsc::Receiver<crate::desktop_window_ops::DesktopWindowOp>,
    ) -> tokio::sync::oneshot::Sender<Result<String, String>> {
        use crate::desktop_window_ops::{DesktopWindowOp, NewWindowKind};

        match ops_rx.try_recv().expect("new-window operation dispatched") {
            DesktopWindowOp::New {
                kind: NewWindowKind::Terminal,
                focus: false,
                reply,
            } => reply,
            other => panic!("expected a terminal-window mint, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn window_new_forwards_explicit_focus_to_the_desktop() {
        let (ctx, mut ops_rx) = window_new_test_ctx();
        let mut request = std::pin::pin!(handle_request(
            ControlRequest::WindowNew { focus: true },
            &ctx
        ));
        assert!(futures::poll!(request.as_mut()).is_pending());
        match ops_rx.try_recv().expect("new-window operation dispatched") {
            crate::desktop_window_ops::DesktopWindowOp::New {
                kind: crate::desktop_window_ops::NewWindowKind::Terminal,
                focus: true,
                reply,
            } => reply.send(Err("mint refused".into())).expect("mint reply"),
            other => panic!("expected a focused terminal-window mint, got {other:?}"),
        }
        assert!(
            matches!(request.await, ControlResponse::Error { message } if message.contains("mint refused"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn window_new_workspace_waits_for_its_window_to_connect() {
        let (_cfg, _root, cell) = bound_empty_cell();
        let expected_key = workspace_from_cell(&cell)
            .expect("workspace")
            .root()
            .to_string_lossy()
            .into_owned();
        let mut ctx = test_ctx(cell, ControlTenant::Workspace);
        let (ops_tx, mut ops_rx) = tokio::sync::mpsc::channel(1);
        ctx.desktop.window_ops = Some(ops_tx);
        let mut request = std::pin::pin!(handle_request(
            ControlRequest::WindowNew { focus: false },
            &ctx
        ));
        assert!(futures::poll!(request.as_mut()).is_pending());
        match ops_rx.try_recv().expect("new workspace operation") {
            DesktopWindowOp::New {
                kind: crate::desktop_window_ops::NewWindowKind::Workspace { key },
                focus: false,
                reply,
            } => {
                assert_eq!(key, expected_key);
                reply.send(Ok("w-workspace".into())).expect("mint reply");
            }
            other => panic!("expected a workspace window, got {other:?}"),
        }
        assert!(
            futures::poll!(request.as_mut()).is_pending(),
            "the workspace id returned before its window connected"
        );
        let _live = ctx.session_registry.join("w-workspace", true, None).guard;
        assert!(
            matches!(request.await, ControlResponse::Ok { message } if message == "w-workspace")
        );
        require_connected_window(&ctx.session_registry, "w-workspace")
            .expect("the returned workspace id takes commands");
    }

    #[tokio::test(start_paused = true)]
    async fn window_new_waits_for_its_window_to_connect() {
        let (ctx, mut ops_rx) = window_new_test_ctx();
        let mut request = std::pin::pin!(handle_request(
            ControlRequest::WindowNew { focus: false },
            &ctx
        ));
        assert!(futures::poll!(request.as_mut()).is_pending());
        window_new_test_reply(&mut ops_rx)
            .send(Ok("w-new".into()))
            .expect("desktop mint reply");

        assert!(
            futures::poll!(request.as_mut()).is_pending(),
            "window new returned the minted id before its window connected"
        );

        let _live = ctx.session_registry.join("w-new", true, None).guard;
        let response = request.await;
        eprintln!(
            "window-new-success: {}",
            serde_json::to_string(&response).expect("encode reply")
        );
        match response {
            ControlResponse::Ok { message } => assert_eq!(message, "w-new"),
            other => panic!("expected the connected window's bare id, got {other:?}"),
        }
        require_connected_window(&ctx.session_registry, "w-new")
            .expect("the returned id is immediately usable by --window");
    }

    #[tokio::test(start_paused = true)]
    async fn window_new_does_not_accept_another_live_window() {
        let (ctx, mut ops_rx) = window_new_test_ctx();
        let _other = ctx.session_registry.join("w-other", true, None).guard;
        let mut request = std::pin::pin!(handle_request(
            ControlRequest::WindowNew { focus: false },
            &ctx
        ));
        assert!(futures::poll!(request.as_mut()).is_pending());
        window_new_test_reply(&mut ops_rx)
            .send(Ok("w-new".into()))
            .expect("desktop mint reply");

        assert!(
            futures::poll!(request.as_mut()).is_pending(),
            "another live id satisfied the wait"
        );

        let _live = ctx.session_registry.join("w-new", true, None).guard;
        match request.await {
            ControlResponse::Ok { message } => assert_eq!(message, "w-new"),
            other => panic!("expected the requested window's bare id, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn window_new_does_not_accept_a_non_live_window() {
        let (ctx, mut ops_rx) = window_new_test_ctx();
        drop(ctx.session_registry.join("w-new", true, None).guard);
        let snapshot = ctx.session_registry.snapshot(std::time::Instant::now());
        assert_eq!(snapshot.participants.len(), 1);
        assert_eq!(snapshot.participants[0].window_id, "w-new");
        assert_ne!(snapshot.participants[0].status, ParticipantState::Live);
        let mut request = std::pin::pin!(handle_request(
            ControlRequest::WindowNew { focus: false },
            &ctx
        ));
        assert!(futures::poll!(request.as_mut()).is_pending());
        window_new_test_reply(&mut ops_rx)
            .send(Ok("w-new".into()))
            .expect("desktop mint reply");

        assert!(
            futures::poll!(request.as_mut()).is_pending(),
            "a remembered id without a live socket satisfied the wait"
        );

        let _live = ctx.session_registry.join("w-new", true, None).guard;
        match request.await {
            ControlResponse::Ok { message } => assert_eq!(message, "w-new"),
            other => panic!("expected the reconnected window's bare id, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn window_new_accepts_a_window_connected_before_the_desktop_reply() {
        let (ctx, mut ops_rx) = window_new_test_ctx();
        let mut request = std::pin::pin!(handle_request(
            ControlRequest::WindowNew { focus: false },
            &ctx
        ));
        assert!(futures::poll!(request.as_mut()).is_pending());
        let reply = window_new_test_reply(&mut ops_rx);
        let _live = ctx.session_registry.join("w-new", true, None).guard;
        reply.send(Ok("w-new".into())).expect("desktop mint reply");

        match futures::poll!(request.as_mut()) {
            std::task::Poll::Ready(ControlResponse::Ok { message }) => {
                assert_eq!(message, "w-new");
            }
            other => panic!("an already connected window should answer immediately, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn window_new_times_out_at_its_first_deadline_poll_and_names_the_minted_id() {
        let (ctx, mut ops_rx) = window_new_test_ctx();
        let mut request = std::pin::pin!(handle_request(
            ControlRequest::WindowNew { focus: false },
            &ctx
        ));
        assert!(futures::poll!(request.as_mut()).is_pending());
        window_new_test_reply(&mut ops_rx)
            .send(Ok("w-never-shown".into()))
            .expect("desktop mint reply");
        assert!(
            futures::poll!(request.as_mut()).is_pending(),
            "minting a window is not proof that it can take commands"
        );

        tokio::time::advance(std::time::Duration::from_millis(9_999)).await;
        assert!(
            futures::poll!(request.as_mut()).is_pending(),
            "the connection wait ended before its ten-second bound"
        );
        // Tokio's timer wheel has millisecond granularity.
        tokio::time::advance(std::time::Duration::from_millis(2)).await;
        let response = futures::poll!(request.as_mut());
        if let std::task::Poll::Ready(response) = &response {
            eprintln!(
                "window-new-timeout: {}",
                serde_json::to_string(response).expect("encode reply")
            );
        }
        match response {
            std::task::Poll::Ready(ControlResponse::Timeout { message }) => {
                assert!(
                    message.contains("w-never-shown"),
                    "timeout lost the minted id: {message}"
                );
                assert!(
                    message.contains("timed out") || message.contains("timeout"),
                    "the refusal must explain that waiting for the connection timed out: {message}"
                );
            }
            other => {
                panic!("an unconnected minted window must time out at the first deadline poll, got {other:?}")
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn window_new_accepts_a_connection_when_its_deadline_poll_wakes_late() {
        let (ctx, mut ops_rx) = window_new_test_ctx();
        let mut request = std::pin::pin!(handle_request(
            ControlRequest::WindowNew { focus: false },
            &ctx
        ));
        assert!(futures::poll!(request.as_mut()).is_pending());
        window_new_test_reply(&mut ops_rx)
            .send(Ok("w-at-deadline".into()))
            .expect("desktop mint reply");
        assert!(futures::poll!(request.as_mut()).is_pending());

        tokio::time::advance(std::time::Duration::from_millis(9_990)).await;
        assert!(futures::poll!(request.as_mut()).is_pending());
        tokio::time::advance(std::time::Duration::from_millis(5)).await;
        let _live = ctx.session_registry.join("w-at-deadline", true, None).guard;
        // A real timer wake and registry snapshot finish after the deadline.
        tokio::time::advance(std::time::Duration::from_millis(6)).await;
        match futures::poll!(request.as_mut()) {
            std::task::Poll::Ready(ControlResponse::Ok { message }) => {
                assert_eq!(message, "w-at-deadline");
            }
            other => panic!(
                "a connection made before the deadline must win when the final poll wakes late, got {other:?}"
            ),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn window_new_keeps_its_timeout_when_the_window_joins_after_the_final_poll() {
        let (ctx, mut ops_rx) = window_new_test_ctx();
        let mut request = std::pin::pin!(handle_request(
            ControlRequest::WindowNew { focus: false },
            &ctx
        ));
        assert!(futures::poll!(request.as_mut()).is_pending());
        window_new_test_reply(&mut ops_rx)
            .send(Ok("w-late".into()))
            .expect("desktop mint reply");
        assert!(
            futures::poll!(request.as_mut()).is_pending(),
            "the connection wait must start after the mint reply"
        );

        tokio::time::advance(std::time::Duration::from_millis(9_990)).await;
        assert!(futures::poll!(request.as_mut()).is_pending());
        tokio::time::advance(std::time::Duration::from_millis(11)).await;
        let response = match futures::poll!(request.as_mut()) {
            std::task::Poll::Ready(response) => response,
            other => panic!("the unconnected window must finish at the final poll, got {other:?}"),
        };
        tokio::time::advance(std::time::Duration::from_millis(25)).await;
        let _live = ctx.session_registry.join("w-late", true, None).guard;
        require_connected_window(&ctx.session_registry, "w-late")
            .expect("the window can connect after the request completes");
        match response {
            ControlResponse::Timeout { message } => {
                assert!(
                    message.contains("w-late"),
                    "timeout lost the minted id: {message}"
                );
            }
            other => panic!(
                "a connection made after the final poll must leave its timeout intact, got {other:?}"
            ),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn window_new_connection_bound_starts_after_the_desktop_reply() {
        let (ctx, mut ops_rx) = window_new_test_ctx();
        let mut request = std::pin::pin!(handle_request(
            ControlRequest::WindowNew { focus: false },
            &ctx
        ));
        assert!(futures::poll!(request.as_mut()).is_pending());
        let reply = window_new_test_reply(&mut ops_rx);

        // Desktop dispatch has its own lifetime; none of it spends the connection bound.
        tokio::time::advance(std::time::Duration::from_secs(12)).await;
        assert!(
            futures::poll!(request.as_mut()).is_pending(),
            "the connection deadline must not expire while waiting for the desktop to mint"
        );
        reply
            .send(Ok("w-slow-mint".into()))
            .expect("desktop mint reply");
        assert!(
            futures::poll!(request.as_mut()).is_pending(),
            "a delayed mint reply must receive a fresh connection bound"
        );

        tokio::time::advance(std::time::Duration::from_millis(9_999)).await;
        assert!(
            futures::poll!(request.as_mut()).is_pending(),
            "the connection wait ended before ten seconds after the desktop reply"
        );
        // Allow for Tokio's millisecond timer granularity without awaiting the request.
        tokio::time::advance(std::time::Duration::from_millis(2)).await;
        match futures::poll!(request.as_mut()) {
            std::task::Poll::Ready(ControlResponse::Timeout { message }) => {
                assert!(message.contains("w-slow-mint"), "timeout lost the minted id: {message}");
            }
            other => panic!("the connection wait must expire ten seconds after the desktop reply, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn window_new_without_a_desktop_keeps_its_immediate_refusal() {
        let ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::TerminalOnly);
        let mut request = std::pin::pin!(handle_request(
            ControlRequest::WindowNew { focus: false },
            &ctx
        ));
        match futures::poll!(request.as_mut()) {
            std::task::Poll::Ready(ControlResponse::Error { message }) => {
                assert_eq!(message, crate::NO_DESKTOP);
            }
            other => panic!("headless window creation must refuse immediately, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn window_new_preserves_the_desktops_mint_refusal() {
        let (ctx, mut ops_rx) = window_new_test_ctx();
        let mut request = std::pin::pin!(handle_request(
            ControlRequest::WindowNew { focus: false },
            &ctx
        ));
        assert!(futures::poll!(request.as_mut()).is_pending());
        window_new_test_reply(&mut ops_rx)
            .send(Err("desktop mint refused".into()))
            .expect("desktop refusal reply");

        match futures::poll!(request.as_mut()) {
            std::task::Poll::Ready(ControlResponse::Error { message }) => {
                assert_eq!(message, "desktop mint refused");
            }
            other => panic!("a mint refusal must be preserved without waiting, got {other:?}"),
        }
    }

    /// `cs window hide` answers the desktop's refusal as its error, so the CLI
    /// exits non-zero with the guard's sentence.
    #[tokio::test]
    async fn window_hide_answers_the_desktops_refusal() {
        let cell = Arc::new(RwLock::new(None));
        let mut ctx = test_ctx(cell, ControlTenant::Workspace);
        let (ops_tx, mut ops_rx) = tokio::sync::mpsc::channel(1);
        ctx.desktop = crate::desktop_window_ops::DesktopBridge {
            window_ops: Some(ops_tx),
            window_titles: ctx.desktop.window_titles.clone(),
        };
        let desktop = tokio::spawn(async move {
            if let Some(DesktopWindowOp::Hide { reply, .. }) = ops_rx.recv().await {
                let _ = reply.send(Err(LAST_WINDOW_REFUSAL.into()));
            }
        });
        let resp = handle_request(ControlRequest::WindowHide { id: "w-1".into() }, &ctx).await;
        desktop.await.expect("desktop stand-in");
        match resp {
            ControlResponse::Error { message } => assert_eq!(message, LAST_WINDOW_REFUSAL),
            other => panic!("expected the refusal, got {other:?}"),
        }
    }

    /// A `/`-rooted capability over a temp tree, standing in for the machine
    /// filesystem a standalone tenant serves.
    fn mini_fs() -> (tempfile::TempDir, chan_workspace::MiniWorkspace) {
        let dir = private_tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("home/user/src")).expect("home");
        std::fs::write(root.join("home/user/notes.md"), "# hi\n").expect("md");
        std::fs::write(
            root.join("home/user/photo.png"),
            [0x89, b'P', b'N', b'G', 0, 1, 2, 3],
        )
        .expect("png");
        let fs = chan_workspace::MiniWorkspace::open(&root, &root.join("home/user"), 1 << 20)
            .expect("open mini workspace");
        (dir, fs)
    }

    #[test]
    fn cs_open_lands_where_the_path_points_on_a_standalone_filesystem() {
        // The same decision tree a workspace applies: a directory enters the
        // browser, text opens in the editor, anything else is revealed beside
        // its siblings, and the capability root is the browser at `/`.
        let (dir, fs) = mini_fs();
        let root = dir.path();
        assert_eq!(
            standalone_open_target(
                &fs,
                &root.join("home/user"),
                chan_library::MissingPath::Create
            )
            .expect("dir"),
            StandaloneOpenTarget::Browser("home/user".into())
        );
        assert_eq!(
            standalone_open_target(
                &fs,
                &root.join("home/user/notes.md"),
                chan_library::MissingPath::Create
            )
            .expect("text"),
            StandaloneOpenTarget::Editor("home/user/notes.md".into())
        );
        assert_eq!(
            standalone_open_target(
                &fs,
                &root.join("home/user/photo.png"),
                chan_library::MissingPath::Create
            )
            .expect("binary"),
            StandaloneOpenTarget::Reveal {
                dir: "home/user".into(),
                select: "home/user/photo.png".into(),
            }
        );
        assert_eq!(
            standalone_open_target(&fs, root, chan_library::MissingPath::Create).expect("root"),
            StandaloneOpenTarget::Root
        );
    }

    #[test]
    fn standalone_open_forwards_explicit_focus_to_the_file_frame() {
        let (dir, fs) = mini_fs();
        let fs = Arc::new(fs);
        let scopes = Arc::new(crate::bus::ScopeRegistry::new());
        let mutations = Arc::new(crate::standalone_mutations::StandaloneMutationBus::new(
            scopes.clone(),
        ));
        let watcher = crate::standalone_watch::ScopedWatchManager::spawn(
            Arc::new(crate::MiniScopeResolver(fs.clone())),
            scopes,
            mutations.clone(),
        )
        .expect("watcher");
        let files = crate::state::StandaloneFilesState {
            fs,
            watcher,
            mutations,
            drafts: None,
        };
        let (tx, mut rx) = broadcast::channel(4);
        let (session_registry, _guard) = live_window("window-a");
        open_path_standalone(
            &files,
            "window-a",
            &dir.path().join("home/user/notes.md"),
            None,
            true,
            chan_library::MissingPath::Refuse,
            &session_registry,
            &tx,
        )
        .expect("open path");
        let frame: Value = serde_json::from_str(&rx.try_recv().expect("frame")).expect("json");
        assert_eq!(frame["command"], "open_file");
        assert_eq!(frame["focus"], true);
    }

    async fn focused_standalone_frame(
        request: impl FnOnce(&Path) -> ControlRequest,
        expected_command: &str,
        expected_focus: bool,
    ) {
        let (dir, fs) = mini_fs();
        let fs = Arc::new(fs);
        let scopes = Arc::new(crate::bus::ScopeRegistry::new());
        let mutations = Arc::new(crate::standalone_mutations::StandaloneMutationBus::new(
            scopes.clone(),
        ));
        let watcher = crate::standalone_watch::ScopedWatchManager::spawn(
            Arc::new(crate::MiniScopeResolver(fs.clone())),
            scopes,
            mutations.clone(),
        )
        .expect("watcher");
        let files = crate::state::StandaloneFilesState {
            fs,
            watcher,
            mutations,
            drafts: None,
        };
        let mut ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::TerminalOnly);
        ctx.standalone_files = Some(Arc::new(files));
        let _guard = ctx.session_registry.join("window-a", true, None).guard;
        let mut frames = ctx.events_tx.subscribe();
        let response = handle_request(request(dir.path()), &ctx).await;
        assert!(
            matches!(response, ControlResponse::Ok { .. }),
            "{expected_command}: {response:?}"
        );
        let frame: Value = serde_json::from_str(&frames.try_recv().expect("frame")).expect("json");
        assert_eq!(frame["command"], expected_command);
        assert_eq!(
            frame["focus"], expected_focus,
            "{expected_command}: {frame}"
        );
    }

    #[tokio::test]
    async fn focused_standalone_file_handler_sends_focused_frame() {
        for focus in [false, true] {
            focused_standalone_frame(
                |root| ControlRequest::OpenPath {
                    window_id: "window-a".into(),
                    path: root.join("home/user/notes.md"),
                    focus,
                    destination: None,
                },
                "open_file",
                focus,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn focused_standalone_terminal_handler_sends_focused_frame() {
        for focus in [false, true] {
            focused_standalone_frame(
                |_| ControlRequest::OpenTermNew {
                    window_id: "window-a".into(),
                    path: None,
                    focus,
                    tab_name: Some("build".into()),
                    tab_group: None,
                    command: None,
                    env: BTreeMap::new(),
                    destination: None,
                },
                "open_term_new",
                focus,
            )
            .await;
        }
    }

    #[test]
    fn cs_open_creates_a_name_that_does_not_exist_yet() {
        let (dir, fs) = mini_fs();
        let target = dir.path().join("home/user/fresh.md");
        assert!(!target.exists());
        assert_eq!(
            standalone_open_target(&fs, &target, chan_library::MissingPath::Create)
                .expect("create"),
            StandaloneOpenTarget::Editor("home/user/fresh.md".into())
        );
        assert!(
            target.exists(),
            "the file the window is about to open must exist"
        );
    }

    #[test]
    fn standalone_open_refusing_missing_creates_nothing() {
        let (dir, fs) = mini_fs();
        let target = dir.path().join("home/user/fresh.md");
        let err = standalone_open_target(&fs, &target, chan_library::MissingPath::Refuse)
            .expect_err("a missing name is refused");
        assert!(err.starts_with("cannot open home/user/fresh.md:"), "{err}");
        assert!(!target.exists(), "nothing created");
    }

    #[test]
    fn cs_open_refuses_a_path_the_capability_cannot_express() {
        let (dir, fs) = mini_fs();
        // Relative input never reaches the filesystem: the CLI absolutizes,
        // so a relative path here is a caller error, not a cwd guess.
        let err = standalone_open_target(
            &fs,
            std::path::Path::new("home/user"),
            chan_library::MissingPath::Create,
        )
        .expect_err("rel");
        assert!(err.contains("must be absolute"), "{err}");
        // A real path outside the root is refused rather than clamped.
        let outside = private_tempdir().expect("outside");
        let err = standalone_open_target(&fs, outside.path(), chan_library::MissingPath::Create)
            .expect_err("outside");
        assert!(err.contains("outside this machine's root"), "{err}");
        drop(dir);
    }

    #[test]
    fn cs_open_follows_a_symlink_to_where_the_file_really_is() {
        // A path reached through a symlink resolves to its target's wire path,
        // so the window opens the real file rather than a name the file routes
        // would refuse (the capability keeps symlinks inert).
        let (dir, fs) = mini_fs();
        let link = dir.path().join("home/user/link.md");
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("home/user/notes.md"), &link).expect("symlink");
        #[cfg(unix)]
        assert_eq!(
            standalone_open_target(&fs, &link, chan_library::MissingPath::Create).expect("symlink"),
            StandaloneOpenTarget::Editor("home/user/notes.md".into())
        );
        let _ = link;
    }

    /// Drive the escaping-open route against a host that answers `outside`.
    async fn route_escape(
        outside: Option<(String, String, bool, Option<String>)>,
    ) -> Result<Option<RoutedOpen>, OpenRoutingError> {
        let root = private_tempdir().unwrap();
        let host: Arc<dyn chan_library::HostControl> = Arc::new(FakeHost {
            outside,
            ..FakeHost::new(0)
        });
        let scope = UnserveScope::Host(Arc::downgrade(&host));
        let session_registry = SessionRegistry::new();
        let (events_tx, _rx) = broadcast::channel(4);
        route_open_if_outside_workspace(
            &scope,
            root.path(),
            std::path::Path::new("/etc/hosts"),
            "w-caller",
            false,
            chan_library::MissingPath::Create,
            &session_registry,
            &events_tx,
        )
        .await
    }

    #[tokio::test]
    async fn route_escape_names_the_window_it_landed_in() {
        // The file did not land where the command was typed, so the
        // acknowledgement has to say where it went.
        let routed = route_escape(Some(("etc/hosts".into(), "w-9f2a".into(), false, None)))
            .await
            .unwrap()
            .expect("routed open");
        assert_eq!(routed.window, "w-9f2a");
        assert_eq!(
            routed.message,
            "open request queued for etc/hosts in standalone window w-9f2a"
        );
    }

    #[tokio::test]
    async fn route_escape_minted_window_says_it_is_still_opening() {
        // The window has no socket yet: the frame is parked for its first
        // attach, and the user is about to go looking for a window that is
        // still coming up.
        let routed = route_escape(Some(("etc/hosts".into(), "w-new".into(), true, None)))
            .await
            .unwrap()
            .expect("routed open");
        assert_eq!(routed.window, "w-new");
        let message = routed.message;
        assert!(
            message.contains("in standalone window w-new (opening)"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn route_escape_path_inside_another_workspace_says_so() {
        // It still opens on the machine surface -- that surface can show any
        // path -- but the user learns an indexed view of it exists.
        let routed = route_escape(Some((
            "srv/proj-b/notes.md".into(),
            "w-1".into(),
            false,
            Some("proj-b".into()),
        )))
        .await
        .unwrap()
        .expect("routed open");
        assert_eq!(routed.window, "w-1");
        let message = routed.message;
        assert!(
            message.contains("that path is in workspace 'proj-b'"),
            "{message}"
        );
        assert!(message.contains("indexed view"), "{message}");
    }

    #[tokio::test]
    async fn route_escape_host_without_filesystem_points_at_chan_serve() {
        let Err(OpenRoutingError::Refused(message)) = route_escape(None).await else {
            panic!("expected a refusal");
        };
        assert!(message.contains("path escapes workspace root"), "{message}");
        assert!(message.contains("chan serve /etc/hosts"), "{message}");
    }

    #[tokio::test]
    async fn route_escape_hostless_scopes_refuse_without_shutdown() {
        let root = private_tempdir().unwrap();
        let outside = private_tempdir().unwrap();
        let path = outside.path().join("file.md");
        let (shutdown, signal) = tokio::sync::watch::channel(false);
        let host: Arc<dyn chan_library::HostControl> = Arc::new(FakeHost::new(0));
        let expired = UnserveScope::Host(Arc::downgrade(&host));
        drop(host);
        let session_registry = SessionRegistry::new();
        let (events_tx, mut rx) = broadcast::channel(4);
        for scope in [
            UnserveScope::Unsupported,
            UnserveScope::Standalone {
                root: root.path().to_path_buf(),
                shutdown_tx: Arc::new(shutdown),
                editors: Arc::default(),
            },
            expired,
        ] {
            match route_open_if_outside_workspace(
                &scope,
                root.path(),
                &path,
                "w-caller",
                false,
                chan_library::MissingPath::Create,
                &session_registry,
                &events_tx,
            )
            .await
            {
                Err(OpenRoutingError::Refused(message)) => {
                    assert_eq!(message, escape_guidance(&path))
                }
                other => panic!("expected the guidance, got {other:?}"),
            }
        }
        assert!(
            !*signal.borrow(),
            "an open must not shut down its workspace"
        );
        assert!(rx.try_recv().is_err());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn route_escape_leaves_local_and_unresolvable_paths_to_the_workspace() {
        let root = private_tempdir().unwrap();
        let host = Arc::new(FakeHost::new(0));
        let control: Arc<dyn chan_library::HostControl> = host.clone();
        let scope = UnserveScope::Host(Arc::downgrade(&control));
        let sessions = SessionRegistry::new();
        let (events, mut rx) = broadcast::channel(4);
        for path in [
            root.path().to_path_buf(),
            root.path().join("new.md"),
            root.path().join("absent/file.md"),
            PathBuf::from("relative.md"),
        ] {
            assert!(
                matches!(
                    route_open_if_outside_workspace(
                        &scope,
                        root.path(),
                        &path,
                        "w-caller",
                        false,
                        chan_library::MissingPath::Create,
                        &sessions,
                        &events
                    )
                    .await,
                    Ok(None)
                ),
                "{path:?}"
            );
        }
        assert!(
            host.open_requests().is_empty(),
            "only an escape reaches the host"
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn route_escape_browser_mint_queues_open_window_for_the_caller() {
        let root = private_tempdir().unwrap();
        let outside = private_tempdir().unwrap();
        let path = outside.path().join("notes.md");
        let fake = Arc::new(FakeHost::routing(
            "notes.md",
            "w-browser",
            Some(("/terminal".into(), "browser-token".into())),
        ));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let scope = UnserveScope::Host(Arc::downgrade(&host));
        let sessions = Arc::new(SessionRegistry::new());
        let _guard = sessions.join("w-caller", true, None).guard;
        let (events, mut rx) = broadcast::channel(4);
        let routed = route_open_if_outside_workspace(
            &scope,
            root.path(),
            &path,
            "w-caller",
            false,
            chan_library::MissingPath::Create,
            &sessions,
            &events,
        )
        .await
        .unwrap()
        .expect("routed open");
        assert_eq!(routed.window, "w-browser");
        assert_eq!(
            routed.message,
            "open request queued for notes.md in standalone window w-browser (opening)"
        );
        assert_eq!(fake.open_requests(), vec![(path, "w-caller".into())]);
        let frame: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(
            frame,
            serde_json::json!({
                "type": "window_command", "window_id": "w-caller", "command": "open_window",
                "focus": false,
                "window": "w-browser", "prefix": "/terminal", "token": "browser-token", "path": "notes.md",
            })
        );
        assert!(rx.try_recv().is_err(), "one open queues one frame");
    }

    #[tokio::test]
    async fn route_escape_forwards_focus_to_host_and_browser_frame() {
        let root = private_tempdir().unwrap();
        let outside = private_tempdir().unwrap();
        let path = outside.path().join("notes.md");
        let fake = Arc::new(FakeHost::routing(
            "notes.md",
            "w-browser",
            Some(("/terminal".into(), "browser-token".into())),
        ));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let scope = UnserveScope::Host(Arc::downgrade(&host));
        let sessions = Arc::new(SessionRegistry::new());
        let _guard = sessions.join("w-caller", true, None).guard;
        let (events, mut rx) = broadcast::channel(4);
        route_open_if_outside_workspace(
            &scope,
            root.path(),
            &path,
            "w-caller",
            true,
            chan_library::MissingPath::Create,
            &sessions,
            &events,
        )
        .await
        .expect("route")
        .expect("outside");
        assert_eq!(fake.open_focus(), vec![true]);
        let frame: Value = serde_json::from_str(&rx.try_recv().expect("frame")).expect("json");
        assert_eq!(frame["command"], "open_window");
        assert_eq!(frame["focus"], true);
    }

    #[tokio::test]
    async fn focused_routed_open_handler_forwards_focus() {
        for focus in [false, true] {
            let (_cfg, _root, cell) = bound_empty_cell();
            let outside = private_tempdir().expect("outside");
            let path = outside.path().join("notes.md");
            std::fs::write(&path, "hello").expect("note");
            let fake = Arc::new(FakeHost::routing(
                "notes.md",
                "w-browser",
                Some(("/terminal".into(), "browser-token".into())),
            ));
            let host: Arc<dyn chan_library::HostControl> = fake.clone();
            let mut ctx = test_ctx(cell, ControlTenant::Workspace);
            ctx.unserve = UnserveScope::Host(Arc::downgrade(&host));
            let _guard = ctx.session_registry.join("w-caller", true, None).guard;
            let mut frames = ctx.events_tx.subscribe();
            let response = handle_request(
                ControlRequest::OpenPath {
                    window_id: "w-caller".into(),
                    path,
                    focus,
                    destination: None,
                },
                &ctx,
            )
            .await;
            assert!(
                matches!(response, ControlResponse::Ok { .. }),
                "{response:?}"
            );
            assert_eq!(fake.open_focus(), vec![focus]);
            let frame: Value =
                serde_json::from_str(&frames.try_recv().expect("browser frame")).expect("json");
            assert_eq!(frame["command"], "open_window");
            assert_eq!(frame["focus"], focus);
        }
    }

    #[test]
    fn term_restart_requires_a_selector() {
        let (_root, registry) = empty_registry();
        let err =
            term_restart(&registry, None, None, None, BTreeMap::new()).expect_err("no selector");
        assert!(err.contains("selector"), "got: {err}");
    }

    #[test]
    fn term_restart_reports_no_match_on_an_empty_registry() {
        let (_root, registry) = empty_registry();
        let err = term_restart(&registry, Some("nope"), None, None, BTreeMap::new())
            .expect_err("no match");
        assert!(err.contains("no live terminal session"), "got: {err}");
    }

    #[test]
    fn term_restart_overrides_identity_and_no_flags_preserve_it() {
        let (_root, registry) = empty_registry();
        let spawn = |name: &str, agent: Option<&str>| {
            registry
                .create(CreateOptions {
                    size: PtySize {
                        rows: 24,
                        cols: 80,
                        pixel_width: 0,
                        pixel_height: 0,
                    },
                    tab_name: Some(name.into()),
                    tab_group: None,
                    window_id: None,
                    mcp_env: false,
                    cwd: None,
                    command: Some("sleep 5".into()),
                    env: agent
                        .map(|agent| [("CHAN_AGENT".into(), agent.into())].into())
                        .unwrap_or_default(),
                    profile: None,
                })
                .expect("spawn terminal")
        };
        let preserved = spawn("preserved", Some("codex"));
        let repaired = spawn("repaired", None);
        let command_repaired = spawn("command-repaired", None);

        term_restart(&registry, Some("preserved"), None, None, BTreeMap::new())
            .expect("restart with original command and env");
        term_restart(
            &registry,
            Some("repaired"),
            None,
            None,
            [("CHAN_AGENT".into(), "codex".into())].into(),
        )
        .expect("restart with env override");
        term_restart(
            &registry,
            Some("command-repaired"),
            None,
            Some("sleep 5 # claude".into()),
            BTreeMap::new(),
        )
        .expect("restart with command override");

        let list: Value = serde_json::from_str(&term_list(&registry, &[]).unwrap()).unwrap();
        let entries = list["groups"]["default"].as_array().unwrap();
        for name in ["preserved", "repaired"] {
            let entry = entries.iter().find(|entry| entry["name"] == name).unwrap();
            assert_eq!(entry["agent"], "codex", "entry: {entry}");
            assert!(matches!(
                term_write_response(
                    &registry,
                    Some(name),
                    None,
                    "poke",
                    Some(SubmitAgent::Codex),
                ),
                ControlResponse::Ok { .. }
            ));
        }
        let command_entry = entries
            .iter()
            .find(|entry| entry["name"] == "command-repaired")
            .unwrap();
        assert_eq!(command_entry["agent"], "claude");
        assert!(matches!(
            term_write_response(
                &registry,
                Some("command-repaired"),
                None,
                "poke",
                Some(SubmitAgent::Claude),
            ),
            ControlResponse::Ok { .. }
        ));

        registry.close(
            preserved.id(),
            crate::terminal_sessions::CloseReason::Explicit,
        );
        registry.close(
            repaired.id(),
            crate::terminal_sessions::CloseReason::Explicit,
        );
        registry.close(
            command_repaired.id(),
            crate::terminal_sessions::CloseReason::Explicit,
        );
    }

    // A valid two-member team config TOML for the handle_team tests.
    const SAMPLE_TEAM_TOML: &str = r#"
team_name = "alpha"
host_name = "Neo"
host_handle = "@@Neo"
tab_group = "alpha"
created_at = "2026-05-29T00:00:00Z"

[[members]]
handle = "@@Lead"
command = "claude"
is_lead = true
agent = "claude"

[[members]]
handle = "@@Alice"
command = "codex"
is_lead = false
agent = "codex"
"#;

    fn empty_cell() -> Arc<RwLock<Option<WorkspaceCell>>> {
        Arc::new(RwLock::new(None))
    }

    /// A throwaway events sender for `handle_team` / `spawn_and_poke_team` in
    /// tests. The `TeamSpawned` push goes here; with no receiver the
    /// broadcast `send` is a harmless no-op, so the tests do not assert on it.
    fn test_events() -> broadcast::Sender<String> {
        broadcast::channel::<String>(8).0
    }

    #[tokio::test]
    async fn handle_team_rejects_empty_and_absolute_dir() {
        let ctx = test_ctx(empty_cell(), ControlTenant::Workspace);
        match handle_team(
            TeamRequest {
                focus: false,
                dir: "   ".to_string(),
                op: TeamOp::New,
                config_toml: None,
                brief_content: None,
                script: false,
                window_id: None,
                destination: None,
                tabs: false,
            },
            &ctx,
        )
        .await
        {
            ControlResponse::Error { message } => {
                assert!(message.contains("required"), "{message}")
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
        match handle_team(
            TeamRequest {
                focus: false,
                dir: "/abs/team".to_string(),
                op: TeamOp::Load,
                config_toml: None,
                brief_content: None,
                script: false,
                window_id: None,
                destination: None,
                tabs: false,
            },
            &ctx,
        )
        .await
        {
            ControlResponse::Error { message } => {
                assert!(message.contains("workspace-relative"), "{message}")
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
    }

    #[tokio::test]
    async fn handle_team_new_requires_a_config() {
        let ctx = test_ctx(empty_cell(), ControlTenant::Workspace);
        match handle_team(
            TeamRequest {
                focus: false,
                dir: "new-team-1".to_string(),
                op: TeamOp::New,
                config_toml: None,
                brief_content: None,
                script: false,
                window_id: None,
                destination: None,
                tabs: false,
            },
            &ctx,
        )
        .await
        {
            ControlResponse::Error { message } => {
                assert!(message.contains("needs a config"), "{message}")
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
    }

    #[tokio::test]
    async fn handle_team_new_script_emits_bootstrap_without_a_workspace() {
        // `--script` is a pure generator: it returns the script even with
        // no workspace cell bound (no filesystem I/O on this path).
        let ctx = test_ctx(empty_cell(), ControlTenant::Workspace);
        match handle_team(
            TeamRequest {
                focus: false,
                dir: "new-team-1".to_string(),
                op: TeamOp::New,
                config_toml: Some(SAMPLE_TEAM_TOML.into()),
                brief_content: None,
                script: true,
                window_id: None,
                destination: None,
                tabs: false,
            },
            &ctx,
        )
        .await
        {
            ControlResponse::Ok { message } => {
                assert!(message.starts_with("#!/usr/bin/env bash"), "{message}");
                assert!(message.contains("--tab-name='@@Lead'"), "{message}");
                assert!(message.contains("--submit=codex"), "{message}");
            }
            other => panic!("unexpected non-ok response: {other:?}"),
        }
    }

    #[tokio::test]
    async fn handle_team_new_rejects_invalid_toml() {
        let ctx = test_ctx(empty_cell(), ControlTenant::Workspace);
        match handle_team(
            TeamRequest {
                focus: false,
                dir: "new-team-1".to_string(),
                op: TeamOp::New,
                config_toml: Some("this is not = = toml".into()),
                brief_content: None,
                script: true,
                window_id: None,
                destination: None,
                tabs: false,
            },
            &ctx,
        )
        .await
        {
            ControlResponse::Error { message } => {
                assert!(message.contains("invalid team config TOML"), "{message}")
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
    }

    #[tokio::test]
    async fn handle_team_new_rejects_a_config_that_fails_validation() {
        // Valid TOML, but zero members -> validation fails before any write.
        let cell = empty_cell();
        let toml_text = r#"
team_name = "alpha"
host_name = "Neo"
host_handle = "@@Neo"
created_at = "2026-05-29T00:00:00Z"
"#;
        match handle_team(
            TeamRequest {
                focus: false,
                dir: "new-team-1".to_string(),
                op: TeamOp::New,
                config_toml: Some(toml_text.into()),
                brief_content: None,
                script: true,
                window_id: None,
                destination: None,
                tabs: false,
            },
            &test_ctx(cell, ControlTenant::Workspace),
        )
        .await
        {
            ControlResponse::Error { message } => {
                assert!(message.contains("between 1 and 9"), "{message}")
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
    }

    // A team whose members run a benign shell (blank command -> default
    // login shell), so `spawn_team` brings them up in CI without needing the
    // real agent binaries on PATH. Lead @@Lead (claude submit chord), worker
    // @@Alice (codex), plus a shell member @@Shell (no agent -> no poke).
    const SPAWNABLE_TEAM_TOML: &str = r#"
team_name = "spawnme"
host_name = "Neo"
host_handle = "@@Neo"
tab_group = "spawnme"
created_at = "2026-05-29T00:00:00Z"

# The submit agent is DERIVED from the command (+ a CHAN_AGENT env override).
# These fixtures use empty commands (so the spawn launches a harmless shell,
# not a real agent binary), and CHAN_AGENT to classify which members are
# agents vs the shell member. The command-sniff path is unit-tested in
# chan_shell::submit.
[[members]]
handle = "@@Alice"
command = ""
is_lead = false
env = { CHAN_AGENT = "codex" }

[[members]]
handle = "@@Lead"
command = ""
is_lead = true
env = { CHAN_AGENT = "claude" }

[[members]]
handle = "@@Shell"
command = ""
is_lead = false
"#;

    fn spawnable_config() -> TeamConfig {
        toml::from_str(SPAWNABLE_TEAM_TOML).expect("valid spawnable team config")
    }

    #[cfg(unix)]
    fn single_probe_agent(command: &str) -> TeamConfig {
        let mut config = spawnable_config();
        config.team_name = "readiness-probe".into();
        config.tab_group = "readiness-probe".into();
        config.members.retain(|member| member.is_lead);
        let lead = config.members.first_mut().expect("lead member");
        lead.command = command.into();
        lead.env.insert("CHAN_AGENT".into(), "codex".into());
        config
    }

    #[test]
    fn resolve_team_group_appends_suffix_on_collision() {
        let (_root, registry) = empty_registry();
        assert_eq!(
            resolve_team_group(&registry, "alpha"),
            "alpha",
            "no live group -> base verbatim"
        );
        // Bring up a session in group "alpha"; the next resolve must dodge it.
        let _h = registry
            .create(CreateOptions {
                size: PtySize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: Some("@@x".into()),
                tab_group: Some("alpha".into()),
                window_id: None,
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .expect("spawn collision session");
        assert_eq!(resolve_team_group(&registry, "alpha"), "alpha-2");
    }

    #[test]
    fn spawn_team_brings_up_lead_first_and_pokes_only_agents() {
        let (root, registry) = empty_registry();
        let config = spawnable_config();
        let spawn = spawn_team(
            &registry,
            root.path(),
            "new-team-1",
            &config,
            false,
            Some("win-spawn"),
        );

        // Lead first, then roster order: @@Lead, @@Alice, @@Shell.
        assert_eq!(spawn.spawned, vec!["@@Lead", "@@Alice", "@@Shell"]);
        assert!(
            spawn.failed.is_empty(),
            "no spawn failed: {:?}",
            spawn.failed
        );
        assert_eq!(spawn.group, "spawnme");

        // Only the two AGENT members get an identity poke; the shell member
        // (no agent) does not. Lead's poke carries claude's chord, the
        // worker's carries codex's CR.
        assert_eq!(spawn.pokes.len(), 2, "agents only: {:?}", spawn.pokes);
        assert_eq!(spawn.pokes[0].member, "@@Lead");
        // claude is a SINGLE write ending in its modifyOtherKeys chord.
        assert_eq!(spawn.pokes[0].writes.len(), 1, "claude poke is one write");
        assert!(
            spawn.pokes[0].writes[0].ends_with("\n\x1b[27;9;13~"),
            "lead poke ends with claude chord: {:?}",
            spawn.pokes[0].writes
        );
        assert!(
            spawn.pokes[0].writes[0].contains("You are @@Lead"),
            "lead poke names the lead: {:?}",
            spawn.pokes[0].writes
        );
        assert_eq!(spawn.pokes[1].member, "@@Alice");
        // codex is a SINGLE write (bracketed-paste wrap) ending in CR.
        assert_eq!(spawn.pokes[1].writes.len(), 1, "codex poke is one write");
        assert!(
            spawn.pokes[1].writes[0].ends_with("\n\x1b[201~\r")
                && !spawn.pokes[1].writes[0].ends_with("\x1b[27;9;13~"),
            "worker poke ends with codex CR: {:?}",
            spawn.pokes[1].writes
        );

        // All three sessions live in the resolved group.
        let summaries = registry.session_summaries();
        assert_eq!(summaries.len(), 3);
        assert!(summaries.iter().all(|s| s.tab_group == "spawnme"));

        // Every spawned agent binds to the caller's window, so
        // `window_ids_matching` (the survey / pane-selector resolver) finds
        // it. A windowless spawn (None) would leave nothing to match.
        assert_eq!(
            registry.window_ids_matching(None, Some("spawnme")),
            vec!["win-spawn".to_string()],
            "agents are bound to the caller window"
        );
    }

    #[test]
    fn spawn_team_pokes_name_the_absolute_bootstrap_path_and_its_root() {
        // Members start in the registry's workspace root (a team spawn passes
        // `cwd: None`) and `bootstrap.md` keeps workspace-relative paths, so
        // the poke has to say where that file is and what its paths resolve
        // against. A team directory is commonly gitignored, so an agent that
        // searches for the file instead finds nothing.
        let (root, registry) = empty_registry();
        let config = spawnable_config();
        let spawn = spawn_team(&registry, root.path(), "new-team-1", &config, false, None);

        let root_text = root.path().to_string_lossy().into_owned();
        let bootstrap = root
            .path()
            .join("new-team-1")
            .join("bootstrap.md")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            spawn.pokes.len(),
            2,
            "lead and worker pokes: {:?}",
            spawn.pokes
        );
        for poke in &spawn.pokes {
            let text = poke.writes.concat();
            assert!(
                text.contains(&format!("Read the team process at {bootstrap},")),
                "{} poke names the absolute bootstrap.md: {text:?}",
                poke.member
            );
            assert!(
                text.contains(&format!("resolve against {root_text}.")),
                "{} poke names the root its relative paths resolve against: {text:?}",
                poke.member
            );
        }
    }

    #[test]
    fn spawn_team_opencode_lead_uses_one_bracketed_paste_write() {
        let (root, registry) = empty_registry();
        let mut config = spawnable_config();
        let lead = config
            .members
            .iter_mut()
            .find(|member| member.is_lead)
            .expect("lead member");
        lead.env.insert("CHAN_AGENT".into(), "opencode".into());

        let spawn = spawn_team(&registry, root.path(), "new-team-1", &config, false, None);
        let poke = spawn
            .pokes
            .iter()
            .find(|poke| poke.member == "@@Lead")
            .expect("lead identity poke");
        let writes = &poke.writes;
        assert_eq!(writes.len(), 1, "opencode has raw-write cost one");
        assert!(
            writes[0].starts_with("\x1b[200~# Team work") && writes[0].contains("You are @@Lead"),
            "opencode lead body starts inside bracketed paste: {writes:?}"
        );
        assert!(
            writes[0].ends_with("\n\x1b[201~\r"),
            "opencode lead submits after bracketed paste: {writes:?}"
        );
    }

    #[test]
    fn a_bootstrap_path_holding_a_bracket_end_cannot_end_its_paste_early() {
        // The identity poke names the team directory, a path whose bytes the
        // user chose; a bracketed delivery turns its control bytes into
        // spaces like any other submitted text.
        let (root, registry) = empty_registry();
        let config = spawnable_config();
        let dir = "evil\x1b[201~\x03dir";
        let spawn = spawn_team(&registry, root.path(), dir, &config, false, None);
        let poke = spawn
            .pokes
            .iter()
            .find(|poke| poke.member == "@@Alice")
            .expect("the codex worker's identity poke");
        assert_eq!(poke.writes.len(), 1, "{:?}", poke.writes);
        let write = &poke.writes[0];
        assert!(
            write.starts_with("\x1b[200~# Team work") && write.ends_with("\n\x1b[201~\r"),
            "one bracketed paste, then the submit: {write:?}"
        );
        assert_eq!(
            write.matches("\x1b[201~").count(),
            1,
            "one closing bracket: {write:?}"
        );
        assert!(
            write.contains("evil [201~ dir"),
            "the path's control bytes are spaces: {write:?}"
        );
    }

    #[test]
    fn spawn_team_muse_lead_gets_one_bracketed_write() {
        let (root, registry) = empty_registry();
        let mut config = spawnable_config();
        let lead = config
            .members
            .iter_mut()
            .find(|member| member.is_lead)
            .expect("lead member");
        lead.env.insert("CHAN_AGENT".into(), "muse".into());

        let spawn = spawn_team(&registry, root.path(), "new-team-1", &config, false, None);
        let writes: Vec<&str> = spawn
            .pokes
            .iter()
            .filter(|poke| poke.member == "@@Lead")
            .flat_map(|poke| poke.writes.iter().map(String::as_str))
            .collect();
        assert_eq!(
            writes.len(),
            1,
            "a muse lead's identity poke is one write: {writes:?}"
        );
        assert!(
            writes[0].starts_with("\x1b[200~# Team work") && writes[0].contains("You are @@Lead"),
            "the muse lead body starts inside bracketed paste: {writes:?}"
        );
        assert!(
            writes[0].ends_with("\n\x1b[201~\r"),
            "the muse lead submits after the bracketed paste: {writes:?}"
        );
    }

    // The open_survey frame must carry the target tab as camelCase
    // `tabName`. A green compile alone would not catch a snake_case
    // drift, so pin the wire string here.
    #[test]
    fn open_survey_frame_serializes_tab_name_as_camel_case_tabname() {
        let spec = SurveySpec {
            survey_id: "sid-1".into(),
            title: None,
            body_markdown: "pick one".into(),
            options: vec!["a".into(), "b".into()],
        };
        // `--tab-name=X` -> the frame carries `tabName`.
        let with_tab = serde_json::to_value(WindowCommand::OpenSurvey {
            survey: spec.clone(),
            tab_name: Some("@@Probe".into()),
        })
        .expect("serialize open_survey");
        assert_eq!(with_tab["command"], "open_survey");
        assert_eq!(with_tab["tabName"], "@@Probe");
        assert!(
            with_tab.get("tab_name").is_none(),
            "wire field must be camelCase tabName, not tab_name"
        );
        // No specific tab -> `tabName` is omitted; the SPA keeps its window-wide
        // fallback.
        let without_tab = serde_json::to_value(WindowCommand::OpenSurvey {
            survey: spec,
            tab_name: None,
        })
        .expect("serialize open_survey");
        assert!(
            without_tab.get("tabName").is_none(),
            "None tab_name omits the field"
        );
    }

    #[test]
    fn close_survey_frame_serializes_reason_and_camel_case_fields() {
        let with_tab = serde_json::to_value(WindowCommand::CloseSurvey {
            survey_id: "sid-1".into(),
            reason: SurveyCloseReason::TimedOut,
            tab_name: Some("@@Probe".into()),
        })
        .expect("serialize close_survey");
        assert_eq!(with_tab["command"], "close_survey");
        assert_eq!(with_tab["surveyId"], "sid-1");
        assert_eq!(with_tab["reason"], "timed_out");
        assert_eq!(with_tab["tabName"], "@@Probe");
        assert!(
            with_tab.get("survey_id").is_none() && with_tab.get("tab_name").is_none(),
            "wire fields must stay camelCase"
        );

        let without_tab = serde_json::to_value(WindowCommand::CloseSurvey {
            survey_id: "sid-2".into(),
            reason: SurveyCloseReason::AnsweredElsewhere,
            tab_name: None,
        })
        .expect("serialize close_survey");
        assert_eq!(without_tab["reason"], "answered_elsewhere");
        assert!(without_tab.get("tabName").is_none());
    }

    #[test]
    fn survey_sync_frame_lists_open_surveys_in_the_open_survey_shape() {
        let bus = crate::survey::SurveyBus::new();
        let spec = |survey_id: &str| SurveySpec {
            survey_id: survey_id.into(),
            title: Some("Pick".into()),
            body_markdown: "pick one".into(),
            options: vec!["a".into(), "b".into()],
        };
        let _tab = bus.record_open(&["win-a".into()], Some("@@Probe"), &spec("sid-1"));
        let _group = bus.record_open(&["win-a".into(), "win-b".into()], None, &spec("sid-2"));

        let frame: Value =
            serde_json::from_str(&survey_sync_frame("win-a", &bus).expect("encode survey_sync"))
                .expect("json frame");
        // The `/ws` pump reads the target off the frame's prefix.
        assert_eq!(frame["type"], "window_command");
        assert_eq!(frame["window_id"], "win-a");
        assert_eq!(frame["command"], "survey_sync");
        let surveys = frame["surveys"].as_array().expect("surveys array");
        assert_eq!(surveys.len(), 2);
        assert_eq!(surveys[0]["survey"]["surveyId"], "sid-1");
        assert_eq!(surveys[0]["survey"]["bodyMarkdown"], "pick one");
        assert_eq!(
            surveys[0]["survey"]["options"],
            serde_json::json!(["a", "b"])
        );
        assert_eq!(surveys[0]["tabName"], "@@Probe");
        assert!(
            surveys[0].get("tab_name").is_none(),
            "wire field must be camelCase tabName, not tab_name"
        );
        assert_eq!(surveys[1]["survey"]["surveyId"], "sid-2");
        assert!(
            surveys[1].get("tabName").is_none(),
            "a group survey's entry omits tabName, as its open_survey does"
        );

        // A window with nothing open still gets the frame, with an empty list:
        // the empty set is what closes a stale overlay.
        let empty: Value =
            serde_json::from_str(&survey_sync_frame("win-c", &bus).expect("encode survey_sync"))
                .expect("json frame");
        assert_eq!(empty["command"], "survey_sync");
        assert_eq!(empty["surveys"], serde_json::json!([]));
        let raw = survey_sync_frame("win-c", &bus).unwrap();
        assert!(
            raw.starts_with(r#"{"type":"window_command","window_id":"win-c","#),
            "the frame keeps the prefix the /ws pump filters on: {raw}"
        );
    }

    #[test]
    fn a_reply_takes_its_survey_out_of_every_later_sync() {
        let bus = crate::survey::SurveyBus::new();
        let (survey_id, _reply_rx) = bus.register();
        let spec = SurveySpec {
            survey_id: survey_id.clone(),
            ..survey_spec("answered in win-a")
        };
        // The handler's record, held as the handler holds it until the reply
        // wakes it.
        let _open = bus.record_open(&["win-a".into(), "win-b".into()], None, &spec);
        assert!(bus.complete_survey(
            &survey_id,
            SurveyReply::Option {
                survey_id: survey_id.clone(),
                option_index: 0,
                option_label: "ok".into(),
            },
        ));

        // The reply is accepted before the handler wakes to push its close.
        // A sync lists only surveys the server still waits on, so it must
        // omit this one in both windows even while the handler holds its
        // open guard.
        for window_id in ["win-a", "win-b"] {
            let sync: Value = serde_json::from_str(
                &survey_sync_frame(window_id, &bus).expect("encode survey_sync"),
            )
            .expect("json frame");
            assert_eq!(
                sync["surveys"],
                serde_json::json!([]),
                "{window_id}'s sync lists a survey whose reply was accepted: {sync}"
            );
        }
    }

    #[tokio::test]
    async fn group_survey_timeout_closes_each_target_window() {
        let (_root, registry) = empty_registry();
        for (tab_name, window_id) in [("@@A", "win-a"), ("@@B", "win-b")] {
            registry
                .create(CreateOptions {
                    size: PtySize {
                        cols: 80,
                        rows: 24,
                        pixel_width: 0,
                        pixel_height: 0,
                    },
                    tab_name: Some(tab_name.into()),
                    tab_group: Some("alpha".into()),
                    window_id: Some(window_id.into()),
                    mcp_env: true,
                    cwd: None,
                    command: None,
                    env: Default::default(),
                    profile: None,
                })
                .expect("spawn survey target");
        }
        let registry = Arc::new(registry);
        let events_tx = broadcast::channel(16).0;
        let mut rx = events_tx.subscribe();
        let survey_bus = Arc::new(crate::survey::SurveyBus::new());
        let response = handle_survey(
            SurveySpec {
                survey_id: String::new(),
                title: None,
                body_markdown: "pick one".into(),
                options: vec!["a".into()],
            },
            None,
            Some("alpha"),
            0,
            &events_tx,
            &survey_bus,
            Some(&registry),
        )
        .await;

        assert!(matches!(response, ControlResponse::Timeout { .. }));
        let mut frames = Vec::new();
        while let Ok(raw) = rx.try_recv() {
            frames.push(serde_json::from_str::<serde_json::Value>(&raw).unwrap());
        }
        let opens = frames
            .iter()
            .filter(|frame| frame["command"] == "open_survey")
            .collect::<Vec<_>>();
        let closes = frames
            .iter()
            .filter(|frame| frame["command"] == "close_survey")
            .collect::<Vec<_>>();
        assert_eq!(opens.len(), 2, "group survey opens in each target window");
        assert_eq!(closes.len(), 2, "timeout closes each target window");
        assert!(closes.iter().all(|frame| frame["reason"] == "timed_out"));
        assert!(
            closes.iter().all(|frame| frame.get("tabName").is_none()),
            "group survey close stays window-wide"
        );
    }

    #[tokio::test]
    async fn an_answered_survey_closes_in_every_target_window() {
        // A group survey open in win-a and win-b, answered in win-a. The
        // close reaches both: win-b's overlay is stale, and another instance
        // of win-a may show it too. The answering instance clears its overlay
        // when its reply settles; a close received while that reply is
        // pending is left to the settlement.
        let (_root, registry) = empty_registry();
        for (tab_name, window_id) in [("@@A", "win-a"), ("@@B", "win-b")] {
            registry
                .create(CreateOptions {
                    size: PtySize {
                        cols: 80,
                        rows: 24,
                        pixel_width: 0,
                        pixel_height: 0,
                    },
                    tab_name: Some(tab_name.into()),
                    tab_group: Some("alpha".into()),
                    window_id: Some(window_id.into()),
                    mcp_env: true,
                    cwd: None,
                    command: None,
                    env: Default::default(),
                    profile: None,
                })
                .expect("spawn survey target");
        }
        let registry = Arc::new(registry);
        // Anchor the frame type: unlike the direct-await tests, the join! below
        // defers the inference that would otherwise fix it to String.
        let events_tx: broadcast::Sender<String> = broadcast::channel(16).0;
        let mut rx = events_tx.subscribe();
        let survey_bus = Arc::new(crate::survey::SurveyBus::new());

        // `handle_survey` blocks awaiting the reply, so answer it concurrently
        // on the same task (no spawn, so the borrows stay simple).
        let answer = async {
            // Recover the server-minted id from the first open_survey frame.
            let survey_id = loop {
                let raw = rx.recv().await.expect("open frame");
                let frame: serde_json::Value = serde_json::from_str(&raw).unwrap();
                if frame["command"] == "open_survey" {
                    break frame["survey"]["surveyId"].as_str().unwrap().to_string();
                }
            };
            assert!(survey_bus.complete_survey(
                &survey_id,
                SurveyReply::Option {
                    survey_id: survey_id.clone(),
                    option_index: 0,
                    option_label: "a".into(),
                },
            ));
        };
        let (response, ()) = tokio::join!(
            handle_survey(
                SurveySpec {
                    survey_id: String::new(),
                    title: None,
                    body_markdown: "pick one".into(),
                    options: vec!["a".into()],
                },
                None,
                Some("alpha"),
                30,
                &events_tx,
                &survey_bus,
                Some(&registry),
            ),
            answer,
        );

        assert!(matches!(response, ControlResponse::Ok { .. }));
        let mut closes = Vec::new();
        while let Ok(raw) = rx.try_recv() {
            let frame: serde_json::Value = serde_json::from_str(&raw).unwrap();
            if frame["command"] == "close_survey" {
                closes.push(frame);
            }
        }
        let mut windows = closes
            .iter()
            .map(|frame| frame["window_id"].as_str().expect("window id"))
            .collect::<Vec<_>>();
        windows.sort_unstable();
        assert_eq!(
            windows,
            ["win-a", "win-b"],
            "the answered close reaches every target window, the answering one included"
        );
        assert!(closes
            .iter()
            .all(|frame| frame["reason"] == "answered_elsewhere"));
    }

    /// A registry holding one live session named `@@T` owned by `win-a`,
    /// the single survey target the FIFO tests address.
    fn single_tab_registry() -> (tempfile::TempDir, Arc<TerminalRegistry>) {
        let (root, registry) = empty_registry();
        registry
            .create(CreateOptions {
                size: PtySize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: Some("@@T".into()),
                tab_group: None,
                window_id: Some("win-a".into()),
                mcp_env: true,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .expect("spawn survey target");
        (root, Arc::new(registry))
    }

    /// A minimal one-option spec whose body names the survey, so a test can
    /// tell overlays apart on the frame stream.
    fn survey_spec(body: &str) -> SurveySpec {
        SurveySpec {
            survey_id: String::new(),
            title: None,
            body_markdown: body.into(),
            options: vec!["ok".into()],
        }
    }

    async fn recv_command(
        rx: &mut broadcast::Receiver<String>,
        command: &str,
    ) -> serde_json::Value {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let raw = rx.recv().await.expect("window command");
                let frame: serde_json::Value = serde_json::from_str(&raw).unwrap();
                if frame["command"] == command {
                    return frame;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {command}"))
    }

    #[tokio::test(start_paused = true)]
    async fn export_client_eof_retires_the_job_and_stops_its_window() {
        let ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace);
        let _live = ctx.session_registry.join("w-export", true, None).guard;
        let mut events = ctx.events_tx.subscribe();
        let bus = Arc::clone(&ctx.window_bus);
        let (mut client, server) = tokio::io::duplex(4096);
        let task = tokio::spawn(serve_test_connection(server, ctx));
        let mut request = serde_json::to_vec(&serde_json::json!({
            "type": "export",
            "path": "notes/doc.md",
            "format": "pdf",
            "window_id": "w-export",
            "cancel_on_eof": true
        }))
        .unwrap();
        request.push(b'\n');
        client.write_all(&request).await.unwrap();
        let frame = recv_command(&mut events, "export-job").await;
        let id = frame["id"].as_str().expect("export job id").to_string();
        drop(client);
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        assert!(task.is_finished(), "export stayed parked after client EOF");
        task.await.unwrap();
        let stop = recv_command(&mut events, "export-stop").await;
        assert_eq!(stop["id"], id);
        assert!(!bus.complete(&id, serde_json::json!({ "ok": true, "out": "late.pdf" })));
    }

    #[tokio::test(start_paused = true)]
    async fn old_export_client_half_close_does_not_cancel_its_job() {
        let ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace);
        let _live = ctx.session_registry.join("w-export", true, None).guard;
        let mut events = ctx.events_tx.subscribe();
        let bus = Arc::clone(&ctx.window_bus);
        let (mut client, server) = tokio::io::duplex(4096);
        let task = tokio::spawn(serve_test_connection(server, ctx));
        let mut request = serde_json::to_vec(&serde_json::json!({
            "type": "export",
            "path": "notes/doc.md",
            "format": "pdf"
        }))
        .unwrap();
        request.push(b'\n');
        client.write_all(&request).await.unwrap();
        client.shutdown().await.unwrap();
        let frame = recv_command(&mut events, "export-job").await;
        let id = frame["id"].as_str().expect("export job id");
        assert!(bus.complete(
            id,
            serde_json::json!({ "ok": true, "out": "notes/doc.pdf" }),
        ));
        let mut line = String::new();
        BufReader::new(&mut client)
            .read_line(&mut line)
            .await
            .expect("export response read");
        assert!(matches!(
            serde_json::from_str::<ControlResponse>(&line).unwrap(),
            ControlResponse::Export { out_path, .. } if out_path == "notes/doc.pdf"
        ));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn cancel_on_eof_releases_an_open_survey_and_its_turn() {
        let (_root, registry) = single_tab_registry();
        let mut ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace);
        Arc::get_mut(&mut ctx.terminal_registry)
            .expect("unshared registry cell")
            .set(registry)
            .expect("set terminal registry");
        let mut events = ctx.events_tx.subscribe();
        let survey_bus = ctx.survey_bus.clone();
        let (mut client, server) = tokio::io::duplex(4096);
        let mut task = tokio::spawn(serve_test_connection(server, ctx));
        let mut request = serde_json::to_vec(&serde_json::json!({
            "type": "term_survey",
            "tab_name": "@@T",
            "spec": {
                "surveyId": "",
                "title": null,
                "bodyMarkdown": "client exits",
                "options": ["ok"]
            },
            "timeout_secs": 600,
            "cancel_on_eof": true
        }))
        .unwrap();
        request.push(b'\n');
        client.write_all(&request).await.unwrap();

        let open = recv_command(&mut events, "open_survey").await;
        let survey_id = open["survey"]["surveyId"]
            .as_str()
            .expect("survey id")
            .to_string();
        assert_eq!(
            open_survey_ids(&survey_bus, "win-a"),
            vec![survey_id.clone()]
        );
        let key = crate::survey::survey_queue_key(&["win-a".into()], Some("@@T"));
        let queued_probe = match survey_bus.enqueue_turn(key.clone()) {
            crate::survey::SurveyTurn::Wait(guard, _) => guard,
            crate::survey::SurveyTurn::Ready(_) => {
                panic!("handler did not hold the expected survey turn")
            }
            crate::survey::SurveyTurn::Full => panic!("expected one held survey turn"),
        };
        drop(queued_probe);
        drop(client);
        match tokio::time::timeout(std::time::Duration::from_secs(3), &mut task).await {
            Ok(result) => result.expect("survey handler task"),
            Err(_) => {
                task.abort();
                panic!("flagged survey stayed parked after its client exited");
            }
        }

        let close = recv_command(&mut events, "close_survey").await;
        assert_eq!(close["surveyId"], survey_id);
        assert_eq!(close["reason"], "cancelled");
        assert!(
            open_survey_ids(&survey_bus, "win-a").is_empty(),
            "the EOF close leaves the open record"
        );
        assert!(!survey_bus.complete_survey(
            &survey_id,
            SurveyReply::Dismissed {
                survey_id: survey_id.clone(),
            },
        ));
        assert!(matches!(
            survey_bus.enqueue_turn(key),
            crate::survey::SurveyTurn::Ready(_)
        ));
    }

    #[tokio::test]
    async fn cancel_on_eof_clears_a_pending_handover() {
        let ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace);
        let _leader = ctx.session_registry.join("leader", true, None).guard;
        let _follower = ctx.session_registry.join("follower", false, None).guard;
        let mut events = ctx.events_tx.subscribe();
        let session_registry = ctx.session_registry.clone();
        let handover_bus = ctx.handover_bus.clone();
        let (mut client, server) = tokio::io::duplex(4096);
        let mut task = tokio::spawn(serve_test_connection(server, ctx));
        let mut request = serde_json::to_vec(&serde_json::json!({
            "type": "session_handover",
            "window_id": "follower",
            "timeout_secs": 600,
            "cancel_on_eof": true
        }))
        .unwrap();
        request.push(b'\n');
        client.write_all(&request).await.unwrap();

        let prompt = recv_command(&mut events, "handover_prompt").await;
        assert!(session_registry.pending_for_leader("leader").is_some());
        drop(client);
        match tokio::time::timeout(std::time::Duration::from_secs(3), &mut task).await {
            Ok(result) => result.expect("handover handler task"),
            Err(_) => {
                task.abort();
                panic!("flagged handover stayed parked after its client exited");
            }
        }
        assert!(session_registry.pending_for_leader("leader").is_none());

        let request_id = prompt["request_id"].as_str().expect("request id");
        assert!(!handover_bus.complete(request_id, HandoverReply::Accept));
        let (fresh_id, _fresh_rx) = handover_bus.register();
        assert!(session_registry
            .request_handover(&fresh_id, "follower", None)
            .is_ok());
        handover_bus.cancel(&fresh_id);
        session_registry.cancel_handover(&fresh_id);
    }

    #[tokio::test]
    async fn missing_cancel_on_eof_keeps_a_half_closed_survey_alive() {
        let (_root, registry) = single_tab_registry();
        let mut ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace);
        Arc::get_mut(&mut ctx.terminal_registry)
            .expect("unshared registry cell")
            .set(registry)
            .expect("set terminal registry");
        let mut events = ctx.events_tx.subscribe();
        let survey_bus = ctx.survey_bus.clone();
        let (mut client, server) = tokio::io::duplex(4096);
        let task = tokio::spawn(serve_test_connection(server, ctx));
        let mut request = serde_json::to_vec(&serde_json::json!({
            "type": "term_survey",
            "tab_name": "@@T",
            "spec": {
                "surveyId": "",
                "title": null,
                "bodyMarkdown": "old client",
                "options": ["ok"]
            },
            "timeout_secs": 600
        }))
        .unwrap();
        request.push(b'\n');
        client.write_all(&request).await.unwrap();
        client.shutdown().await.unwrap();

        let open = recv_command(&mut events, "open_survey").await;
        let survey_id = open["survey"]["surveyId"]
            .as_str()
            .expect("survey id")
            .to_string();
        assert!(survey_bus.complete_survey(
            &survey_id,
            SurveyReply::Option {
                survey_id: survey_id.clone(),
                option_index: 0,
                option_label: "ok".into(),
            },
        ));
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            BufReader::new(&mut client).read_line(&mut line),
        )
        .await
        .expect("response wait")
        .expect("response read");
        assert!(matches!(
            serde_json::from_str::<ControlResponse>(&line).unwrap(),
            ControlResponse::Ok { message } if message == "ok"
        ));
        tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .expect("handler join")
            .expect("handler task");
    }

    /// A test state whose `/ws` broadcast holds `capacity` frames per socket,
    /// so a test decides whether a socket can lag.
    fn survey_ws_state(capacity: usize) -> Arc<crate::state::AppState> {
        let mut state = crate::state::test_support::make_test_state(false);
        Arc::get_mut(&mut state)
            .expect("unshared test state")
            .events_tx = broadcast::channel(capacity).0;
        state
    }

    /// Serve the `/ws` event route over `state` on a loopback port.
    async fn serve_ws_route(state: Arc<crate::state::AppState>) -> std::net::SocketAddr {
        let app = axum::Router::new()
            .route("/ws", axum::routing::get(crate::routes::ws_upgrade))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind /ws route");
        let address = listener.local_addr().expect("/ws route address");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve /ws route");
        });
        address
    }

    type WsClient = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// Attach a window's event socket the way the SPA does (`/ws?w=<id>`).
    async fn attach_window(address: std::net::SocketAddr, window_id: &str) -> WsClient {
        tokio_tungstenite::connect_async(format!("ws://{address}/ws?w={window_id}"))
            .await
            .expect("attach /ws")
            .0
    }

    fn identify_sync_context(state: &Arc<crate::state::AppState>) -> ControlSocketCtx {
        let mut ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::TerminalOnly);
        ctx.events_tx = state.events_tx.clone();
        ctx.window_bus = state.window_bus.clone();
        ctx.client_sessions = state.client_sessions.clone();
        ctx
    }

    async fn identify_for_sync<F>(
        ctx: &ControlSocketCtx,
        window: &str,
        eof: &mut F,
    ) -> ControlResponse
    where
        F: std::future::Future<Output = ()> + Unpin,
    {
        handle_client_self(
            ctx,
            window.into(),
            None,
            None,
            false,
            true,
            ClientWait {
                client_eof: eof,
                timeout_secs: 30,
            },
        )
        .await
    }

    async fn recv_identify_sync(socket: &mut WsClient) -> Option<Value> {
        use futures::StreamExt;
        let mut seen = Vec::new();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(message) = socket.next().await {
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message.unwrap() {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if frame["type"] == "session_identify_sync" {
                        return Some(frame);
                    }
                    seen.push(frame);
                }
            }
            None
        })
        .await
        .ok()
        .flatten();
        if result.is_none() {
            eprintln!("no session_identify_sync; observed {seen:?}");
        }
        result
    }

    fn identify_sync_expected(mut ids: Vec<String>) -> Option<Value> {
        ids.sort();
        Some(serde_json::json!({ "type": "session_identify_sync", "request_ids": ids }))
    }

    #[test]
    fn identify_start_prefix_reads_only_the_serialized_start() {
        use crate::routes::identification_start_request;
        let start = serialize_window_command(
            "win-a",
            WindowCommand::SessionIdentify {
                request_id: "win-123".into(),
            },
        )
        .unwrap();
        assert_eq!(
            start,
            r#"{"type":"window_command","window_id":"win-a","command":"session_identify","request_id":"win-123"}"#,
        );
        assert_eq!(identification_start_request(&start), Some("win-123"));
        let end = serialize_window_command(
            "win-a",
            WindowCommand::SessionIdentifyEnd {
                request_id: "win-123".into(),
            },
        )
        .unwrap();
        assert_eq!(identification_start_request(&end), None);
        let other = serialize_window_command(
            "win-a",
            WindowCommand::ClipboardWrite {
                request_id: "win-456".into(),
                mime: "text/plain".into(),
                data_b64: "aGVsbG8=".into(),
            },
        )
        .unwrap();
        assert_eq!(identification_start_request(&other), None);
        assert_eq!(
            identification_start_request(r#"{"type":"watch","paths":[]}"#),
            None
        );
    }

    async fn recv_identify_commands_until(
        socket: &mut WsClient,
        request_id: &str,
        stop: &str,
    ) -> Vec<String> {
        use futures::StreamExt;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut commands = Vec::new();
            while let Some(message) = socket.next().await {
                let tokio_tungstenite::tungstenite::Message::Text(text) = message.unwrap() else {
                    continue;
                };
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["type"] == stop {
                    return commands;
                }
                if frame["type"] == "window_command" && frame["request_id"] == request_id {
                    let command = frame["command"].as_str().unwrap();
                    commands.push(command.to_owned());
                    if command == stop {
                        return commands;
                    }
                }
            }
            panic!("socket ended before {stop}; commands: {commands:?}");
        })
        .await
        .expect("identification frame barrier")
    }

    #[tokio::test]
    async fn identify_start_retired_before_lag_sync_is_not_forwarded() {
        let state = survey_ws_state(2);
        let ctx = identify_sync_context(&state);
        let _a = ctx
            .client_sessions
            .connect(Some("a"), "win-a", "events")
            .unwrap();
        let _b = ctx
            .client_sessions
            .connect(Some("b"), "win-a", "events")
            .unwrap();
        let address = serve_ws_route(state.clone()).await;
        let mut socket = attach_window(address, "win-a").await;
        assert_eq!(
            recv_identify_sync(&mut socket).await,
            identify_sync_expected(vec![])
        );
        // No yield: the capacity-two receiver loses filler but retains start and end.
        for n in 0..3 {
            state
                .events_tx
                .send(format!(r#"{{"type":"lag_filler","n":{n}}}"#))
                .unwrap();
        }
        let mut eof = std::future::pending();
        let mut request = Box::pin(identify_for_sync(&ctx, "win-a", &mut eof));
        assert!(futures::poll!(request.as_mut()).is_pending());
        let ids = ctx.window_bus.identifications_for_window("win-a");
        assert_eq!(ids.len(), 1);
        let id = &ids[0];
        drop(request);
        assert!(ctx
            .window_bus
            .identifications_for_window("win-a")
            .is_empty());
        assert_eq!(
            recv_identify_sync(&mut socket).await,
            identify_sync_expected(vec![])
        );
        assert_eq!(
            recv_identify_commands_until(&mut socket, id, "session_identify_end").await,
            vec!["session_identify_end"],
        );
    }

    #[tokio::test]
    async fn identify_start_retired_before_attach_sync_is_not_forwarded() {
        let state = survey_ws_state(16);
        let _a = state
            .client_sessions
            .connect(Some("a"), "win-a", "events")
            .unwrap();
        let _b = state
            .client_sessions
            .connect(Some("b"), "win-a", "events")
            .unwrap();
        let id = Arc::new(std::sync::OnceLock::new());
        let observed_id = id.clone();
        let app = axum::Router::new()
            .route("/ws", axum::routing::get(crate::routes::ws_upgrade))
            .with_state(state.clone())
            .layer(axum::middleware::map_response(
                move |response: axum::response::Response| {
                    let state = state.clone();
                    let id = id.clone();
                    async move {
                        // The route subscribed, but Hyper cannot upgrade until this response returns.
                        let ctx = identify_sync_context(&state);
                        let mut eof = std::future::pending();
                        let mut request = Box::pin(identify_for_sync(&ctx, "win-a", &mut eof));
                        assert!(futures::poll!(request.as_mut()).is_pending());
                        let ids = ctx.window_bus.identifications_for_window("win-a");
                        assert_eq!(ids.len(), 1);
                        id.set(ids[0].clone()).unwrap();
                        drop(request);
                        assert!(ctx
                            .window_bus
                            .identifications_for_window("win-a")
                            .is_empty());
                        response
                    }
                },
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut socket = attach_window(address, "win-a").await;
        assert_eq!(
            recv_identify_sync(&mut socket).await,
            identify_sync_expected(vec![])
        );
        let commands = recv_identify_commands_until(
            &mut socket,
            observed_id.get().unwrap(),
            "session_identify_end",
        )
        .await;
        server.abort();
        assert_eq!(commands, vec!["session_identify_end"]);
    }

    async fn identify_live_start_after_sync(lag: bool) {
        let state = survey_ws_state(2);
        let ctx = identify_sync_context(&state);
        let _a = ctx
            .client_sessions
            .connect(Some("a"), "win-a", "events")
            .unwrap();
        let _b = ctx
            .client_sessions
            .connect(Some("b"), "win-a", "events")
            .unwrap();
        let address = serve_ws_route(state.clone()).await;
        let mut socket = attach_window(address, "win-a").await;
        assert_eq!(
            recv_identify_sync(&mut socket).await,
            identify_sync_expected(vec![])
        );
        // No yield until both the start and its barrier are in the receiver.
        if lag {
            for n in 0..3 {
                state
                    .events_tx
                    .send(format!(r#"{{"type":"lag_filler","n":{n}}}"#))
                    .unwrap();
            }
        }
        let mut eof = std::future::pending();
        let mut request = Box::pin(identify_for_sync(&ctx, "win-a", &mut eof));
        assert!(futures::poll!(request.as_mut()).is_pending());
        let ids = ctx.window_bus.identifications_for_window("win-a");
        assert_eq!(ids.len(), 1);
        state
            .events_tx
            .send(r#"{"type":"identification_barrier"}"#.into())
            .unwrap();
        if lag {
            assert_eq!(
                recv_identify_sync(&mut socket).await,
                identify_sync_expected(ids.clone())
            );
        }
        assert_eq!(
            recv_identify_commands_until(&mut socket, &ids[0], "identification_barrier").await,
            vec!["session_identify"],
        );
        drop(request);
    }

    #[tokio::test]
    async fn identify_start_created_after_sync_is_forwarded() {
        identify_live_start_after_sync(false).await;
    }

    #[tokio::test]
    async fn identify_start_retained_after_including_sync_is_forwarded() {
        identify_live_start_after_sync(true).await;
    }

    #[tokio::test]
    async fn identify_sync_attach_keeps_multiple_requests_separate_by_window() {
        let state = survey_ws_state(16);
        let ctx = identify_sync_context(&state);
        let mut leases = Vec::new();
        for window in ["win-a", "win-b"] {
            for holder in ["work", "home"] {
                leases.push(
                    ctx.client_sessions
                        .connect(Some(holder), window, "events")
                        .unwrap(),
                );
            }
        }
        let mut events = state.events_tx.subscribe();
        let mut eof_a = std::future::pending();
        let mut eof_a2 = std::future::pending();
        let mut eof_b = std::future::pending();
        let mut a = Box::pin(identify_for_sync(&ctx, "win-a", &mut eof_a));
        let mut a2 = Box::pin(identify_for_sync(&ctx, "win-a", &mut eof_a2));
        let mut b = Box::pin(identify_for_sync(&ctx, "win-b", &mut eof_b));
        let mut ids = Vec::new();
        for request in [&mut a, &mut a2, &mut b] {
            assert!(futures::poll!(request.as_mut()).is_pending());
            let open = recv_command(&mut events, "session_identify").await;
            ids.push(open["request_id"].as_str().unwrap().to_owned());
        }
        let address = serve_ws_route(state).await;
        let mut socket_a = attach_window(address, "win-a").await;
        let mut socket_b = attach_window(address, "win-b").await;
        let mut socket_c = attach_window(address, "win-c").await;
        assert_eq!(
            recv_identify_sync(&mut socket_a).await,
            identify_sync_expected(ids[..2].to_vec())
        );
        assert_eq!(
            recv_identify_sync(&mut socket_b).await,
            identify_sync_expected(vec![ids[2].clone()])
        );
        assert_eq!(
            recv_identify_sync(&mut socket_c).await,
            identify_sync_expected(vec![])
        );
        drop(a);
        let mut reattached = attach_window(address, "win-a").await;
        assert_eq!(
            recv_identify_sync(&mut reattached).await,
            identify_sync_expected(vec![ids[1].clone()])
        );
    }

    async fn identify_sync_after_end(end: &str) {
        let state = survey_ws_state(16);
        let ctx = identify_sync_context(&state);
        let _work = ctx
            .client_sessions
            .connect(Some("work"), "win-a", "events")
            .unwrap();
        let home = ctx
            .client_sessions
            .connect(Some("home"), "win-a", "events")
            .unwrap();
        let mut events = state.events_tx.subscribe();
        let (end_tx, end_rx) = tokio::sync::oneshot::channel::<()>();
        let mut eof = Box::pin(async {
            let _ = end_rx.await;
        });
        let mut request = Box::pin(identify_for_sync(&ctx, "win-a", &mut eof));
        assert!(futures::poll!(request.as_mut()).is_pending());
        let open = recv_command(&mut events, "session_identify").await;
        let id = open["request_id"].as_str().unwrap();
        match end {
            "answer" => assert!(ctx
                .window_bus
                .complete(id, serde_json::json!({"client_id": home.id()}))),
            "eof" => end_tx.send(()).unwrap(),
            "timeout" => {
                tokio::time::pause();
                tokio::time::advance(std::time::Duration::from_secs(31)).await;
            }
            _ => unreachable!(),
        }
        let response = request.await;
        match end {
            "answer" => assert!(matches!(response, ControlResponse::Ok { .. })),
            "eof" => assert!(
                matches!(response, ControlResponse::Error { message } if message.contains("cancelled"))
            ),
            "timeout" => {
                tokio::time::resume();
                assert!(matches!(response, ControlResponse::Timeout { .. }));
            }
            _ => unreachable!(),
        }
        let close = recv_command(&mut events, "session_identify_end").await;
        assert_eq!(close["request_id"], id);
        let address = serve_ws_route(state).await;
        let mut socket = attach_window(address, "win-a").await;
        assert_eq!(
            recv_identify_sync(&mut socket).await,
            identify_sync_expected(vec![])
        );
    }

    #[tokio::test]
    async fn identify_sync_attach_after_answer_is_empty() {
        identify_sync_after_end("answer").await;
    }

    #[tokio::test]
    async fn identify_sync_attach_after_eof_is_empty() {
        identify_sync_after_end("eof").await;
    }

    #[tokio::test]
    async fn identify_sync_attach_after_timeout_is_empty() {
        identify_sync_after_end("timeout").await;
    }

    #[tokio::test]
    async fn identify_sync_lag_recovers_pending_and_lost_end() {
        let state = survey_ws_state(2);
        let ctx = identify_sync_context(&state);
        let _work = ctx
            .client_sessions
            .connect(Some("work"), "win-a", "events")
            .unwrap();
        let _home = ctx
            .client_sessions
            .connect(Some("home"), "win-a", "events")
            .unwrap();
        let mut events = state.events_tx.subscribe();
        let mut eof = std::future::pending();
        let mut request = Box::pin(identify_for_sync(&ctx, "win-a", &mut eof));
        assert!(futures::poll!(request.as_mut()).is_pending());
        let open = recv_command(&mut events, "session_identify").await;
        let id = open["request_id"].as_str().unwrap().to_owned();
        let address = serve_ws_route(state.clone()).await;
        let mut socket = attach_window(address, "win-a").await;
        assert_eq!(
            recv_identify_sync(&mut socket).await,
            identify_sync_expected(vec![id.clone()])
        );
        // No yield between sends on this current-thread runtime: the pump's
        // capacity-two receiver must lose a frame.
        for n in 0..3 {
            state
                .events_tx
                .send(format!(r#"{{"type":"lag_filler","n":{n}}}"#))
                .unwrap();
        }
        assert_eq!(
            recv_identify_sync(&mut socket).await,
            identify_sync_expected(vec![id])
        );
        recv_watch_resync(&mut socket, "after identification recovery").await;
        drop(request);
        // The end frame is overwritten before the pump can consume it.
        for n in 0..3 {
            state
                .events_tx
                .send(format!(r#"{{"type":"lag_filler","n":{n}}}"#))
                .unwrap();
        }
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        tokio::time::resume();
        assert_eq!(
            recv_identify_sync(&mut socket).await,
            identify_sync_expected(vec![])
        );
    }

    #[tokio::test]
    async fn identify_sync_is_not_sent_to_an_unnamed_socket() {
        use futures::{SinkExt, StreamExt};
        let state = survey_ws_state(2);
        let address = serve_ws_route(state.clone()).await;
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/ws"))
            .await
            .unwrap();
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"type":"ping"}"#.into(),
            ))
            .await
            .unwrap();
        let mut syncs = Vec::new();
        for wanted in ["pong", "watch_resync"] {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let message = socket.next().await.unwrap().unwrap();
                    if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                        let frame: Value = serde_json::from_str(&text).unwrap();
                        if frame["type"] == "session_identify_sync" {
                            syncs.push(frame.clone());
                        }
                        if frame["type"] == wanted {
                            break;
                        }
                    }
                }
            })
            .await
            .expect("unnamed socket barrier");
            if wanted == "pong" {
                for n in 0..3 {
                    state
                        .events_tx
                        .send(format!(r#"{{"type":"lag_filler","n":{n}}}"#))
                        .unwrap();
                }
            }
        }
        assert_eq!(syncs, Vec::<Value>::new());
    }

    #[test]
    fn survey_open_prefix_reads_only_the_serialized_open() {
        use crate::routes::open_survey_id;
        let mut spec = survey_spec("socket survey");
        spec.survey_id = "survey-123".into();
        let expected = r#"{"type":"window_command","window_id":"win-a","command":"open_survey","survey":{"surveyId":"survey-123","title":null,"bodyMarkdown":"socket survey","options":["ok"]}"#;
        for (tab_name, suffix) in [
            (None, "}"),
            (Some("@@T".to_owned()), r#","tabName":"@@T"}"#),
        ] {
            let open = serialize_window_command(
                "win-a",
                WindowCommand::OpenSurvey {
                    survey: spec.clone(),
                    tab_name,
                },
            )
            .unwrap();
            assert_eq!(open, format!("{expected}{suffix}"));
            assert_eq!(open_survey_id(&open), Some("survey-123"));
        }
        for command in [
            WindowCommand::CloseSurvey {
                survey_id: "survey-123".into(),
                reason: SurveyCloseReason::TimedOut,
                tab_name: Some("@@T".into()),
            },
            WindowCommand::SessionIdentify {
                request_id: "win-123".into(),
            },
        ] {
            assert_eq!(
                open_survey_id(&serialize_window_command("win-a", command).unwrap()),
                None
            );
        }
        assert_eq!(open_survey_id(r#"{"type":"watch","paths":[]}"#), None);
    }

    async fn recv_survey_commands_until(socket: &mut WsClient, stop: &str) -> Vec<String> {
        use futures::StreamExt;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut commands = Vec::new();
            while let Some(message) = socket.next().await {
                let tokio_tungstenite::tungstenite::Message::Text(text) = message.unwrap() else {
                    continue;
                };
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["type"] == stop {
                    return commands;
                }
                if frame["type"] == "window_command"
                    && (frame["survey"]["surveyId"] == "survey-123"
                        || frame["surveyId"] == "survey-123")
                {
                    let command = frame["command"].as_str().unwrap();
                    commands.push(command.to_owned());
                    if command == stop {
                        return commands;
                    }
                }
            }
            panic!("socket ended before {stop}; commands: {commands:?}");
        })
        .await
        .expect("survey frame barrier")
    }

    fn open_survey_for_socket(
        state: &crate::state::AppState,
    ) -> crate::survey::OpenSurveyGuard<'_> {
        let mut spec = survey_spec("socket survey");
        spec.survey_id = "survey-123".into();
        let open = state
            .survey_bus
            .record_open(&["win-a".into()], Some("@@T"), &spec);
        send_window_command(
            "win-a",
            WindowCommand::OpenSurvey {
                survey: spec,
                tab_name: Some("@@T".into()),
            },
            &state.events_tx,
        )
        .unwrap();
        open
    }

    fn close_survey_for_socket(
        state: &crate::state::AppState,
        open: crate::survey::OpenSurveyGuard<'_>,
    ) {
        send_survey_close_commands(
            open,
            &["win-a".into()],
            "survey-123",
            Some("@@T"),
            SurveyCloseReason::TimedOut,
            &state.events_tx,
        );
    }

    #[tokio::test]
    async fn survey_open_retired_before_lag_sync_is_not_forwarded() {
        let state = survey_ws_state(2);
        let address = serve_ws_route(state.clone()).await;
        let mut socket = attach_window(address, "win-a").await;
        assert_eq!(
            recv_survey_sync(&mut socket, "on attach").await["surveys"],
            serde_json::json!([])
        );
        // No yield: the capacity-two receiver loses filler but retains open and close.
        for n in 0..3 {
            state
                .events_tx
                .send(format!(r#"{{"type":"lag_filler","n":{n}}}"#))
                .unwrap();
        }
        let open = open_survey_for_socket(&state);
        close_survey_for_socket(&state, open);
        assert_eq!(
            recv_survey_sync(&mut socket, "after closing before lag recovery").await["surveys"],
            serde_json::json!([])
        );
        assert_eq!(
            recv_survey_commands_until(&mut socket, "close_survey").await,
            vec!["close_survey"]
        );
    }

    #[tokio::test]
    async fn survey_open_retired_before_attach_sync_is_not_forwarded() {
        let state = survey_ws_state(16);
        let app = axum::Router::new()
            .route("/ws", axum::routing::get(crate::routes::ws_upgrade))
            .with_state(state.clone())
            .layer(axum::middleware::map_response(
                move |response: axum::response::Response| {
                    let state = state.clone();
                    async move {
                        // The receiver exists; the upgrade waits for this response.
                        let open = open_survey_for_socket(&state);
                        close_survey_for_socket(&state, open);
                        response
                    }
                },
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut socket = attach_window(address, "win-a").await;
        assert_eq!(
            recv_survey_sync(&mut socket, "on attach after closing").await["surveys"],
            serde_json::json!([])
        );
        let commands = recv_survey_commands_until(&mut socket, "close_survey").await;
        server.abort();
        assert_eq!(commands, vec!["close_survey"]);
    }

    async fn survey_live_open_after_sync(lag: bool) {
        let state = survey_ws_state(2);
        let address = serve_ws_route(state.clone()).await;
        let mut socket = attach_window(address, "win-a").await;
        assert_eq!(
            recv_survey_sync(&mut socket, "on attach").await["surveys"],
            serde_json::json!([])
        );
        // No yield until both the open and its barrier are in the receiver.
        if lag {
            for n in 0..3 {
                state
                    .events_tx
                    .send(format!(r#"{{"type":"lag_filler","n":{n}}}"#))
                    .unwrap();
            }
        }
        let open = open_survey_for_socket(&state);
        state
            .events_tx
            .send(r#"{"type":"survey_barrier"}"#.into())
            .unwrap();
        if lag {
            assert_eq!(
                recv_survey_sync(&mut socket, "while still open").await["surveys"][0]["survey"]
                    ["surveyId"],
                "survey-123"
            );
        }
        assert_eq!(
            recv_survey_commands_until(&mut socket, "survey_barrier").await,
            vec!["open_survey"]
        );
        close_survey_for_socket(&state, open);
    }

    #[tokio::test]
    async fn survey_open_created_after_sync_is_forwarded() {
        survey_live_open_after_sync(false).await;
    }

    #[tokio::test]
    async fn survey_open_retained_after_including_sync_is_forwarded() {
        survey_live_open_after_sync(true).await;
    }

    /// Read the socket until a `survey_sync` window command arrives, and fail
    /// naming `moment` and every frame seen when none comes.
    async fn recv_survey_sync(socket: &mut WsClient, moment: &str) -> serde_json::Value {
        use futures::StreamExt;
        let mut seen = Vec::new();
        let found = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(message) = socket.next().await {
                let tokio_tungstenite::tungstenite::Message::Text(text) =
                    message.expect("/ws frame")
                else {
                    continue;
                };
                let frame: serde_json::Value = serde_json::from_str(&text).expect("json frame");
                if frame["type"] == "window_command" && frame["command"] == "survey_sync" {
                    return Some(frame);
                }
                seen.push(frame);
            }
            None
        })
        .await;
        match found {
            Ok(Some(frame)) => frame,
            _ => panic!("the socket got no survey_sync {moment}; frames seen: {seen:?}"),
        }
    }

    /// Observe the recovery cue on the actual `/ws` pump, not just its wire
    /// constant. Any broadcast frames buffered after a lag may arrive first.
    async fn recv_watch_resync(socket: &mut WsClient, moment: &str) -> serde_json::Value {
        use futures::StreamExt;
        let mut seen = Vec::new();
        let found = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(message) = socket.next().await {
                let tokio_tungstenite::tungstenite::Message::Text(text) =
                    message.expect("/ws frame")
                else {
                    continue;
                };
                let frame: serde_json::Value = serde_json::from_str(&text).expect("json frame");
                if frame["type"] == "watch_resync" {
                    return Some(frame);
                }
                seen.push(frame);
            }
            None
        })
        .await;
        match found {
            Ok(Some(frame)) => frame,
            _ => panic!("the socket got no watch_resync {moment}; frames seen: {seen:?}"),
        }
    }

    /// Read the socket until a `command` window command arrives, and fail
    /// naming `moment` and every frame seen when none comes.
    async fn recv_socket_command(
        socket: &mut WsClient,
        command: &str,
        moment: &str,
    ) -> serde_json::Value {
        use futures::StreamExt;
        let mut seen = Vec::new();
        let found = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(message) = socket.next().await {
                let tokio_tungstenite::tungstenite::Message::Text(text) =
                    message.expect("/ws frame")
                else {
                    continue;
                };
                let frame: serde_json::Value = serde_json::from_str(&text).expect("json frame");
                if frame["type"] == "window_command" && frame["command"] == command {
                    return Some(frame);
                }
                seen.push(frame);
            }
            None
        })
        .await;
        match found {
            Ok(Some(frame)) => frame,
            _ => panic!("the socket got no {command} {moment}; frames seen: {seen:?}"),
        }
    }

    // Two SPA instances can share one window id, co-viewers of that window. A
    // survey raised there shows in both, so when one instance answers, the
    // other must be told it closed. The close reaches the answering instance
    // too, which clears its overlay when its reply settles; a close received
    // while that reply is pending is left to the settlement.
    #[tokio::test]
    async fn every_co_viewer_of_the_answering_window_is_told_the_survey_closed() {
        let (_root, registry) = single_tab_registry();
        let state = survey_ws_state(64);
        let address = serve_ws_route(state.clone()).await;
        let mut answering = attach_window(address, "win-a").await;
        let mut co_viewer = attach_window(address, "win-a").await;
        // Each socket's attach sync is built after it subscribed to the
        // broadcast, so both are subscribed before the survey opens.
        recv_survey_sync(&mut answering, "on the answering instance's attach").await;
        recv_survey_sync(&mut co_viewer, "on the co-viewer's attach").await;

        let mut events = state.events_tx.subscribe();
        let answer = async {
            let open = recv_command(&mut events, "open_survey").await;
            answer_survey(&state.survey_bus, &open, "ok");
            open["survey"]["surveyId"]
                .as_str()
                .expect("server-minted id")
                .to_string()
        };
        let (response, survey_id) = tokio::join!(
            handle_survey(
                survey_spec("answered by one of two co-viewers"),
                Some("@@T"),
                None,
                30,
                &state.events_tx,
                &state.survey_bus,
                Some(&registry),
            ),
            answer,
        );
        assert!(matches!(response, ControlResponse::Ok { .. }));

        let close = recv_socket_command(
            &mut co_viewer,
            "close_survey",
            "on the co-viewer after the other instance of win-a answered",
        )
        .await;
        assert_eq!(close["surveyId"], survey_id.as_str());
        assert_eq!(close["reason"], "answered_elsewhere");
        let own =
            recv_socket_command(&mut answering, "close_survey", "on the answering instance").await;
        assert_eq!(own["surveyId"], survey_id.as_str());
    }

    #[tokio::test]
    async fn a_window_attaching_after_its_survey_timed_out_is_told_it_is_gone() {
        let (_root, registry) = single_tab_registry();
        let state = survey_ws_state(64);
        // The window's socket while the survey is up. The window then goes
        // away, and the socket it attaches afterwards was not subscribed when
        // the deadline's close went out.
        let socket_before = state.events_tx.subscribe();
        let response = handle_survey(
            survey_spec("expires while the window is away"),
            Some("@@T"),
            None,
            0,
            &state.events_tx,
            &state.survey_bus,
            Some(&registry),
        )
        .await;
        assert!(matches!(response, ControlResponse::Timeout { .. }));
        drop(socket_before);

        let address = serve_ws_route(state).await;
        let mut socket = attach_window(address, "win-a").await;
        let sync = recv_survey_sync(&mut socket, "on attach after the timeout").await;
        assert_eq!(sync["window_id"], "win-a");
        assert_eq!(
            sync["surveys"],
            serde_json::json!([]),
            "a timed-out survey must be absent from the attach's sync"
        );
    }

    #[tokio::test]
    async fn a_window_attaching_while_its_survey_is_open_is_told_to_raise_it() {
        let (_root, registry) = single_tab_registry();
        let state = survey_ws_state(64);
        let mut events = state.events_tx.subscribe();
        let handler = tokio::spawn({
            let state = state.clone();
            async move {
                handle_survey(
                    survey_spec("still waiting"),
                    Some("@@T"),
                    None,
                    600,
                    &state.events_tx,
                    &state.survey_bus,
                    Some(&registry),
                )
                .await
            }
        });
        let open = recv_command(&mut events, "open_survey").await;
        let survey_id = open["survey"]["surveyId"]
            .as_str()
            .expect("server-minted id")
            .to_string();

        let address = serve_ws_route(state.clone()).await;
        let mut socket = attach_window(address, "win-a").await;
        let sync = recv_survey_sync(&mut socket, "on attach while the survey is open").await;
        let surveys = sync["surveys"].as_array().expect("surveys array");
        assert_eq!(surveys.len(), 1, "the one open survey is listed: {sync}");
        assert_eq!(surveys[0]["survey"]["surveyId"], survey_id);
        assert_eq!(surveys[0]["survey"]["bodyMarkdown"], "still waiting");
        assert_eq!(surveys[0]["tabName"], "@@T");

        assert!(state.survey_bus.complete_survey(
            &survey_id,
            SurveyReply::Option {
                survey_id: survey_id.clone(),
                option_index: 0,
                option_label: "ok".into(),
            },
        ));
        assert!(matches!(
            handler.await.expect("survey handler"),
            ControlResponse::Ok { .. }
        ));
    }

    #[tokio::test]
    async fn a_survey_answered_in_another_window_is_absent_from_a_later_attach() {
        let (_root, registry) = empty_registry();
        for (tab_name, window_id) in [("@@A", "win-a"), ("@@B", "win-b")] {
            registry
                .create(CreateOptions {
                    size: PtySize {
                        cols: 80,
                        rows: 24,
                        pixel_width: 0,
                        pixel_height: 0,
                    },
                    tab_name: Some(tab_name.into()),
                    tab_group: Some("alpha".into()),
                    window_id: Some(window_id.into()),
                    mcp_env: true,
                    cwd: None,
                    command: None,
                    env: Default::default(),
                    profile: None,
                })
                .expect("spawn survey target");
        }
        let registry = Arc::new(registry);
        let state = survey_ws_state(64);
        // win-a's socket: it sees the open and answers. win-b is away and
        // misses the answered_elsewhere close.
        let mut events = state.events_tx.subscribe();
        let answer = async {
            let open = recv_command(&mut events, "open_survey").await;
            answer_survey(&state.survey_bus, &open, "a");
        };
        let (response, ()) = tokio::join!(
            handle_survey(
                survey_spec("answered in win-a"),
                None,
                Some("alpha"),
                600,
                &state.events_tx,
                &state.survey_bus,
                Some(&registry),
            ),
            answer,
        );
        assert!(matches!(response, ControlResponse::Ok { .. }));

        let address = serve_ws_route(state).await;
        let mut socket = attach_window(address, "win-b").await;
        let sync = recv_survey_sync(&mut socket, "on attach after another window answered").await;
        assert_eq!(sync["window_id"], "win-b");
        assert_eq!(
            sync["surveys"],
            serde_json::json!([]),
            "a survey answered elsewhere must be absent from the attach's sync"
        );
    }

    #[tokio::test]
    async fn a_socket_that_lags_while_its_survey_is_open_is_synced_again() {
        let (_root, registry) = single_tab_registry();
        // Each socket's receiver holds two frames, so a burst of three sent
        // before the pump reads overruns it: its next receive is `Lagged`.
        let state = survey_ws_state(2);
        let mut events = state.events_tx.subscribe();
        let handler = tokio::spawn({
            let state = state.clone();
            async move {
                handle_survey(
                    survey_spec("open while the window falls behind"),
                    Some("@@T"),
                    None,
                    600,
                    &state.events_tx,
                    &state.survey_bus,
                    Some(&registry),
                )
                .await
            }
        });
        let open = recv_command(&mut events, "open_survey").await;
        let survey_id = open["survey"]["surveyId"].as_str().unwrap().to_string();
        let address = serve_ws_route(state.clone()).await;
        let mut socket = attach_window(address, "win-a").await;
        let attached = recv_survey_sync(&mut socket, "on attach").await;
        assert_eq!(attached["surveys"][0]["survey"]["surveyId"], survey_id);

        // The runtime is single-threaded and nothing here awaits, so the
        // pump cannot read between these sends: its receiver overruns.
        for n in 0..3 {
            let _ = state
                .events_tx
                .send(format!(r#"{{"type":"lag_filler","n":{n}}}"#));
        }
        let resynced = recv_survey_sync(&mut socket, "after the socket lagged").await;
        assert_eq!(resynced["window_id"], "win-a");
        let surveys = resynced["surveys"].as_array().expect("surveys array");
        assert_eq!(surveys.len(), 1, "the open survey is re-sent: {resynced}");
        assert_eq!(surveys[0]["survey"]["surveyId"], survey_id);
        assert_eq!(surveys[0]["tabName"], "@@T");
        assert_eq!(
            recv_watch_resync(&mut socket, "after the tagged socket lagged").await,
            serde_json::json!({"type": "watch_resync"}),
        );

        assert!(state.survey_bus.complete_survey(
            &survey_id,
            SurveyReply::Option {
                survey_id: survey_id.clone(),
                option_index: 0,
                option_label: "ok".into(),
            },
        ));
        assert!(matches!(
            handler.await.expect("survey handler"),
            ControlResponse::Ok { .. }
        ));
    }

    #[tokio::test]
    async fn an_untagged_socket_that_lags_gets_a_root_recovery_cue() {
        use futures::{SinkExt, StreamExt};
        let state = survey_ws_state(2);
        let address = serve_ws_route(state.clone()).await;
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/ws"))
            .await
            .expect("attach untagged /ws");
        // The pong is a barrier: the pump has subscribed before the burst.
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"type":"ping"}"#.into(),
            ))
            .await
            .expect("ping /ws");
        let pong = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let message = socket.next().await.expect("/ws open").expect("/ws frame");
                let tokio_tungstenite::tungstenite::Message::Text(text) = message else {
                    continue;
                };
                let frame: serde_json::Value = serde_json::from_str(&text).expect("json frame");
                if frame["type"] == "pong" {
                    break frame;
                }
            }
        })
        .await
        .expect("pong deadline");
        assert_eq!(pong, serde_json::json!({"type": "pong"}));

        // This current-thread test does not yield between sends, so a
        // capacity-two receiver necessarily loses at least one frame.
        for n in 0..3 {
            let _ = state
                .events_tx
                .send(format!(r#"{{"type":"lag_filler","n":{n}}}"#));
        }
        assert_eq!(
            recv_watch_resync(&mut socket, "after the untagged socket lagged").await,
            serde_json::json!({"type": "watch_resync"}),
        );
    }

    /// Each side's socket buffer in the sustained-lag test, small and fixed
    /// (setting it turns the kernel's autotuning off), so a frame much larger
    /// than both cannot be written until the client reads it.
    const SMALL_SOCKET_BUFFER: u32 = 64 * 1024;

    /// Serve the `/ws` event route over `state` from a listener whose accepted
    /// sockets inherit a [`SMALL_SOCKET_BUFFER`] send buffer.
    async fn serve_ws_route_with_small_buffers(
        state: Arc<crate::state::AppState>,
    ) -> std::net::SocketAddr {
        let socket = tokio::net::TcpSocket::new_v4().expect("tcp socket");
        socket
            .set_send_buffer_size(SMALL_SOCKET_BUFFER)
            .expect("small send buffer");
        socket
            .bind("127.0.0.1:0".parse().expect("loopback address"))
            .expect("bind /ws route");
        let listener = socket.listen(16).expect("listen /ws route");
        let address = listener.local_addr().expect("/ws route address");
        let app = axum::Router::new()
            .route("/ws", axum::routing::get(crate::routes::ws_upgrade))
            .with_state(state);
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve /ws route");
        });
        address
    }

    /// Attach a window's event socket over a connection whose receive buffer
    /// is [`SMALL_SOCKET_BUFFER`].
    async fn attach_window_with_small_buffer(
        address: std::net::SocketAddr,
        window_id: &str,
    ) -> WsClient {
        let socket = tokio::net::TcpSocket::new_v4().expect("tcp socket");
        socket
            .set_recv_buffer_size(SMALL_SOCKET_BUFFER)
            .expect("small receive buffer");
        let stream = socket.connect(address).await.expect("connect /ws");
        tokio_tungstenite::client_async(
            format!("ws://{address}/ws?w={window_id}"),
            tokio_tungstenite::MaybeTlsStream::Plain(stream),
        )
        .await
        .expect("attach /ws")
        .0
    }

    #[tokio::test]
    async fn a_socket_that_keeps_lagging_still_gets_its_broadcast_frames() {
        use futures::StreamExt;
        let state = survey_ws_state(2);
        // A body far larger than both socket buffers: no survey_sync can be
        // written until the client reads it, so the frames broadcast while
        // one is being sent overrun the pump's receiver again.
        let (survey_id, _reply_rx) = state.survey_bus.register();
        let spec = SurveySpec {
            survey_id: survey_id.clone(),
            ..survey_spec(&"x".repeat(1 << 20))
        };
        let _open = state
            .survey_bus
            .record_open(&["win-a".into()], Some("@@T"), &spec);
        let address = serve_ws_route_with_small_buffers(state.clone()).await;
        let mut socket = attach_window_with_small_buffer(address, "win-a").await;
        recv_survey_sync(&mut socket, "on attach").await;

        // A burst the pump cannot read between (see the lag test above), then
        // traffic that keeps coming: two frames every time the runtime polls
        // the broadcaster, for as long as the test reads.
        for n in 0..3 {
            let _ = state
                .events_tx
                .send(format!(r#"{{"type":"lag_filler","n":{n}}}"#));
        }
        let broadcaster = tokio::spawn({
            let events_tx = state.events_tx.clone();
            async move {
                for n in 3u64.. {
                    let _ = events_tx.send(format!(r#"{{"type":"lag_filler","n":{n}}}"#));
                    if n % 2 == 0 {
                        tokio::task::yield_now().await;
                    }
                }
            }
        });

        let started = std::time::Instant::now();
        let (mut syncs, mut cues, mut fillers) = (0u64, 0u64, 0u64);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while fillers < 6 || cues == 0 {
                let message = socket.next().await.expect("/ws open").expect("/ws frame");
                let tokio_tungstenite::tungstenite::Message::Text(text) = message else {
                    continue;
                };
                let frame: Value = serde_json::from_str(&text).expect("json frame");
                if frame["command"] == "survey_sync" {
                    syncs += 1;
                } else if frame["type"] == "watch_resync" {
                    cues += 1;
                } else if frame["type"] == "lag_filler" {
                    fillers += 1;
                }
            }
        })
        .await
        .expect("six broadcast frames and a recovery cue within ten seconds");
        let elapsed = started.elapsed();
        broadcaster.abort();
        assert!(
            fillers >= 6
                && cues > 0
                && syncs <= 1 + elapsed.as_secs()
                && cues <= 1 + elapsed.as_secs()
                && cues <= syncs
                && syncs <= cues + 1,
            "a socket that keeps lagging got {syncs} survey_sync, {cues} watch_resync and \
             {fillers} broadcast frames before it converged over {elapsed:?}: \
             buffered broadcast frames must progress, and each throttled sync sends one cue"
        );

        // The lags after the first sync each owe one; it goes out once the
        // interval ends, so the window still converges after the episode.
        let owed = recv_survey_sync(&mut socket, "after the lag episode").await;
        assert_eq!(owed["surveys"][0]["survey"]["surveyId"], survey_id);
        assert_eq!(
            recv_watch_resync(&mut socket, "after the lag episode").await,
            serde_json::json!({"type": "watch_resync"}),
        );
    }

    /// The ids `survey_bus` reports open in `window_id`.
    fn open_survey_ids(survey_bus: &crate::survey::SurveyBus, window_id: &str) -> Vec<String> {
        survey_bus
            .open_for_window(window_id)
            .into_iter()
            .map(|(spec, _)| spec.survey_id)
            .collect()
    }

    #[tokio::test]
    async fn a_survey_whose_reply_sender_drops_leaves_the_open_record() {
        let (_root, registry) = single_tab_registry();
        let events_tx: broadcast::Sender<String> = broadcast::channel(16).0;
        let mut events = events_tx.subscribe();
        let survey_bus = Arc::new(crate::survey::SurveyBus::new());
        let handler = tokio::spawn({
            let (events_tx, survey_bus) = (events_tx.clone(), survey_bus.clone());
            async move {
                handle_survey(
                    survey_spec("cancelled under its handler"),
                    Some("@@T"),
                    None,
                    600,
                    &events_tx,
                    &survey_bus,
                    Some(&registry),
                )
                .await
            }
        });
        let open = recv_command(&mut events, "open_survey").await;
        let survey_id = open["survey"]["surveyId"].as_str().unwrap().to_string();
        assert_eq!(
            open_survey_ids(&survey_bus, "win-a"),
            vec![survey_id.clone()]
        );

        // Dropping the parked sender is the teardown the handler's
        // sender-dropped arm answers.
        survey_bus.cancel(&survey_id);
        match handler.await.expect("survey handler") {
            ControlResponse::Error { message } => {
                assert_eq!(message, "survey cancelled before a reply")
            }
            other => panic!("expected the cancelled error, got {other:?}"),
        }
        let close = recv_command(&mut events, "close_survey").await;
        assert_eq!(close["reason"], "cancelled");
        assert!(open_survey_ids(&survey_bus, "win-a").is_empty());
    }

    #[tokio::test]
    async fn an_aborted_survey_handler_leaves_the_open_record() {
        let (_root, registry) = single_tab_registry();
        let events_tx: broadcast::Sender<String> = broadcast::channel(16).0;
        let mut events = events_tx.subscribe();
        let survey_bus = Arc::new(crate::survey::SurveyBus::new());
        let handler = tokio::spawn({
            let (events_tx, survey_bus) = (events_tx.clone(), survey_bus.clone());
            async move {
                handle_survey(
                    survey_spec("its connection task is aborted"),
                    Some("@@T"),
                    None,
                    600,
                    &events_tx,
                    &survey_bus,
                    Some(&registry),
                )
                .await
            }
        });
        let open = recv_command(&mut events, "open_survey").await;
        let survey_id = open["survey"]["surveyId"].as_str().unwrap().to_string();
        assert_eq!(open_survey_ids(&survey_bus, "win-a"), vec![survey_id]);

        // An unmount aborts a parked handler; its future is dropped with no
        // exit arm run.
        handler.abort();
        assert!(handler.await.expect_err("aborted").is_cancelled());
        assert!(open_survey_ids(&survey_bus, "win-a").is_empty());
    }

    #[tokio::test]
    async fn a_survey_whose_open_push_fails_leaves_no_open_record() {
        let (_root, registry) = single_tab_registry();
        // No `/ws` subscriber at all: the open push fails.
        let events_tx: broadcast::Sender<String> = broadcast::channel(16).0;
        let survey_bus = Arc::new(crate::survey::SurveyBus::new());
        let response = handle_survey(
            survey_spec("nobody is connected"),
            Some("@@T"),
            None,
            600,
            &events_tx,
            &survey_bus,
            Some(&registry),
        )
        .await;
        match response {
            ControlResponse::Error { message } => assert_eq!(message, NO_WINDOW_CONNECTED),
            other => panic!("expected the no-window error, got {other:?}"),
        }
        assert!(open_survey_ids(&survey_bus, "win-a").is_empty());
    }

    /// Await the next `open_survey` frame on the `/ws` fan-out.
    async fn recv_open_survey(rx: &mut broadcast::Receiver<String>) -> serde_json::Value {
        loop {
            let raw = rx.recv().await.expect("open_survey frame");
            let frame: serde_json::Value = serde_json::from_str(&raw).unwrap();
            if frame["command"] == "open_survey" {
                return frame;
            }
        }
    }

    /// Answer an open survey through the bus the way `POST /api/survey/reply`
    /// does, echoing the id the frame carried.
    fn answer_survey(
        survey_bus: &crate::survey::SurveyBus,
        open_frame: &serde_json::Value,
        label: &str,
    ) {
        let survey_id = open_frame["survey"]["surveyId"]
            .as_str()
            .expect("server-minted id")
            .to_string();
        assert!(survey_bus.complete_survey(
            &survey_id,
            SurveyReply::Option {
                survey_id: survey_id.clone(),
                option_index: 0,
                option_label: label.into(),
            },
        ));
    }

    #[tokio::test]
    async fn second_survey_for_the_same_tab_defers_until_the_first_resolves() {
        // Two surveys addressed to the same tab serialize server-side: the
        // second's open_survey is pushed only after the first resolves, so
        // the SPA's single per-tab slot never sees two at once and BOTH are
        // answerable, in order.
        let (_root, registry) = single_tab_registry();
        let events_tx: broadcast::Sender<String> = broadcast::channel(64).0;
        let mut rx = events_tx.subscribe();
        let survey_bus = Arc::new(crate::survey::SurveyBus::new());

        let driver = async {
            let open_a = recv_open_survey(&mut rx).await;
            assert_eq!(open_a["survey"]["bodyMarkdown"], "first");
            // The second survey is enqueued by now (join! polled it) and must
            // NOT have opened while the first is unresolved.
            assert!(
                rx.try_recv().is_err(),
                "second survey opened before the first resolved"
            );
            answer_survey(&survey_bus, &open_a, "first-answer");
            let open_b = recv_open_survey(&mut rx).await;
            assert_eq!(open_b["survey"]["bodyMarkdown"], "second");
            answer_survey(&survey_bus, &open_b, "second-answer");
        };
        let (resp_a, resp_b, ()) = tokio::join!(
            handle_survey(
                survey_spec("first"),
                Some("@@T"),
                None,
                30,
                &events_tx,
                &survey_bus,
                Some(&registry),
            ),
            handle_survey(
                survey_spec("second"),
                Some("@@T"),
                None,
                30,
                &events_tx,
                &survey_bus,
                Some(&registry),
            ),
            driver,
        );

        match resp_a {
            ControlResponse::Ok { message } => assert_eq!(message, "first-answer"),
            other => panic!("first survey should resolve Ok, got {other:?}"),
        }
        match resp_b {
            ControlResponse::Ok { message } => assert_eq!(message, "second-answer"),
            other => panic!("second survey should resolve Ok, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn queued_survey_times_out_while_waiting_and_leaves_the_queue() {
        // A QUEUED survey whose --timeout elapses before its turn answers
        // Timeout without ever opening an overlay, and its queue slot is
        // vacated: no ghost head blocks the next survey for the target.
        let (_root, registry) = single_tab_registry();
        let events_tx: broadcast::Sender<String> = broadcast::channel(64).0;
        let mut rx = events_tx.subscribe();
        let survey_bus = Arc::new(crate::survey::SurveyBus::new());

        let driver = async {
            // Queued behind the open first survey with a 0s budget: the
            // deadline passes while waiting, so it times out in the queue.
            let resp_b = handle_survey(
                survey_spec("second"),
                Some("@@T"),
                None,
                0,
                &events_tx,
                &survey_bus,
                Some(&registry),
            )
            .await;
            match resp_b {
                ControlResponse::Timeout { message } => {
                    assert!(message.contains("queued"), "unexpected message: {message}")
                }
                other => panic!("queued survey should time out, got {other:?}"),
            }
            // Only the first survey's overlay ever opened; the queued
            // timeout pushed no open and no close of its own.
            let open_a = recv_open_survey(&mut rx).await;
            assert_eq!(open_a["survey"]["bodyMarkdown"], "first");
            assert!(
                rx.try_recv().is_err(),
                "a queued timeout must not push frames"
            );
            // The first survey is still answerable, and with the timed-out
            // one gone from the queue a third survey opens as soon as the
            // first resolves.
            answer_survey(&survey_bus, &open_a, "first-answer");
            let (resp_c, ()) = tokio::join!(
                handle_survey(
                    survey_spec("third"),
                    Some("@@T"),
                    None,
                    30,
                    &events_tx,
                    &survey_bus,
                    Some(&registry),
                ),
                async {
                    let open_c = recv_open_survey(&mut rx).await;
                    assert_eq!(open_c["survey"]["bodyMarkdown"], "third");
                    answer_survey(&survey_bus, &open_c, "third-answer");
                },
            );
            match resp_c {
                ControlResponse::Ok { message } => assert_eq!(message, "third-answer"),
                other => panic!("third survey should resolve Ok, got {other:?}"),
            }
        };
        let (resp_a, ()) = tokio::join!(
            handle_survey(
                survey_spec("first"),
                Some("@@T"),
                None,
                30,
                &events_tx,
                &survey_bus,
                Some(&registry),
            ),
            driver,
        );

        match resp_a {
            ControlResponse::Ok { message } => assert_eq!(message, "first-answer"),
            other => panic!("first survey should resolve Ok, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn survey_against_a_full_target_queue_is_refused_with_queue_full() {
        // A target already holding SURVEY_QUEUE_CAP surveys refuses the next
        // one with the explicit queue-full response and pushes nothing.
        let (_root, registry) = single_tab_registry();
        let events_tx: broadcast::Sender<String> = broadcast::channel(64).0;
        let mut rx = events_tx.subscribe();
        let survey_bus = Arc::new(crate::survey::SurveyBus::new());

        // Fill the handler's own key for the @@T/win-a target.
        let key = crate::survey::survey_queue_key(&["win-a".to_string()], Some("@@T"));
        let mut held = Vec::new();
        for n in 0..crate::survey::SURVEY_QUEUE_CAP {
            match survey_bus.enqueue_turn(key.clone()) {
                crate::survey::SurveyTurn::Ready(guard) => held.push((guard, None)),
                crate::survey::SurveyTurn::Wait(guard, turn_rx) => {
                    held.push((guard, Some(turn_rx)))
                }
                crate::survey::SurveyTurn::Full => panic!("queue full at {n}, before the cap"),
            }
        }

        let response = handle_survey(
            survey_spec("overflow"),
            Some("@@T"),
            None,
            30,
            &events_tx,
            &survey_bus,
            Some(&registry),
        )
        .await;

        match response {
            ControlResponse::QueueFull { message } => {
                assert!(message.contains("full"), "unexpected message: {message}")
            }
            other => panic!("expected QueueFull, got {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "a refused survey must not push frames"
        );
    }

    // A registry that advertises an MCP socket path, so `set_mcp_env` actually
    // stamps the CHAN_MCP_* descriptor when a member's mcp_env is on (the
    // `empty_registry` helper sets it to None, which no-ops the env even when
    // the toggle is on). The path need not point at a live socket: the child
    // only receives it as env, it does not dial it at spawn time.
    #[cfg(unix)]
    fn registry_with_mcp_socket() -> (tempfile::TempDir, TerminalRegistry) {
        use crate::config::TerminalConfig;
        use crate::terminal_sessions::RegistryConfig;
        let root = private_tempdir().expect("workspace root");
        let registry = TerminalRegistry::new(RegistryConfig {
            workspace_root: root.path().to_path_buf(),
            mcp_socket_path: Some(std::path::PathBuf::from("/tmp/chan-test-mcp.sock")),
            control_socket: chan_library::terminal_sessions::ControlSocketEnv::None,
            terminal: TerminalConfig::default(),
        });
        (root, registry)
    }

    #[cfg(unix)]
    fn probe_team_config(mcp_env: bool) -> TeamConfig {
        TeamConfig {
            team_name: "probe".into(),
            host_name: "Neo".into(),
            host_handle: "@@Neo".into(),
            tab_group: "probe".into(),
            auto_prefix_at: false,
            mcp_env,
            created_at: "2026-06-03T00:00:00Z".into(),
            members: vec![chan_workspace::Member {
                handle: "@@Probe".into(),
                // `${VAR:+set}` expands to "set" when CHAN_MCP_SERVER_JSON is
                // present and "" when absent, so the marker line records the
                // toggle outcome. `sleep` keeps the session alive to be read.
                command: "printf '<<MCP:%s>>\\n' \"${CHAN_MCP_SERVER_JSON:+set}\"; sleep 3".into(),
                env: Default::default(),
                is_lead: true,
                position: None,
            }],
        }
    }

    // E2E: the team config `mcp_env` toggle must flow all the way to the
    // spawned member's PTY env (TeamConfig.mcp_env -> CreateOptions.mcp_env in
    // spawn_team -> set_mcp_env on the child). mcp_env=true stamps
    // CHAN_MCP_SERVER_JSON; mcp_env=false omits it. Read off the member's PTY
    // scrollback via the marker the probe command prints.
    #[cfg(unix)]
    #[test]
    fn spawn_team_mcp_env_toggle_reaches_member_pty_env() {
        use std::time::{Duration, Instant};
        for mcp_env in [true, false] {
            let (root, registry) = registry_with_mcp_socket();
            let config = probe_team_config(mcp_env);
            let spawn = spawn_team(
                &registry,
                root.path(),
                "probe-team",
                &config,
                false,
                Some("win-probe"),
            );
            assert_eq!(spawn.spawned, vec!["@@Probe"], "probe member spawned");

            let deadline = Instant::now() + Duration::from_secs(6);
            let mut out = String::new();
            loop {
                if let Ok(s) = term_scrollback(&registry, "@@Probe") {
                    out = s;
                    if out.contains("<<MCP:") {
                        break;
                    }
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }

            if mcp_env {
                assert!(
                    out.contains("<<MCP:set>>"),
                    "team mcp_env=true should stamp CHAN_MCP_SERVER_JSON on the \
                     member; scrollback: {out:?}"
                );
            } else {
                assert!(
                    out.contains("<<MCP:>>") && !out.contains("<<MCP:set>>"),
                    "team mcp_env=false should omit CHAN_MCP_SERVER_JSON on the \
                     member; scrollback: {out:?}"
                );
            }
        }
    }

    // A team of two shell members (one lead, neither an agent). spawn_and_
    // poke_team brings them up but pokes nobody, so it skips the readiness
    // wait and returns immediately - exercises the spawn path end-to-end
    // without awaiting terminal output in the test.
    const SHELL_TEAM_TOML: &str = r#"
team_name = "shellsquad"
host_name = "Neo"
host_handle = "@@Neo"
tab_group = "shellsquad"
created_at = "2026-05-29T00:00:00Z"

[[members]]
handle = "@@Boss"
command = ""
is_lead = true

[[members]]
handle = "@@Hand"
command = ""
is_lead = false
"#;

    /// SHELL_TEAM_TOML with grid positions: lead at (0,0), worker at (0,1),
    /// a 1x2 pane grid.
    const POSITIONED_TEAM_TOML: &str = r#"
team_name = "shellsquad"
host_name = "Neo"
host_handle = "@@Neo"
tab_group = "shellsquad"
created_at = "2026-05-29T00:00:00Z"

[[members]]
handle = "@@Boss"
command = ""
is_lead = true
position = { row = 0, col = 0 }

[[members]]
handle = "@@Hand"
command = ""
is_lead = false
position = { row = 0, col = 1 }
"#;

    /// Answer the next `pane_query` frame on `events_rx` with a reply listing
    /// `pane_count` panes, through the window bus, standing in for the SPA
    /// side of the single-pane precondition's round-trip.
    async fn answer_pane_query(
        events_rx: &mut broadcast::Receiver<String>,
        window_bus: &crate::window_bus::WindowBus,
        window_id: &str,
        pane_count: usize,
    ) {
        let raw = events_rx.recv().await.expect("pane_query frame");
        let frame: serde_json::Value = serde_json::from_str(&raw).expect("frame json");
        assert_eq!(frame["command"], "pane_query", "unexpected frame: {frame}");
        assert_eq!(frame["window_id"], window_id);
        let id = frame["request_id"]
            .as_str()
            .expect("request_id")
            .to_string();
        let panes: Vec<serde_json::Value> = (0..pane_count)
            .map(|i| serde_json::json!({ "id": format!("pane-{i}"), "active": i == 0 }))
            .collect();
        assert!(window_bus.complete(
            &id,
            serde_json::json!({
                "windowId": window_id,
                "activePaneId": "pane-0",
                "panes": panes,
            })
        ));
    }

    #[tokio::test]
    async fn spawn_and_poke_team_with_shell_members_skips_the_poke_wait() {
        let (root, registry) = empty_registry();
        let registry = Arc::new(registry);
        let config: TeamConfig = toml::from_str(SHELL_TEAM_TOML).expect("valid shell team");
        match spawn_and_poke_team(
            &registry,
            root.path(),
            "new-team-1",
            &config,
            false,
            None,
            None,
            false,
            &SessionRegistry::new(),
            &test_events(),
        )
        .await
        {
            ControlResponse::Ok { message } => {
                assert!(message.contains("shellsquad"), "{message}");
                assert!(message.contains("2 member(s) up"), "{message}");
                assert!(message.contains("poked 0 agent(s)"), "{message}");
            }
            other => panic!("unexpected non-ok response: {other:?}"),
        }
        assert_eq!(registry.session_summaries().len(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_and_poke_team_waits_for_bracketed_paste_after_a_slow_start() {
        let (root, registry) = empty_registry();
        let registry = Arc::new(registry);
        let config = single_probe_agent("sleep 3.25; printf '<<READY>>\\033[?2004h'; sleep 1");

        let response = spawn_and_poke_team(
            &registry,
            root.path(),
            "new-team-1",
            &config,
            false,
            None,
            None,
            false,
            &SessionRegistry::new(),
            &test_events(),
        )
        .await;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let scrollback = loop {
            let output = term_scrollback(&registry, "@@Lead").expect("probe scrollback");
            if output.contains("# Team work") || std::time::Instant::now() >= deadline {
                break output;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        registry.close_matching(Some("@@Lead"), None);

        match response {
            ControlResponse::Ok { message } => {
                assert!(message.contains("poked 1 agent(s)"), "{message}");
                let ready = scrollback
                    .find("<<READY>>")
                    .expect("readiness marker in scrollback");
                let poke = scrollback
                    .find("# Team work")
                    .expect("identity poke echoed by the test PTY");
                assert!(
                    ready < poke,
                    "identity poke must follow readiness: {scrollback:?}"
                );
            }
            other => panic!("unexpected non-ok response: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn spawn_and_poke_team_names_an_agent_that_never_becomes_ready() {
        let (root, registry) = empty_registry();
        let registry = Arc::new(registry);
        let config = single_probe_agent("sleep 60");

        let response = spawn_and_poke_team(
            &registry,
            root.path(),
            "new-team-1",
            &config,
            false,
            None,
            None,
            false,
            &SessionRegistry::new(),
            &test_events(),
        )
        .await;
        let scrollback = term_scrollback(&registry, "@@Lead").expect("probe scrollback");
        registry.close_matching(Some("@@Lead"), None);

        match response {
            ControlResponse::Error { message } => {
                assert!(message.contains("@@Lead"), "{message}");
                assert!(message.contains("15s"), "{message}");
                assert!(message.contains("bracketed-paste"), "{message}");
                assert!(
                    !scrollback.contains("# Team work"),
                    "an unready agent must not be poked: {scrollback:?}"
                );
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_and_poke_team_names_an_agent_that_exits_before_readiness() {
        let (root, registry) = empty_registry();
        let registry = Arc::new(registry);
        let config = single_probe_agent("exit 9");

        let response = spawn_and_poke_team(
            &registry,
            root.path(),
            "new-team-1",
            &config,
            false,
            None,
            None,
            false,
            &SessionRegistry::new(),
            &test_events(),
        )
        .await;
        let scrollback = term_scrollback(&registry, "@@Lead").expect("probe scrollback");
        registry.close_matching(Some("@@Lead"), None);

        match response {
            ControlResponse::Error { message } => {
                assert!(message.contains("@@Lead"), "{message}");
                assert!(message.contains("terminal ended"), "{message}");
                assert!(
                    !scrollback.contains("# Team work"),
                    "an exited agent must not be poked: {scrollback:?}"
                );
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
    }

    #[tokio::test]
    async fn spawn_and_poke_team_surfaces_to_the_window() {
        // A windowed spawn pushes a `team_spawned` frame to that window
        // carrying the group + each member's tab name and live session id, so
        // the SPA can open a terminal tab attached to the session.
        let (root, registry) = empty_registry();
        let registry = Arc::new(registry);
        let config: TeamConfig = toml::from_str(SHELL_TEAM_TOML).expect("valid shell team");
        let (events_tx, mut rx) = broadcast::channel::<String>(8);
        let (session_registry, _guard) = live_window("win-s1");
        spawn_and_poke_team(
            &registry,
            root.path(),
            "new-team-1",
            &config,
            false,
            Some("win-s1"),
            Some(TabDestination {
                pane_id: Some("pane-2".into()),
                side: Some(chan_shell::PaneSide::B),
            }),
            true,
            &session_registry,
            &events_tx,
        )
        .await;

        let frame: serde_json::Value =
            serde_json::from_str(&rx.try_recv().expect("team_spawned frame")).expect("json");
        assert_eq!(frame["type"], "window_command");
        assert_eq!(frame["window_id"], "win-s1");
        assert_eq!(frame["command"], "team_spawned");
        assert_eq!(frame["focus"], true);
        assert_eq!(frame["group"], "shellsquad");
        assert_eq!(frame["destination"]["pane_id"], "pane-2");
        assert_eq!(frame["destination"]["side"], "b");
        let members = frame["members"].as_array().expect("members array");
        assert_eq!(members.len(), 2);
        assert_eq!(members[0]["tab_name"], "@@Boss");
        assert!(
            members[0]["session_id"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "member carries a live session id: {members:?}"
        );
    }

    #[tokio::test]
    async fn spawn_and_poke_team_reports_a_surface_enqueue_failure() {
        let (root, registry) = empty_registry();
        let registry = Arc::new(registry);
        let config: TeamConfig = toml::from_str(SHELL_TEAM_TOML).expect("valid shell team");
        let (events_tx, rx) = broadcast::channel::<String>(8);
        drop(rx);
        let (session_registry, _guard) = live_window("win-s1");

        let response = spawn_and_poke_team(
            &registry,
            root.path(),
            "new-team-1",
            &config,
            false,
            Some("win-s1"),
            None,
            false,
            &session_registry,
            &events_tx,
        )
        .await;

        match response {
            ControlResponse::Error { message } => {
                assert!(
                    message.contains("spawned but could not be surfaced"),
                    "{message}"
                );
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
    }

    #[tokio::test]
    async fn spawn_and_poke_team_windowless_does_not_surface() {
        // No window to surface into -> no `team_spawned` push (the SPA learns
        // the sessions on its next attach).
        let (root, registry) = empty_registry();
        let registry = Arc::new(registry);
        let config: TeamConfig = toml::from_str(SHELL_TEAM_TOML).expect("valid shell team");
        let (events_tx, mut rx) = broadcast::channel::<String>(8);
        spawn_and_poke_team(
            &registry,
            root.path(),
            "new-team-1",
            &config,
            false,
            None,
            None,
            false,
            &SessionRegistry::new(),
            &events_tx,
        )
        .await;
        assert!(
            rx.try_recv().is_err(),
            "a windowless spawn must not surface a team_spawned frame"
        );
    }

    /// A workspace cell bound over an empty temp workspace, for the
    /// `handle_team` tests that exercise the write (`new`) path. The indexer
    /// is real (the cell requires one) but never used here.
    fn bound_empty_cell() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<RwLock<Option<WorkspaceCell>>>,
    ) {
        let cfg = private_tempdir().expect("config dir");
        let root = private_tempdir().expect("workspace root");
        let lib =
            chan_workspace::Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path())
            .expect("register workspace");
        let workspace = lib.open_workspace(root.path()).expect("open workspace");
        let (index_tx, index_rx) = broadcast::channel::<chan_workspace::WatchEvent>(1);
        // Keep the channel open for the indexer's lifetime; the test never
        // sends on it.
        std::mem::forget(index_tx);
        let indexer = Arc::new(crate::indexer::Indexer::spawn(
            workspace.clone(),
            index_rx,
            false,
            chan_workspace::SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        ));
        let cell = Arc::new(RwLock::new(Some(WorkspaceCell {
            workspace,
            watch_handle: None,
            indexer,
        })));
        (cfg, root, cell)
    }

    /// [`bound_empty_cell`] with a SHELL_TEAM_TOML team already written under
    /// `dir`, for the `handle_team` Load tests. Both shell members spawn
    /// without an agent binary on PATH.
    fn bound_cell_with_shell_team(
        dir: &str,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<RwLock<Option<WorkspaceCell>>>,
    ) {
        use crate::routes::team_config::write_team_config;
        let (cfg, root, cell) = bound_empty_cell();
        let workspace = cell
            .read()
            .expect("cell lock")
            .as_ref()
            .expect("bound cell")
            .workspace
            .clone();
        let config: TeamConfig = toml::from_str(SHELL_TEAM_TOML).expect("valid shell team");
        write_team_config(&workspace, dir, &config, None).expect("write team");
        (cfg, root, cell)
    }

    #[tokio::test]
    async fn handle_team_load_spawns_the_saved_team() {
        // `cs terminal team load` brings the saved team UP, not just
        // summarizes it. The two shell members come live in the registry.
        let (_cfg, _root, cell) = bound_cell_with_shell_team("saved-team");
        let (_rroot, registry) = empty_registry();
        let registry = Arc::new(registry);
        let ctx = test_ctx(cell, ControlTenant::Workspace);
        let _events_rx = ctx.events_tx.subscribe();
        let _window = ctx.session_registry.join("win-load", true, None).guard;
        assert!(
            ctx.terminal_registry.set(registry.clone()).is_ok(),
            "fresh registry cell"
        );
        match handle_team(
            TeamRequest {
                focus: false,
                dir: "saved-team".to_string(),
                op: TeamOp::Load,
                config_toml: None,
                brief_content: None,
                script: false,
                window_id: Some("win-load".to_string()),
                destination: None,
                tabs: false,
            },
            &ctx,
        )
        .await
        {
            ControlResponse::Ok { message } => {
                assert!(message.contains("spawned"), "load spawns: {message}");
                assert!(message.contains("2 member(s) up"), "{message}");
            }
            other => panic!("unexpected non-ok response: {other:?}"),
        }
        assert_eq!(
            registry.session_summaries().len(),
            2,
            "both shell members are live after a load"
        );
        // Window binding applies to Load too: the loaded team's agents bind
        // to the caller's window.
        assert_eq!(
            registry.window_ids_matching(None, Some("shellsquad")),
            vec!["win-load".to_string()],
            "loaded agents bind to the caller window"
        );
    }

    #[tokio::test]
    async fn handle_team_load_without_registry_falls_back_to_a_summary() {
        // A server with terminals disabled has nothing to spawn into, so Load
        // still validates + summarizes instead of erroring.
        let (_cfg, _root, cell) = bound_cell_with_shell_team("saved-team");
        match handle_team(
            TeamRequest {
                focus: false,
                dir: "saved-team".to_string(),
                op: TeamOp::Load,
                config_toml: None,
                brief_content: None,
                script: false,
                window_id: None,
                destination: None,
                tabs: false,
            },
            &test_ctx(cell, ControlTenant::Workspace),
        )
        .await
        {
            ControlResponse::Ok { message } => {
                assert!(
                    message.contains("no terminal registry to spawn into"),
                    "{message}"
                );
                assert!(message.contains("2 member(s)"), "{message}");
            }
            other => panic!("unexpected non-ok response: {other:?}"),
        }
    }

    /// Run a `cs terminal team ... --script` script under bash from `cwd`,
    /// with `cs` and `sleep` on PATH as no-ops: what the script writes is
    /// what the caller reads, not what it spawns or pokes.
    fn run_team_script(script: &str, cwd: &Path) {
        let bin = private_tempdir().expect("stub bin dir");
        for stub in ["cs", "sleep"] {
            let stub = bin.path().join(stub);
            std::fs::write(&stub, "#!/bin/sh\nexit 0\n").expect("write stub");
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))
                .expect("mark stub executable");
        }
        let script_path = bin.path().join("team.sh");
        std::fs::write(&script_path, script).expect("write script");
        let path = match std::env::var_os("PATH") {
            Some(inherited) => format!("{}:{}", bin.path().display(), inherited.to_string_lossy()),
            None => bin.path().display().to_string(),
        };
        let output = std::process::Command::new("bash")
            .arg(&script_path)
            .current_dir(cwd)
            .env("PATH", path)
            .output()
            .expect("run the script under bash");
        assert!(
            output.status.success(),
            "script failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// The script `cs terminal team load --script` emits writes the team's
    /// tree again when it runs. An existing bootstrap.md, which may carry the
    /// brief the team was created with or hand edits, is left as it is; a
    /// team directory without one gets one.
    #[tokio::test]
    async fn a_team_load_script_keeps_an_existing_bootstrap_and_writes_a_missing_one() {
        use crate::routes::team_config::{
            generate_bootstrap_md, read_team_config, write_team_config,
        };
        let (_cfg, root, cell) = bound_empty_cell();
        let workspace = cell
            .read()
            .expect("cell lock")
            .as_ref()
            .expect("bound cell")
            .workspace
            .clone();
        let config: TeamConfig = toml::from_str(SHELL_TEAM_TOML).expect("valid shell team");
        write_team_config(&workspace, "saved", &config, Some("Custom brief.")).expect("saved team");
        write_team_config(&workspace, "fresh", &config, None).expect("fresh team");
        std::fs::remove_file(root.path().join("fresh").join("bootstrap.md"))
            .expect("drop the fresh team's bootstrap.md");
        let saved = root.path().join("saved").join("bootstrap.md");
        let kept = std::fs::read_to_string(&saved).expect("saved bootstrap.md");
        assert!(
            kept.contains("Custom brief."),
            "the saved team has its brief"
        );
        let ctx = test_ctx(cell, ControlTenant::Workspace);

        for dir in ["saved", "fresh"] {
            let response = handle_request(
                ControlRequest::TerminalTeam {
                    focus: false,
                    dir: dir.to_string(),
                    op: TeamOp::Load,
                    config_toml: None,
                    brief_content: None,
                    script: true,
                    window_id: None,
                    destination: None,
                    tabs: false,
                },
                &ctx,
            )
            .await;
            let ControlResponse::Ok { message: script } = response else {
                panic!("{dir}: unexpected response: {response:?}");
            };
            run_team_script(&script, root.path());
        }

        assert_eq!(
            std::fs::read_to_string(&saved).expect("saved bootstrap.md"),
            kept,
            "an existing bootstrap.md, brief included, is left as it is"
        );
        let fresh = read_team_config(&workspace, "fresh").expect("fresh config");
        assert_eq!(
            std::fs::read_to_string(root.path().join("fresh").join("bootstrap.md"))
                .expect("fresh bootstrap.md"),
            generate_bootstrap_md("fresh", &fresh, None),
            "a team directory without a bootstrap.md gets one"
        );

        // `new` creates the team, so its script regenerates bootstrap.md
        // over an existing one.
        let response = handle_request(
            ControlRequest::TerminalTeam {
                focus: false,
                dir: "saved".to_string(),
                op: TeamOp::New,
                config_toml: Some(SHELL_TEAM_TOML.to_string()),
                brief_content: None,
                script: true,
                window_id: None,
                destination: None,
                tabs: false,
            },
            &ctx,
        )
        .await;
        let ControlResponse::Ok { message: script } = response else {
            panic!("new: unexpected response: {response:?}");
        };
        run_team_script(&script, root.path());
        assert_eq!(
            std::fs::read_to_string(&saved).expect("saved bootstrap.md"),
            generate_bootstrap_md("saved", &config, None),
            "a new team's script regenerates bootstrap.md"
        );
    }

    #[tokio::test]
    async fn team_load_script_keeps_a_hand_edited_config() {
        let dir = "saved team";
        let (_cfg, root, cell) = bound_cell_with_shell_team(dir);
        let edited = format!(
            "# Keep the launcher's local notes.\nlocal_note = 'not a TeamConfig field'\n{}",
            SHELL_TEAM_TOML.replace(
                "team_name = \"shellsquad\"\nhost_name = \"Neo\"",
                "host_name = \"Neo\"\nteam_name = \"shellsquad\""
            )
        );
        let config_path = root.path().join(dir).join("config.toml");
        std::fs::write(&config_path, &edited).expect("write hand-edited config");
        let ctx = test_ctx(cell, ControlTenant::Workspace);
        let response = handle_request(
            ControlRequest::TerminalTeam {
                focus: false,
                dir: dir.to_string(),
                op: TeamOp::Load,
                config_toml: None,
                brief_content: None,
                script: true,
                window_id: None,
                destination: None,
                tabs: false,
            },
            &ctx,
        )
        .await;
        let ControlResponse::Ok { message: script } = response else {
            panic!("load: unexpected response: {response:?}");
        };
        run_team_script(&script, root.path());
        assert_eq!(
            std::fs::read(&config_path).expect("retained config"),
            edited.as_bytes(),
            "a team load script preserves every byte of an existing config"
        );

        let replacement = SHELL_TEAM_TOML.replace("shellsquad", "replacement");
        let response = handle_request(
            ControlRequest::TerminalTeam {
                focus: false,
                dir: dir.to_string(),
                op: TeamOp::New,
                config_toml: Some(replacement.clone()),
                brief_content: None,
                script: true,
                window_id: None,
                destination: None,
                tabs: false,
            },
            &ctx,
        )
        .await;
        let ControlResponse::Ok { message: script } = response else {
            panic!("new: unexpected response: {response:?}");
        };
        run_team_script(&script, root.path());
        let replacement: TeamConfig = toml::from_str(&replacement).expect("replacement config");
        assert_eq!(
            std::fs::read_to_string(&config_path).expect("replacement config"),
            toml::to_string_pretty(&replacement).expect("serialized replacement"),
            "a team new script writes the config for the roster it starts"
        );
    }

    #[tokio::test]
    async fn team_load_script_writes_the_validated_config_where_none_exists() {
        let dir = "fresh team";
        let (_cfg, _root, cell) = bound_cell_with_shell_team(dir);
        let ctx = test_ctx(cell, ControlTenant::Workspace);
        let response = handle_request(
            ControlRequest::TerminalTeam {
                focus: false,
                dir: dir.to_string(),
                op: TeamOp::Load,
                config_toml: None,
                brief_content: None,
                script: true,
                window_id: None,
                destination: None,
                tabs: false,
            },
            &ctx,
        )
        .await;
        let ControlResponse::Ok { message: script } = response else {
            panic!("load: unexpected response: {response:?}");
        };
        let destination = private_tempdir().expect("empty script destination");
        let config_path = destination.path().join(dir).join("config.toml");
        assert!(!config_path.exists());
        run_team_script(&script, destination.path());
        assert!(
            config_path.is_file(),
            "a team load script writes a missing config"
        );
        let written = std::fs::read_to_string(&config_path).expect("written config");
        let config: TeamConfig = toml::from_str(SHELL_TEAM_TOML).expect("validated config");
        assert_eq!(
            written,
            toml::to_string_pretty(&config).expect("serialized config"),
            "an empty team directory receives the validated config"
        );
    }

    #[tokio::test]
    async fn handle_team_new_grid_refuses_a_multi_pane_window_untouched() {
        // The single-pane precondition runs BEFORE the write and the spawn: a
        // refusal leaves no config.toml on disk and no PTY in the registry,
        // and the message names every way out.
        let (_cfg, root, cell) = bound_empty_cell();
        let (_rroot, registry) = empty_registry();
        let registry = Arc::new(registry);
        let ctx = test_ctx(cell, ControlTenant::Workspace);
        let mut events_rx = ctx.events_tx.subscribe();
        let _window = ctx.session_registry.join("win-grid", true, None).guard;
        assert!(
            ctx.terminal_registry.set(registry.clone()).is_ok(),
            "fresh registry cell"
        );
        let team = handle_team(
            TeamRequest {
                focus: false,
                dir: "grid-team".to_string(),
                op: TeamOp::New,
                config_toml: Some(POSITIONED_TEAM_TOML.to_string()),
                brief_content: None,
                script: false,
                window_id: Some("win-grid".to_string()),
                destination: None,
                tabs: false,
            },
            &ctx,
        );
        let reply = answer_pane_query(&mut events_rx, &ctx.window_bus, "win-grid", 2);
        let (response, ()) = tokio::join!(team, reply);
        match response {
            ControlResponse::Error { message } => {
                assert!(message.contains("has 2 panes"), "{message}");
                assert!(message.contains("--tabs"), "{message}");
                assert!(message.contains("cs pane close-pane"), "{message}");
                assert!(message.contains("cs window new"), "{message}");
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
        assert!(
            registry.session_summaries().is_empty(),
            "a grid refusal must not spawn"
        );
        assert!(
            !root.path().join("grid-team").exists(),
            "a grid refusal must not write the team dir"
        );
    }

    #[tokio::test]
    async fn handle_team_new_grid_spawns_after_a_single_pane_check() {
        // One pane in the window: the precondition passes, the team comes up,
        // and the surfacing push carries each member's grid coordinate for
        // the SPA to carve by.
        let (_cfg, root, cell) = bound_empty_cell();
        let (_rroot, registry) = empty_registry();
        let registry = Arc::new(registry);
        let ctx = test_ctx(cell, ControlTenant::Workspace);
        let mut events_rx = ctx.events_tx.subscribe();
        let _window = ctx.session_registry.join("win-grid", true, None).guard;
        assert!(
            ctx.terminal_registry.set(registry.clone()).is_ok(),
            "fresh registry cell"
        );
        let team = handle_team(
            TeamRequest {
                focus: false,
                dir: "grid-team".to_string(),
                op: TeamOp::New,
                config_toml: Some(POSITIONED_TEAM_TOML.to_string()),
                brief_content: None,
                script: false,
                window_id: Some("win-grid".to_string()),
                destination: None,
                tabs: false,
            },
            &ctx,
        );
        let reply = answer_pane_query(&mut events_rx, &ctx.window_bus, "win-grid", 1);
        let (response, ()) = tokio::join!(team, reply);
        match response {
            ControlResponse::Ok { message } => {
                assert!(message.contains("2 member(s) up"), "{message}")
            }
            other => panic!("unexpected non-ok response: {other:?}"),
        }
        let frame: serde_json::Value =
            serde_json::from_str(&events_rx.try_recv().expect("team_spawned frame"))
                .expect("frame json");
        assert_eq!(frame["command"], "team_spawned");
        let members = frame["members"].as_array().expect("members array");
        assert_eq!(
            members[0]["position"],
            serde_json::json!({"row": 0, "col": 0})
        );
        assert_eq!(
            members[1]["position"],
            serde_json::json!({"row": 0, "col": 1})
        );
        assert!(
            root.path().join("grid-team/config.toml").exists(),
            "the passing path writes the team dir"
        );
    }

    #[tokio::test]
    async fn handle_team_new_tabs_skips_the_grid_check_and_strips_positions() {
        // `--tabs` opts out of the grid: no pane_query round-trip (the spawn
        // would deadlock on one here, since nothing answers the bus) and the
        // push carries no positions, so the SPA takes its stacking path.
        let (_cfg, _root, cell) = bound_empty_cell();
        let (_rroot, registry) = empty_registry();
        let registry = Arc::new(registry);
        let ctx = test_ctx(cell, ControlTenant::Workspace);
        let mut events_rx = ctx.events_tx.subscribe();
        let _window = ctx.session_registry.join("win-grid", true, None).guard;
        assert!(
            ctx.terminal_registry.set(registry.clone()).is_ok(),
            "fresh registry cell"
        );
        let response = handle_team(
            TeamRequest {
                focus: false,
                dir: "grid-team".to_string(),
                op: TeamOp::New,
                config_toml: Some(POSITIONED_TEAM_TOML.to_string()),
                brief_content: None,
                script: false,
                window_id: Some("win-grid".to_string()),
                destination: None,
                tabs: true,
            },
            &ctx,
        )
        .await;
        assert!(
            matches!(response, ControlResponse::Ok { .. }),
            "unexpected response: {response:?}"
        );
        let frame: serde_json::Value =
            serde_json::from_str(&events_rx.try_recv().expect("team_spawned frame"))
                .expect("frame json");
        assert_eq!(frame["command"], "team_spawned", "no pane_query precedes");
        let members = frame["members"].as_array().expect("members array");
        assert!(
            members.iter().all(|m| m.get("position").is_none()),
            "--tabs strips positions: {members:?}"
        );
    }

    #[tokio::test]
    async fn handle_team_new_explicit_pane_skips_the_grid_check() {
        // `--pane` names the seed to carve, replacing the single-pane
        // precondition: no pane_query round-trip, and the push keeps both the
        // destination and the grid coordinates.
        let (_cfg, _root, cell) = bound_empty_cell();
        let (_rroot, registry) = empty_registry();
        let registry = Arc::new(registry);
        let ctx = test_ctx(cell, ControlTenant::Workspace);
        let mut events_rx = ctx.events_tx.subscribe();
        let _window = ctx.session_registry.join("win-grid", true, None).guard;
        assert!(
            ctx.terminal_registry.set(registry.clone()).is_ok(),
            "fresh registry cell"
        );
        let response = handle_team(
            TeamRequest {
                focus: false,
                dir: "grid-team".to_string(),
                op: TeamOp::New,
                config_toml: Some(POSITIONED_TEAM_TOML.to_string()),
                brief_content: None,
                script: false,
                window_id: Some("win-grid".to_string()),
                destination: Some(TabDestination {
                    pane_id: Some("pane-7".into()),
                    side: None,
                }),
                tabs: false,
            },
            &ctx,
        )
        .await;
        assert!(
            matches!(response, ControlResponse::Ok { .. }),
            "unexpected response: {response:?}"
        );
        let frame: serde_json::Value =
            serde_json::from_str(&events_rx.try_recv().expect("team_spawned frame"))
                .expect("frame json");
        assert_eq!(frame["command"], "team_spawned", "no pane_query precedes");
        assert_eq!(frame["destination"]["pane_id"], "pane-7");
        let members = frame["members"].as_array().expect("members array");
        assert_eq!(
            members[0]["position"],
            serde_json::json!({"row": 0, "col": 0})
        );
    }

    #[tokio::test]
    async fn team_spawned_uses_the_settled_tab_name_on_a_live_collision() {
        // A second copy of a live team settles "@@Boss" to "@@Boss-2" in the
        // registry; the push must carry the settled name so the surfaced tab
        // title matches the PTY's $CHAN_TAB_NAME (what `cs terminal write
        // --tab-name` resolves).
        let (root, registry) = empty_registry();
        let registry = Arc::new(registry);
        let config: TeamConfig = toml::from_str(SHELL_TEAM_TOML).expect("valid shell team");
        let (events_tx, mut rx) = broadcast::channel::<String>(8);
        let (session_registry, _guard) = live_window("win-s1");
        for _ in 0..2 {
            spawn_and_poke_team(
                &registry,
                root.path(),
                "new-team-1",
                &config,
                false,
                Some("win-s1"),
                None,
                false,
                &session_registry,
                &events_tx,
            )
            .await;
        }
        let first: serde_json::Value =
            serde_json::from_str(&rx.try_recv().expect("first team_spawned")).expect("json");
        assert_eq!(first["members"][0]["tab_name"], "@@Boss");
        let second: serde_json::Value =
            serde_json::from_str(&rx.try_recv().expect("second team_spawned")).expect("json");
        assert_eq!(second["group"], "shellsquad-2");
        assert_eq!(second["members"][0]["tab_name"], "@@Boss-2");
    }

    #[test]
    fn team_spawn_summary_counts_up_poked_and_failed() {
        let spawn = TeamSpawn {
            group: "alpha".into(),
            spawned: vec!["@@Lead".into(), "@@A".into()],
            failed: vec![("@@B".into(), "no such file".into())],
            pokes: vec![],
            members: vec![],
        };
        let poke_result = TeamPokeResult {
            poked: 1,
            failed: vec![],
        };
        match team_spawn_summary("alpha", &spawn, &poke_result) {
            ControlResponse::Ok { message } => {
                assert!(message.contains("2 member(s) up"), "{message}");
                assert!(message.contains("poked 1 agent(s)"), "{message}");
                assert!(
                    message.contains("1 failed: @@B (no such file)"),
                    "{message}"
                );
            }
            other => panic!("unexpected non-ok response: {other:?}"),
        }
    }

    #[test]
    fn team_spawn_summary_errors_when_nothing_came_up() {
        let spawn = TeamSpawn {
            group: "alpha".into(),
            spawned: vec![],
            failed: vec![("@@Lead".into(), "boom".into())],
            pokes: vec![],
            members: vec![],
        };
        match team_spawn_summary("alpha", &spawn, &TeamPokeResult::default()) {
            ControlResponse::Error { message } => {
                assert!(message.contains("no member could be spawned"), "{message}");
                assert!(message.contains("@@Lead (boom)"), "{message}");
            }
            other => panic!("unexpected non-error response: {other:?}"),
        }
    }

    fn tunnel_request(bind_addr: &str, proto: chan_revtunnel::Proto) -> TunnelRequest {
        tunnel_group_request(proto, &[(bind_addr, 8080, 3000)])
    }

    /// A request of several specs, each `(bind_addr, desktop, devserver)`.
    fn tunnel_group_request(
        proto: chan_revtunnel::Proto,
        specs: &[(&str, u16, u16)],
    ) -> TunnelRequest {
        TunnelRequest {
            session_id: None,
            window_id: "w-1".into(),
            proto,
            specs: specs
                .iter()
                .map(
                    |(bind_addr, desktop_port, devserver_port)| chan_shell::TunnelSpecRequest {
                        bind_addr: bind_addr.to_string(),
                        desktop_port: *desktop_port,
                        devserver_port: *devserver_port,
                    },
                )
                .collect(),
        }
    }

    #[test]
    fn udp_is_refused_rather_than_forwarded_as_tcp() {
        let error =
            tunnel_specs_from_request(&tunnel_request("127.0.0.1", chan_revtunnel::Proto::Udp))
                .unwrap_err();
        assert!(error.contains("not implemented"), "{error}");
        assert!(error.contains("udp"), "{error}");
    }

    #[test]
    fn the_server_revalidates_the_spec_it_is_handed() {
        // A client is not trusted to have validated anything: both fields the
        // parser guards are checked again here.
        let bad_addr =
            tunnel_specs_from_request(&tunnel_request("not-an-ip", chan_revtunnel::Proto::Tcp))
                .unwrap_err();
        assert!(bad_addr.contains("bind address"), "{bad_addr}");
        let mut zero_port = tunnel_request("127.0.0.1", chan_revtunnel::Proto::Tcp);
        zero_port.specs[0].devserver_port = 0;
        let zero = tunnel_specs_from_request(&zero_port).unwrap_err();
        assert!(zero.contains("nothing to dial"), "{zero}");

        let specs = tunnel_specs_from_request(&tunnel_request("::1", chan_revtunnel::Proto::Tcp))
            .expect("valid spec");
        assert_eq!(specs.len(), 1);
        assert_eq!(
            specs[0].bind_addr,
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        );
        assert_eq!(specs[0].desktop_port, 8080);
        assert_eq!(specs[0].devserver_port, 3000);

        // A list is re-validated as a whole: a bad spec anywhere fails it,
        // a listener named twice is refused, and an empty list is too.
        let second_bad = tunnel_group_request(
            chan_revtunnel::Proto::Tcp,
            &[("127.0.0.1", 8080, 3000), ("127.0.0.1", 8081, 0)],
        );
        assert!(tunnel_specs_from_request(&second_bad)
            .unwrap_err()
            .contains("nothing to dial"));
        let repeated = tunnel_group_request(
            chan_revtunnel::Proto::Tcp,
            &[("127.0.0.1", 8080, 3000), ("127.0.0.1", 8080, 3001)],
        );
        let error = tunnel_specs_from_request(&repeated).unwrap_err();
        assert!(
            error.contains("desktop listener 127.0.0.1:8080 is named twice"),
            "{error}"
        );
        let allowed = tunnel_group_request(
            chan_revtunnel::Proto::Tcp,
            &[("127.0.0.1", 0, 3000), ("127.0.0.1", 0, 3000)],
        );
        assert_eq!(tunnel_specs_from_request(&allowed).unwrap().len(), 2);
        let empty = tunnel_group_request(chan_revtunnel::Proto::Tcp, &[]);
        assert!(tunnel_specs_from_request(&empty)
            .unwrap_err()
            .contains("names no spec"));
    }

    /// A ctx whose unserve scope reaches `fake`, as a hosted tenant's does.
    fn tunnel_ctx(host: &Arc<dyn chan_library::HostControl>) -> ControlSocketCtx {
        let mut ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace);
        ctx.unserve = UnserveScope::Host(Arc::downgrade(host));
        ctx
    }

    /// A hosted ctx whose event channel holds every trigger of a group: the
    /// handler sends them back to back, and the one-slot test channel would
    /// lag a subscriber on the second.
    fn group_ctx(host: &Arc<dyn chan_library::HostControl>) -> ControlSocketCtx {
        let mut ctx = tunnel_ctx(host);
        ctx.events_tx = broadcast::channel(16).0;
        ctx
    }

    /// Drive `handle_tunnel` over an in-memory connection. Dropping the
    /// returned client end is how a test plays `cs tunnel` exiting.
    fn spawn_tunnel(
        ctx: ControlSocketCtx,
        req: TunnelRequest,
    ) -> (JoinHandle<()>, tokio::io::DuplexStream) {
        let (client, server) = tokio::io::duplex(4096);
        let task = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server);
            handle_tunnel(read, &mut write, &ctx, req).await;
        });
        (task, client)
    }

    async fn read_response<R: tokio::io::AsyncBufRead + Unpin>(
        reader: &mut R,
    ) -> Option<ControlResponse> {
        let mut line = String::new();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(serde_json::from_str(&line).expect("response json")),
        }
    }

    #[tokio::test]
    async fn a_hostless_server_says_where_tunnels_live() {
        // A standalone `chan serve` owns no window a desktop could answer for.
        let ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::Workspace);
        let (task, mut client) =
            spawn_tunnel(ctx, tunnel_request("127.0.0.1", chan_revtunnel::Proto::Tcp));
        let mut reader = tokio::io::BufReader::new(&mut client);
        match read_response(&mut reader).await {
            Some(ControlResponse::Error { message }) => {
                assert_eq!(
                    message,
                    "cs tunnel needs a devserver; this server serves a single workspace and hosts no tunnels"
                );
            }
            other => panic!("expected the no-host error, got {other:?}"),
        }
        task.await.expect("handler");
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_host_without_tunnels_refuses_before_admission_and_marks_the_session() {
        let fake = Arc::new(FakeHost {
            hosts_tunnels: false,
            ..FakeHost::new(0)
        });
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let (_root, registry) = status_registry();
        let registry = Arc::new(registry);
        let caller = registry
            .create(CreateOptions {
                size: PtySize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: Some("caller".into()),
                tab_group: None,
                window_id: Some("w-1".into()),
                mcp_env: false,
                cwd: None,
                command: Some("read -r line".into()),
                env: Default::default(),
                profile: None,
            })
            .expect("caller terminal");

        let mut failures = 0;
        for tenant in [ControlTenant::Workspace, ControlTenant::TerminalOnly] {
            for max_live in [0, 32] {
                let mut ctx = group_ctx(&host);
                ctx.tenant = tenant;
                ctx.tunnel_max_live = max_live;
                ctx.terminal_registry.set(registry.clone()).unwrap();
                let events_tx = ctx.events_tx.clone();
                let mut frames = events_tx.subscribe();
                let mut req = tunnel_group_request(
                    chan_revtunnel::Proto::Tcp,
                    &[("127.0.0.1", 8080, 3000), ("127.0.0.1", 8081, 3001)],
                );
                req.session_id = Some(caller.id().to_owned());
                let (task, mut client) = spawn_tunnel(ctx, req);
                let mut reader = tokio::io::BufReader::new(&mut client);
                let response = tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    read_response(&mut reader),
                )
                .await
                .expect("the refusal must not wait for a desktop");
                match response {
                    Some(ControlResponse::Error { message }) => assert_eq!(
                        message,
                        "cs tunnel forwards ports of the desktop machine to a devserver; this terminal runs on chan-desktop's own machine, so there is nothing to forward (run it in a devserver terminal)"
                    ),
                    other => panic!("expected the local-host refusal, got {other:?}"),
                }
                assert!(
                    read_response(&mut reader).await.is_none(),
                    "one line, then EOF"
                );
                task.await.expect("handler");
                assert!(matches!(
                    frames.try_recv(),
                    Err(broadcast::error::TryRecvError::Empty)
                ));
                assert!(fake.tunnels.is_empty(), "no tunnel is registered");
                let snapshot = serde_json::to_value(&**caller.program_status().borrow())
                    .expect("status snapshot");
                let records = snapshot["records"].as_array().expect("status records");
                failures += 1;
                assert_eq!(records.len(), failures);
                for record in records {
                    assert_eq!(record["state"], "error");
                    assert_eq!(record["title"], "Tunnel");
                    assert_eq!(record["msg"], "Tunnel could not be opened");
                }
            }
        }
        registry.close_all(crate::terminal_sessions::CloseReason::Shutdown);
    }

    #[tokio::test]
    async fn a_ready_desktop_unblocks_the_command_and_a_dead_one_ends_it() {
        let fake = Arc::new(FakeHost::new(0));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let ctx = tunnel_ctx(&host);
        // Stands in for the connected window that receives the trigger.
        let mut frames = ctx.events_tx.subscribe();
        let (task, mut client) =
            spawn_tunnel(ctx, tunnel_request("127.0.0.1", chan_revtunnel::Proto::Tcp));

        let frame: Value =
            serde_json::from_str(&frames.recv().await.expect("trigger frame")).expect("frame json");
        assert_eq!(frame["type"], "window_command");
        assert_eq!(frame["command"], "tunnel_open");
        assert_eq!(frame["window_id"], "w-1");
        assert_eq!(frame["proto"], "tcp");
        assert_eq!(frame["bind_addr"], "127.0.0.1");
        assert_eq!(frame["desktop_port"], 8080);
        assert_eq!(frame["devserver_port"], 3000);
        assert_eq!(frame["half_close"], true);
        let tunnel_id = frame["tunnel_id"].as_str().expect("tunnel id").to_string();
        // The id is the only thing naming this tunnel on two public paths.
        assert!(tunnel_id.len() >= 32, "guessable tunnel id: {tunnel_id}");

        let attach = fake.tunnels.attach_control(&tunnel_id).expect("attach");
        assert!(attach.report(chan_revtunnel::server::ReadyReport::Ready {
            bound: "127.0.0.1:8080".into(),
        }));
        let mut reader = tokio::io::BufReader::new(&mut client);
        match read_response(&mut reader).await {
            Some(ControlResponse::Ok { message }) => {
                assert!(message.contains("app 127.0.0.1:8080"), "{message}");
                assert!(message.contains("devserver 127.0.0.1:3000"), "{message}");
                assert!(message.contains("(tcp)"), "{message}");
            }
            other => panic!("expected the ready acknowledgement, got {other:?}"),
        }

        // The desktop dies while the tunnel is up: a second line says so.
        drop(attach);
        match read_response(&mut reader).await {
            Some(ControlResponse::Error { message }) => {
                assert!(
                    message.contains("desktop or phone app disconnected"),
                    "{message}"
                );
            }
            other => panic!("expected the desktop-gone line, got {other:?}"),
        }
        task.await.expect("handler");
        assert!(
            fake.tunnels.is_empty(),
            "the registration drop must deregister the tunnel"
        );
    }

    #[tokio::test]
    async fn a_control_socket_that_leaves_before_answering_leaves_the_tunnel_to_the_next_app() {
        let fake = Arc::new(FakeHost::new(0));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let ctx = tunnel_ctx(&host);
        let mut frames = ctx.events_tx.subscribe();
        let (task, mut client) =
            spawn_tunnel(ctx, tunnel_request("127.0.0.1", chan_revtunnel::Proto::Tcp));
        let frame: Value =
            serde_json::from_str(&frames.recv().await.expect("trigger frame")).expect("frame json");
        let tunnel_id = frame["tunnel_id"].as_str().expect("tunnel id").to_string();

        // The first app's socket leaves before its first frame; the next app
        // to dial takes the tunnel and serves it until it leaves.
        drop(fake.tunnels.attach_control(&tunnel_id).expect("attach"));
        let attach = fake.tunnels.attach_control(&tunnel_id).expect("reattach");
        assert!(attach.report(chan_revtunnel::server::ReadyReport::Ready {
            bound: "127.0.0.1:8080".into(),
        }));
        let mut reader = tokio::io::BufReader::new(&mut client);
        match read_response(&mut reader).await {
            Some(ControlResponse::Ok { message }) => {
                assert!(message.contains("app 127.0.0.1:8080"), "{message}");
            }
            other => panic!("expected the ready acknowledgement, got {other:?}"),
        }
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(300),
                read_response(&mut reader)
            )
            .await
            .is_err(),
            "the tunnel closed while the app serving it was still there"
        );
        drop(attach);
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_response(&mut reader),
        )
        .await
        {
            Ok(Some(ControlResponse::Error { message })) => {
                assert!(
                    message.contains("desktop or phone app disconnected"),
                    "{message}"
                );
            }
            other => panic!("expected the desktop-gone line, got {other:?}"),
        }
        task.await.expect("handler");
    }

    #[tokio::test]
    async fn a_group_whose_answering_app_leaves_fails_before_it_opens() {
        let fake = Arc::new(FakeHost::new(0));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let ctx = group_ctx(&host);
        let mut frames = ctx.events_tx.subscribe();
        let (task, mut client) = spawn_tunnel(
            ctx,
            tunnel_group_request(
                chan_revtunnel::Proto::Tcp,
                &[("127.0.0.1", 8080, 3000), ("::1", 8081, 3001)],
            ),
        );
        let ids = tunnel_triggers(&mut frames, 2).await;

        // The app answers the second tunnel and leaves before the first: the
        // command fails at once, naming it, instead of opening a group
        // already gone.
        let second = fake
            .tunnels
            .attach_control(&ids[&8081])
            .expect("attach second");
        assert!(second.report(chan_revtunnel::server::ReadyReport::Ready {
            bound: "[::1]:8081".into(),
        }));
        drop(second);
        let mut reader = tokio::io::BufReader::new(&mut client);
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_response(&mut reader),
        )
        .await
        {
            Ok(Some(ControlResponse::Error { message })) => {
                assert!(
                    message.contains("left the tunnel (app [::1]:8081 ->"),
                    "{message}"
                );
                assert!(message.contains("before the others answered"), "{message}");
                assert!(
                    message.contains("desktop or phone app disconnected"),
                    "{message}"
                );
            }
            other => panic!("expected the group to fail at once, got {other:?}"),
        }
        task.await.expect("handler");
        assert!(fake.tunnels.is_empty(), "the group kept a registration");
    }

    /// An app closes right after it refuses, so the refusal and the leaving
    /// can both be waiting when the command wakes; the refusal's reason is
    /// what `cs` prints. In rounds, because a wake that picked its arm at
    /// random would read the leaving first in one round of four.
    #[tokio::test]
    async fn a_refusal_is_read_before_its_apps_leaving() {
        for round in 0..32 {
            let fake = Arc::new(FakeHost::new(0));
            let host: Arc<dyn chan_library::HostControl> = fake.clone();
            let ctx = group_ctx(&host);
            let mut frames = ctx.events_tx.subscribe();
            let (task, mut client) =
                spawn_tunnel(ctx, tunnel_request("127.0.0.1", chan_revtunnel::Proto::Tcp));
            let ids = tunnel_triggers(&mut frames, 1).await;
            let attach = fake.tunnels.attach_control(&ids[&8080]).expect("attach");
            assert!(attach.report(chan_revtunnel::server::ReadyReport::Failed {
                message: "cannot listen on 127.0.0.1:8080: address in use".into(),
            }));
            drop(attach);
            let mut reader = tokio::io::BufReader::new(&mut client);
            match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                read_response(&mut reader),
            )
            .await
            {
                Ok(Some(ControlResponse::Error { message })) => assert!(
                    message.starts_with("the app refused the tunnel"),
                    "round {round}: {message}"
                ),
                other => panic!("round {round}: expected the refusal, got {other:?}"),
            }
            task.await.expect("handler");
        }
    }

    #[tokio::test]
    async fn a_client_that_exits_first_takes_its_tunnel_with_it() {
        let fake = Arc::new(FakeHost::new(0));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let ctx = tunnel_ctx(&host);
        let mut frames = ctx.events_tx.subscribe();
        let (task, client) =
            spawn_tunnel(ctx, tunnel_request("127.0.0.1", chan_revtunnel::Proto::Tcp));
        frames.recv().await.expect("trigger frame");
        assert_eq!(fake.tunnels.len(), 1);

        // Ctrl-C before any desktop answered.
        drop(client);
        task.await.expect("handler");
        assert!(fake.tunnels.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn no_desktop_answer_fails_with_the_real_cause() {
        let fake = Arc::new(FakeHost::new(0));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let ctx = tunnel_ctx(&host);
        // A browser-only viewer receives the trigger and never answers.
        let _frames = ctx.events_tx.subscribe();
        let (task, mut client) =
            spawn_tunnel(ctx, tunnel_request("127.0.0.1", chan_revtunnel::Proto::Tcp));
        let mut reader = tokio::io::BufReader::new(&mut client);
        match read_response(&mut reader).await {
            Some(ControlResponse::Timeout { message }) => {
                assert!(
                    message.starts_with("no chan app answered within"),
                    "{message}"
                );
                assert!(message.contains("w-1"), "{message}");
            }
            other => panic!("expected the timeout line, got {other:?}"),
        }
        task.await.expect("handler");
        assert!(fake.tunnels.is_empty());
    }

    #[tokio::test]
    async fn a_window_that_is_not_connected_is_named_as_the_failure() {
        // No `/ws` subscriber at all: the trigger would vanish silently, so
        // the command fails instead of blocking until the ready timeout.
        let fake = Arc::new(FakeHost::new(0));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let (task, mut client) = spawn_tunnel(
            tunnel_ctx(&host),
            tunnel_request("127.0.0.1", chan_revtunnel::Proto::Tcp),
        );
        let mut reader = tokio::io::BufReader::new(&mut client);
        match read_response(&mut reader).await {
            Some(ControlResponse::Error { message }) => {
                assert!(message.contains("no chan window is connected"), "{message}");
            }
            other => panic!("expected the no-window error, got {other:?}"),
        }
        task.await.expect("handler");
        assert!(fake.tunnels.is_empty());
    }

    /// The `tunnel_open` frames of one command, keyed by desktop port.
    async fn tunnel_triggers(
        frames: &mut broadcast::Receiver<String>,
        count: usize,
    ) -> std::collections::HashMap<u16, String> {
        let mut ids = std::collections::HashMap::new();
        for _ in 0..count {
            let frame: Value = serde_json::from_str(&frames.recv().await.expect("trigger frame"))
                .expect("frame json");
            assert_eq!(frame["command"], "tunnel_open");
            let port = u16::try_from(frame["desktop_port"].as_u64().expect("desktop port"))
                .expect("port range");
            let id = frame["tunnel_id"].as_str().expect("tunnel id").to_string();
            assert!(ids.insert(port, id).is_none(), "one trigger per tunnel");
        }
        ids
    }

    #[tokio::test]
    async fn a_group_acknowledges_every_listener_in_spec_order_and_ends_together() {
        let fake = Arc::new(FakeHost::new(0));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let ctx = group_ctx(&host);
        let mut frames = ctx.events_tx.subscribe();
        let (task, mut client) = spawn_tunnel(
            ctx,
            tunnel_group_request(
                chan_revtunnel::Proto::Tcp,
                &[("127.0.0.1", 8080, 3000), ("::1", 8081, 3001)],
            ),
        );
        let ids = tunnel_triggers(&mut frames, 2).await;
        assert_eq!(fake.tunnels.len(), 2);
        assert_ne!(ids[&8080], ids[&8081], "each tunnel has its own id");

        // The listeners report in the other order; the ack keeps spec order.
        let second = fake
            .tunnels
            .attach_control(&ids[&8081])
            .expect("attach second");
        assert!(second.report(chan_revtunnel::server::ReadyReport::Ready {
            bound: "[::1]:8081".into(),
        }));
        let mut first = fake
            .tunnels
            .attach_control(&ids[&8080])
            .expect("attach first");
        assert!(first.report(chan_revtunnel::server::ReadyReport::Ready {
            bound: "127.0.0.1:8080".into(),
        }));
        let mut reader = tokio::io::BufReader::new(&mut client);
        match read_response(&mut reader).await {
            Some(ControlResponse::Ok { message }) => assert_eq!(
                message,
                "tunnel open: app 127.0.0.1:8080 -> devserver 127.0.0.1:3000 (tcp)\n\
                 tunnel open: app [::1]:8081 -> devserver 127.0.0.1:3001 (tcp)"
            ),
            other => panic!("expected the group acknowledgement, got {other:?}"),
        }

        // One desktop serves both: losing one control socket ends the command,
        // which closes the other tunnel with it.
        drop(second);
        match read_response(&mut reader).await {
            Some(ControlResponse::Error { message }) => {
                assert!(
                    message.contains("desktop or phone app disconnected"),
                    "{message}"
                );
            }
            other => panic!("expected the desktop-gone line, got {other:?}"),
        }
        task.await.expect("handler");
        // Bounded: a group that kept the first registration would never send
        // its close, and a pin that waits for it would hang instead of failing.
        tokio::time::timeout(std::time::Duration::from_secs(5), first.close.changed())
            .await
            .expect("the first tunnel is closed within 5s")
            .expect("the first tunnel is closed too");
        assert!(first.close.borrow().is_some());
        assert!(fake.tunnels.is_empty(), "both registrations are dropped");
    }

    #[tokio::test]
    async fn a_listener_the_desktop_cannot_bind_fails_the_whole_group() {
        let fake = Arc::new(FakeHost::new(0));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let ctx = group_ctx(&host);
        let mut frames = ctx.events_tx.subscribe();
        let (task, mut client) = spawn_tunnel(
            ctx,
            tunnel_group_request(
                chan_revtunnel::Proto::Tcp,
                &[("127.0.0.1", 8080, 3000), ("127.0.0.1", 8081, 3001)],
            ),
        );
        let ids = tunnel_triggers(&mut frames, 2).await;
        let mut first = fake
            .tunnels
            .attach_control(&ids[&8080])
            .expect("attach first");
        assert!(first.report(chan_revtunnel::server::ReadyReport::Ready {
            bound: "127.0.0.1:8080".into(),
        }));
        let second = fake
            .tunnels
            .attach_control(&ids[&8081])
            .expect("attach second");
        assert!(second.report(chan_revtunnel::server::ReadyReport::Failed {
            message: "cannot listen on 127.0.0.1:8081: address in use".into(),
        }));

        let mut reader = tokio::io::BufReader::new(&mut client);
        match read_response(&mut reader).await {
            Some(ControlResponse::Error { message }) => {
                assert!(
                    message.starts_with("the app refused the tunnel"),
                    "{message}"
                );
                assert!(message.contains("app 127.0.0.1:8081"), "{message}");
                assert!(message.contains("address in use"), "{message}");
            }
            other => panic!("expected the refusal, got {other:?}"),
        }
        assert!(
            read_response(&mut reader).await.is_none(),
            "one line, then EOF"
        );
        task.await.expect("handler");
        // The bound listener is told to close: all or nothing. Bounded, so a
        // leaked registration fails this pin instead of hanging it.
        tokio::time::timeout(std::time::Duration::from_secs(5), first.close.changed())
            .await
            .expect("the bound tunnel is closed within 5s")
            .expect("the bound tunnel is closed");
        assert!(first.close.borrow().is_some());
        assert!(fake.tunnels.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_group_with_one_silent_listener_times_out_naming_the_count() {
        let fake = Arc::new(FakeHost::new(0));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let ctx = group_ctx(&host);
        let mut frames = ctx.events_tx.subscribe();
        let (task, mut client) = spawn_tunnel(
            ctx,
            tunnel_group_request(
                chan_revtunnel::Proto::Tcp,
                &[
                    ("127.0.0.1", 8080, 3000),
                    ("127.0.0.1", 8081, 3001),
                    ("127.0.0.1", 8082, 3002),
                ],
            ),
        );
        let ids = tunnel_triggers(&mut frames, 3).await;
        let first = fake
            .tunnels
            .attach_control(&ids[&8080])
            .expect("attach first");
        assert!(first.report(chan_revtunnel::server::ReadyReport::Ready {
            bound: "127.0.0.1:8080".into(),
        }));
        let mut reader = tokio::io::BufReader::new(&mut client);
        match read_response(&mut reader).await {
            Some(ControlResponse::Timeout { message }) => {
                assert!(
                    message.starts_with("no chan app answered for 2 of 3 tunnels within"),
                    "{message}"
                );
                assert!(message.contains("w-1"), "{message}");
            }
            other => panic!("expected the timeout line, got {other:?}"),
        }
        task.await.expect("handler");
        assert!(fake.tunnels.is_empty());
    }

    #[tokio::test]
    async fn a_group_past_the_live_cap_is_refused_before_any_trigger() {
        let fake = Arc::new(FakeHost::new(0));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let mut ctx = group_ctx(&host);
        ctx.tunnel_max_live = 2;
        let mut frames = ctx.events_tx.subscribe();

        // One tunnel is live; a group of two would make three.
        let _live = fake.tunnels.register(
            "live",
            &chan_revtunnel::parse_spec("1:2", chan_revtunnel::Proto::Tcp).unwrap(),
        );
        let (task, mut client) = spawn_tunnel(
            ctx,
            tunnel_group_request(
                chan_revtunnel::Proto::Tcp,
                &[("127.0.0.1", 8080, 3000), ("127.0.0.1", 8081, 3001)],
            ),
        );
        let mut reader = tokio::io::BufReader::new(&mut client);
        match read_response(&mut reader).await {
            Some(ControlResponse::Error { message }) => {
                assert!(
                    message.starts_with("tunnel limit reached: 2 requested, 1 live, 2 allowed"),
                    "{message}"
                );
                assert!(message.contains("server.tunnel.max_live"), "{message}");
            }
            other => panic!("expected the cap refusal, got {other:?}"),
        }
        task.await.expect("handler");
        // The handler's ctx, and the sender with it, is gone with the task, so
        // an unsent trigger reads as empty or closed, never as a frame.
        assert!(
            matches!(
                frames.try_recv(),
                Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed)
            ),
            "a refused group sends no trigger"
        );
        assert_eq!(
            fake.tunnels.len(),
            1,
            "nothing of the refused group is registered"
        );
    }

    /// Serve the terminal WebSocket route over `state` on a loopback port.
    #[cfg(unix)]
    async fn serve_terminal_route(state: Arc<crate::state::AppState>) -> std::net::SocketAddr {
        let app = axum::Router::new()
            .route(
                "/api/terminal/ws",
                axum::routing::get(crate::routes::api_terminal_ws),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind terminal route");
        let address = listener.local_addr().expect("terminal route address");
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve terminal route");
        });
        address
    }

    /// Dial `/api/terminal/ws?<query>` the way the workspace app does and
    /// return the first control frame the server answers with.
    #[cfg(unix)]
    async fn first_terminal_frame(address: std::net::SocketAddr, query: &str) -> Value {
        use futures::StreamExt;
        let (mut socket, _) = tokio_tungstenite::connect_async(format!(
            "ws://{address}/api/terminal/ws?cols=80&rows=24&{query}"
        ))
        .await
        .expect("connect terminal socket");
        loop {
            let message = tokio::time::timeout(std::time::Duration::from_secs(30), socket.next())
                .await
                .expect("a terminal frame arrives")
                .expect("the socket answers before closing")
                .expect("terminal frame");
            if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                return serde_json::from_str(&text).expect("json control frame");
            }
        }
    }

    /// A registry holding one quiet named terminal in `window-close`, as a
    /// window that saved it in its layout would reattach it, and a control
    /// context driving that registry.
    #[cfg(unix)]
    fn closeable_terminal(name: &str) -> (Arc<crate::state::AppState>, ControlSocketCtx, String) {
        let state = crate::state::test_support::make_test_state(false);
        let ctx = test_ctx(Arc::new(RwLock::new(None)), ControlTenant::TerminalOnly);
        assert!(ctx
            .terminal_registry
            .set(state.terminal_sessions.clone())
            .is_ok());
        let spawned = state
            .terminal_sessions
            .create(crate::terminal_sessions::CreateOptions {
                size: portable_pty::PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: Some(name.to_string()),
                tab_group: None,
                window_id: Some("window-close".into()),
                mcp_env: false,
                cwd: None,
                command: Some("sleep 600".into()),
                env: BTreeMap::new(),
                profile: None,
            })
            .expect("spawn the terminal");
        let id = spawned.id().to_owned();
        (state, ctx, id)
    }

    #[cfg(unix)]
    async fn cs_terminal_close(ctx: &ControlSocketCtx, name: &str) -> ControlResponse {
        handle_request(
            ControlRequest::TermClose {
                tab_name: Some(name.to_string()),
                tab_group: None,
            },
            ctx,
        )
        .await
    }

    #[cfg(unix)]
    fn live_names(registry: &TerminalRegistry) -> Vec<String> {
        registry
            .session_summaries()
            .into_iter()
            .filter_map(|summary| summary.tab_name)
            .collect()
    }

    // The window holding the tab is not attached when `cs terminal close`
    // runs (it is reconnecting, reloading, or restoring its saved layout), so
    // the `closed` event reaches no socket. When it reattaches with the tab's
    // session id it must be told the tab was closed, not handed a fresh shell
    // under the same name: that fresh shell keeps the tab on its pane side and
    // puts the name back in the registry after the close reported success.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reattach_after_cs_terminal_close_is_told_the_tab_closed() {
        let (state, ctx, id) = closeable_terminal("@@Closed");
        match cs_terminal_close(&ctx, "@@Closed").await {
            ControlResponse::Ok { message } => {
                assert_eq!(message, "closed 1 terminal session(s)")
            }
            other => panic!("close failed: {other:?}"),
        }
        let address = serve_terminal_route(state.clone()).await;

        let frame = first_terminal_frame(
            address,
            &format!("session={id}&since=0&tab_name=%40%40Closed&window_id=window-close"),
        )
        .await;
        let names = live_names(&state.terminal_sessions);
        state
            .terminal_sessions
            .close_matching(None, Some("default"));
        assert_eq!(
            (frame["type"].as_str(), frame["reason"].as_str()),
            (Some("closed"), Some("explicit")),
            "the reattach was not told the tab closed: {frame}"
        );
        assert!(
            !names.iter().any(|name| name.starts_with("@@Closed")),
            "the closed name came back in the registry: {names:?}"
        );
    }

    // After a close that reported success, a `cs terminal new` for the same
    // seat (the window opens a tab and dials a fresh spawn under the name)
    // creates that terminal under exactly that name, even after the window
    // tried to reattach the closed tab in between.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_terminal_new_after_cs_terminal_close_gets_the_seat_back() {
        let (state, ctx, id) = closeable_terminal("@@Seat");
        assert!(matches!(
            cs_terminal_close(&ctx, "@@Seat").await,
            ControlResponse::Ok { .. }
        ));
        let address = serve_terminal_route(state.clone()).await;
        let _reattach = first_terminal_frame(
            address,
            &format!("session={id}&since=0&tab_name=%40%40Seat&window_id=window-close"),
        )
        .await;

        let fresh = first_terminal_frame(
            address,
            "tab_name=%40%40Seat&window_id=window-close&command=sleep%20600",
        )
        .await;
        let names = live_names(&state.terminal_sessions);
        state
            .terminal_sessions
            .close_matching(None, Some("default"));
        assert_eq!(
            fresh["type"], "session",
            "the new terminal did not start: {fresh}"
        );
        assert_eq!(
            fresh["name"], "@@Seat",
            "the new terminal lost its name to a resurrected one: {names:?}"
        );
        assert_eq!(names, vec!["@@Seat".to_string()]);
    }

    /// A host whose shared terminal tenant is mounted by chan-server's own
    /// builder, so its standalone filesystem surface is the one a desktop
    /// mounts, with a window registry installed: what the handoff's open-path
    /// request reaches. The returned directory holds the library and the
    /// registry.
    pub(crate) async fn standalone_host() -> (Arc<chan_library::WorkspaceHost>, tempfile::TempDir) {
        let cfg = private_tempdir().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        let host = Arc::new(chan_library::WorkspaceHost::new(
            lib,
            crate::route_builder(),
        ));
        // A durable tenant, one with a session directory as the desktop's
        // has: only that one serves the standalone filesystem.
        let sessions = cfg.path().join("terminal-sessions");
        std::fs::create_dir(&sessions).unwrap();
        host.open_terminal_session(
            chan_library::ServeConfig {
                prefix: "/terminal".to_string(),
                ..no_token_serve_config()
            },
            Some(sessions),
            None,
        )
        .await
        .expect("mount the shared terminal tenant");
        host.install_window_registry(
            Arc::new(chan_library::windows::WindowRegistry::open(
                cfg.path().join("windows.json"),
            )),
            "local".into(),
        );
        (host, cfg)
    }

    /// The standalone windows in `host`'s registry.
    pub(crate) fn standalone_windows(host: &chan_library::WorkspaceHost) -> Vec<String> {
        host.window_registry()
            .expect("a window registry")
            .snapshot()
            .into_iter()
            .filter(|row| matches!(row.kind, chan_library::windows::WindowKind::Terminal))
            .map(|row| row.window_id)
            .collect()
    }

    /// An escaping `cs open` whose path the standalone surface cannot resolve
    /// is refused, and the window minted for it is discarded: it seeds no
    /// terminal and its frame never comes, so it would show empty.
    #[tokio::test]
    async fn an_escaping_open_its_surface_cannot_resolve_leaves_no_window() {
        let (host, _cfg) = standalone_host().await;
        let files = private_tempdir().unwrap();
        let unreachable = files.path().join("gone").join("notes.md");
        let error = host
            .open_outside_workspace(
                &unreachable,
                "w-workspace-caller",
                chan_library::MissingPath::Create,
                false,
            )
            .await
            .err()
            .expect("an unreachable path is refused");
        assert_eq!(
            error.to_string(),
            "canonicalize path: No such file or directory (os error 2)"
        );
        assert_eq!(standalone_windows(&host), Vec::<String>::new());
    }

    /// How the standalone surface, rooted at `/`, spells a machine path.
    pub(crate) fn machine_path(path: &Path) -> String {
        path.canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .trim_start_matches('/')
            .to_string()
    }

    /// The frame `cs open --focus` sends for `target` from a standalone window with
    /// no `--pane` or `--side`: [`open_path_standalone`]'s command.
    pub(crate) fn cs_open_frame(window_id: &str, target: StandaloneOpenTarget) -> String {
        serialize_window_command(window_id, standalone_open_command(target, None, true).0).unwrap()
    }

    fn path_opened(message: String) -> crate::handoff::Response {
        crate::handoff::Response::PathOpened {
            desktop_version: crate::handoff::CHAN_VERSION.into(),
            message,
        }
    }

    /// The four kinds of path each produce the window command `cs open`
    /// produces for them in a standalone window: a directory opens the file
    /// browser, a Markdown file the editor, a non-text file is revealed in its
    /// directory, and a missing path is created empty and opened. With no
    /// standalone window the first open mints one, which seeds no terminal of
    /// its own, and the rest land in that same window.
    #[tokio::test]
    async fn the_handoff_open_path_lands_as_cs_open_does_in_one_standalone_window() {
        let (host, _cfg) = standalone_host().await;
        let files = private_tempdir().unwrap();
        let dir = files.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        let notes = files.path().join("notes.md");
        std::fs::write(&notes, "# notes\n").unwrap();
        let image = files.path().join("image.png");
        std::fs::write(&image, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\xff\xfe").unwrap();
        let missing = files.path().join("new.md");
        let missing_rel = format!("{}/new.md", machine_path(files.path()));

        let reply = crate::handoff::answer_open_path(&host, dir.to_str().unwrap()).await;
        let windows = standalone_windows(&host);
        assert_eq!(
            windows.len(),
            1,
            "the first open mints one window: {windows:?}"
        );
        let window = windows[0].clone();
        assert!(
            host.is_routed_mint(&window),
            "the minted window seeds no terminal of its own"
        );
        assert!(
            host.window_registry()
                .unwrap()
                .snapshot()
                .iter()
                .all(|row| row.origin.is_native()),
            "the window is native, so the desktop's watcher opens it"
        );
        assert_eq!(
            reply,
            path_opened(format!(
                "open request queued for /{} in standalone window {window} (opening)",
                machine_path(&dir)
            ))
        );
        let root = std::path::PathBuf::from("/");
        for (path, shown) in [
            (&notes, format!("/{}", machine_path(&notes))),
            (&image, format!("/{}", machine_path(&image))),
            (&missing, format!("/{missing_rel}")),
            (&root, "/".to_string()),
        ] {
            assert_eq!(
                crate::handoff::answer_open_path(&host, path.to_str().unwrap()).await,
                path_opened(format!(
                    "open request queued for {shown} in standalone window {window}"
                )),
                "{}",
                path.display()
            );
        }
        assert_eq!(
            standalone_windows(&host),
            vec![window.clone()],
            "one window for all five"
        );
        assert_eq!(
            std::fs::read(&missing).expect("the missing path was created"),
            b"",
            "created empty"
        );
        let parked = host.test_take_parked_window_commands(&window);
        assert_eq!(
            parked,
            [
                cs_open_frame(&window, StandaloneOpenTarget::Browser(machine_path(&dir))),
                cs_open_frame(&window, StandaloneOpenTarget::Editor(machine_path(&notes))),
                cs_open_frame(
                    &window,
                    StandaloneOpenTarget::Reveal {
                        dir: machine_path(files.path()),
                        select: machine_path(&image),
                    }
                ),
                cs_open_frame(&window, StandaloneOpenTarget::Editor(missing_rel)),
                cs_open_frame(&window, StandaloneOpenTarget::Root),
            ]
        );
        for frame in parked {
            let value: Value = serde_json::from_str(&frame).expect("open frame");
            assert_eq!(value["focus"], true, "handoff path frame: {value}");
        }
    }

    /// A standalone window that is already connected takes the open, and no
    /// window is minted beside it.
    #[tokio::test]
    async fn the_handoff_open_path_reuses_a_connected_standalone_window() {
        let (host, _cfg) = standalone_host().await;
        let record = host
            .mint_window(chan_library::windows::WindowKind::Terminal, None)
            .unwrap();
        let _presence = host
            .test_connect_window_presence("/terminal", &record.window_id)
            .expect("the terminal tenant is mounted");
        let files = private_tempdir().unwrap();
        let notes = files.path().join("notes.md");
        std::fs::write(&notes, "# notes\n").unwrap();

        assert_eq!(
            crate::handoff::answer_open_path(&host, notes.to_str().unwrap()).await,
            path_opened(format!(
                "open request queued for /{} in standalone window {}",
                machine_path(&notes),
                record.window_id
            ))
        );
        assert_eq!(standalone_windows(&host), vec![record.window_id.clone()]);
        assert_eq!(
            host.test_take_parked_window_commands(&record.window_id),
            [cs_open_frame(
                &record.window_id,
                StandaloneOpenTarget::Editor(machine_path(&notes))
            )]
        );
    }

    /// A path the surface cannot open is refused with a sentence, and leaves
    /// no window behind: one minted for it would show empty, since it seeds
    /// no terminal and its frame never comes. A relative path is refused
    /// before anything is minted, and a host with no standalone filesystem
    /// says so.
    #[tokio::test]
    async fn a_handoff_open_path_it_cannot_open_is_refused_and_leaves_no_window() {
        let (host, _cfg) = standalone_host().await;
        let files = private_tempdir().unwrap();
        let unreachable = files.path().join("gone").join("notes.md");
        assert_eq!(
            crate::handoff::answer_open_path(&host, unreachable.to_str().unwrap()).await,
            crate::handoff::Response::Error {
                message: format!(
                    "cannot open {}: canonicalize path: No such file or directory (os error 2)",
                    unreachable.display()
                )
            }
        );
        assert_eq!(standalone_windows(&host), Vec::<String>::new());
        assert_eq!(
            crate::handoff::answer_open_path(&host, "notes.md").await,
            crate::handoff::Response::Error {
                message: "notes.md is not an absolute path".into()
            }
        );
        assert_eq!(standalone_windows(&host), Vec::<String>::new());

        let cfg = private_tempdir().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        let bare = chan_library::WorkspaceHost::new(lib, crate::route_builder());
        assert_eq!(
            crate::handoff::answer_open_path(&bare, "/srv/notes.md").await,
            crate::handoff::Response::Error {
                message: "cannot open /srv/notes.md: this desktop serves no standalone filesystem"
                    .into()
            }
        );
    }
}
