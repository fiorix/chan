//! Bridge from the control socket to chan-desktop's window manager.
//!
//! `cs window list` reads server-side state, but spawning, focusing,
//! closing, hiding, and renaming OS windows are desktop operations: they
//! need the Tauri `AppHandle`, which only the desktop process owns. The
//! embedded server runs in that same process but is handed no
//! `AppHandle` (and chan-server must stay Tauri-free so `chan serve`
//! builds standalone). So the desktop installs a [`DesktopBridge`]: an
//! mpsc channel the control socket sends [`DesktopWindowOp`]s down, plus
//! the shared title map (see [`crate::window_titles`]). Each op carries a
//! `oneshot` the desktop completes, so the control handler can `await` a
//! result exactly like the existing window-bus round-trips -- but without
//! bouncing through the SPA.
//!
//! In standalone `chan serve` the channel is absent ([`DesktopBridge`]'s
//! `window_ops` is `None`); every lifecycle op then refuses with
//! [`NO_DESKTOP`]. The `None` *is* the "no desktop attached" invariant,
//! encoded in the type rather than a runtime flag.

use tokio::sync::{mpsc, oneshot};

use crate::gateway_registry::GatewayEntry;
use crate::host::LauncherWorkspace;
use crate::window_titles::SharedWindowTitles;

/// Which kind of window `cs window new` spawns. The control socket fills
/// this in from the calling tenant -- a terminal tenant spawns a terminal
/// window, a workspace tenant spawns another window of that workspace  --
/// so the CLI never has to name the kind.
#[derive(Debug)]
pub enum NewWindowKind {
    /// A standalone terminal window (the shared `/terminal` tenant).
    Terminal,
    /// Another window of the workspace rooted at `key` (its canonical
    /// path), which the desktop matches against its running workspaces.
    Workspace { key: String },
}

/// Outcome of a [`DesktopWindowOp::SetDevserverWorkspaceOn`] request. An `on`
/// request, or a forced off, always resolves to [`Done`](Self::Done); an UNforced
/// off of a workspace with live terminal sessions resolves to
/// [`NeedsForce`](Self::NeedsForce) so the launcher can confirm-then-force.
///
/// Richer than the plain `Result<(), String>` the other ops reply with: the live
/// terminal COUNT has to round-trip the bridge so the launcher shows it in the
/// confirm prompt and retries with `force: true` -- parity with the local/remote
/// workspace-off confirm flow -- and a turn-on's row has to round-trip it so the
/// route answers the workspace's state instead of a bare success.
#[derive(Debug)]
pub enum SetWorkspaceOnOutcome {
    /// The mount state was set (on, off, or a forced off). `workspace` carries
    /// the devserver's row for a turn-on, the one verb whose route answers with
    /// it, so that caller reads the workspace's health off the answer instead of
    /// asking again. It is `None` for an off and for a forget, whose routes
    /// answer 204 and are handed no row to begin with, and for a turn-on whose
    /// row the desktop never read: a devserver that answered without one, or a
    /// local devserver whose toggle the desktop could not complete.
    Done {
        workspace: Option<LauncherWorkspace>,
    },
    /// An unforced off was refused: `active_terminals` live terminal sessions
    /// would be killed. The launcher confirms, then retries with `force: true`.
    NeedsForce { active_terminals: usize },
}

/// Outcome of a [`DesktopWindowOp::GenerateWireguardKey`] request. The
/// refusals the launcher renders apart from a failure are their own
/// variants, so the route answers each with its own status.
#[derive(Debug)]
pub enum WireguardKeyOutcome {
    /// A key pair was generated and its public half stored on the row; the
    /// row as the launcher lists it.
    Generated(Box<GatewayEntry>),
    /// No gateway has the id.
    NotFound,
    /// The gateway's discovery carries no `wireguard` entry, so it enrolls
    /// no peers ([`WIREGUARD_NOT_OFFERED`](crate::WIREGUARD_NOT_OFFERED));
    /// nothing was written.
    NotOffered,
}

/// A window-management request the control socket hands to the desktop.
/// Each carries a `oneshot` the desktop completes with `Ok(..)`/`Err(msg)`.
#[derive(Debug)]
pub enum DesktopWindowOp {
    /// Spawn a new window; the reply carries its id as the window registry
    /// stores it, the one every `--window` and `cs window` verb takes.
    /// `focus` requests a native raise once the window is built.
    New {
        kind: NewWindowKind,
        focus: bool,
        reply: oneshot::Sender<Result<String, String>>,
    },
    /// Focus a live window or un-hide a buried one; best-effort reopen a
    /// closed-but-saved workspace window when its workspace is running.
    Open {
        id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Persist user text appended to one non-control window's generated label.
    /// The library route handles local rows directly; this bridge arm forwards
    /// rows owned by a connected devserver to that server's registry.
    SetWindowLabel {
        id: String,
        label: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Forward a tmux card action to the connected devserver that owns
    /// the record, using the desktop's authenticated transport.
    TmuxRequest {
        library_id: String,
        connection: String,
        request: crate::terminal_sessions::TmuxRequest,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Destroy a window after the caller has applied its own live-terminal
    /// guard or confirmation, and let the server drop its saved layout. The
    /// reply is `Ok(true)` when a live window was destroyed, `Ok(false)` when
    /// none was found, or an error when destruction failed.
    Close {
        id: String,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    /// Bury (hide) a window -- the OS close-button behaviour.
    Hide {
        id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Connect a registered devserver by id: run its connect command in a
    /// control terminal, scrape the token, dial the URL, and open its
    /// window. The launcher's Connect button drives this over the bridge;
    /// the reply is `Ok(())` once the connect flow is under way (or the
    /// error string when it fails). Inert without a desktop attached -- the
    /// route then answers [`NO_DESKTOP`], like the other window ops.
    ConnectDevserver {
        id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Disconnect a connected devserver by id: drop the live connection and its
    /// windows, returning it to the registered-but-offline state. The launcher's
    /// Disconnect button drives this over the bridge; the reply is `Ok(())` once
    /// torn down. Inert without a desktop attached -- the route then answers
    /// [`NO_DESKTOP`], like the other devserver ops.
    DisconnectDevserver {
        id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Persist native-IPC consent for one current shared gateway roster row.
    /// The desktop validates the synthesized id against its authenticated
    /// roster; plain and owned rows refuse the operation.
    GrantDevserverNativeTrust {
        id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Revoke native-IPC consent for one current shared gateway roster row,
    /// tearing down its connection and windows before replying.
    RevokeDevserverNativeTrust {
        id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Open a fresh standalone-terminal window on a connected devserver by id.
    /// The launcher's per-devserver New-Terminal button drives this; the reply is
    /// `Ok(())` once the window is spawning. Inert without a desktop attached  --
    /// the route then answers [`NO_DESKTOP`].
    OpenDevserverTerminal {
        id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Open (or focus) a workspace window on a connected devserver by id, rooted
    /// at the remote workspace `path`. The launcher's devserver-workspace Open
    /// button drives this; the reply is `Ok(())` once the window is spawning.
    /// Inert without a desktop attached -- the route then answers [`NO_DESKTOP`].
    OpenDevserverWorkspace {
        id: String,
        path: String,
        start_terminal: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Turn a connected devserver's workspace on or off, keyed by `(id, prefix)`
    /// (the remote mount prefix). The launcher's devserver-workspace on/off toggle
    /// drives this. `force` is consulted only for an off: an unforced off of a
    /// workspace with live terminals replies [`SetWorkspaceOnOutcome::NeedsForce`]
    /// (carrying the count) so the launcher confirms-then-retries with
    /// `force: true`; an on, or a forced off, replies
    /// [`SetWorkspaceOnOutcome::Done`], carrying the devserver's row for an on so
    /// the route can answer with it. Inert without a desktop attached -- the
    /// route then answers [`NO_DESKTOP`].
    SetDevserverWorkspaceOn {
        id: String,
        prefix: String,
        on: bool,
        force: bool,
        reply: oneshot::Sender<Result<SetWorkspaceOnOutcome, String>>,
    },
    /// Forget (unregister) a connected devserver's workspace, keyed by
    /// `(id, prefix)`. The launcher's devserver-workspace Remove button drives
    /// this; the reply is [`SetWorkspaceOnOutcome::Done`] with no row once the
    /// remote registry drops it, or [`SetWorkspaceOnOutcome::NeedsForce`] when an
    /// unforced forget would kill live terminals. Inert without a desktop
    /// attached -- the route then answers [`NO_DESKTOP`].
    ForgetDevserverWorkspace {
        id: String,
        prefix: String,
        force: bool,
        reply: oneshot::Sender<Result<SetWorkspaceOnOutcome, String>>,
    },
    /// Connect a configured gateway by id: discover it, hand off to the
    /// browser sign-in when no account credential is stored, fetch the
    /// devserver roster, and start its poll. The Gateways screen's Connect
    /// button drives this over the bridge; the reply is `Ok(())` once the
    /// connect flow settles (or the error string). Inert without a desktop
    /// attached -- the route then answers [`NO_DESKTOP`].
    ConnectGateway {
        id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Disconnect a connected gateway by id: stop its roster poll, tear
    /// down its rostered devserver connections, drop its synthesized rows,
    /// and persist the disabled intent. The Gateways screen's Disconnect
    /// button drives this over the bridge; the reply is `Ok(())` once torn
    /// down. Inert without a desktop attached -- the route then answers
    /// [`NO_DESKTOP`].
    DisconnectGateway {
        id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Generate a WireGuard key pair for a configured gateway by id: discover
    /// the gateway, refuse when its discovery offers no enrollment, keep the
    /// private half in the desktop's key file and store the public half on
    /// the row, replacing any earlier key. The Gateways form's Generate
    /// WireGuard key action drives this over the bridge. A failure (the
    /// discovery, the key file, the config save) is the error string. Inert
    /// without a desktop attached -- the route then answers [`NO_DESKTOP`].
    GenerateWireguardKey {
        id: String,
        reply: oneshot::Sender<Result<WireguardKeyOutcome, String>>,
    },
    /// Open the OS native folder-picker dialog and return the chosen
    /// directory, or `None` when the user cancels. The launcher's
    /// New-Workspace dialog drives this over the bridge so the Folder field
    /// gets a real "Browse…" affordance instead of typing an absolute path.
    /// Inert without a desktop attached -- the route then answers
    /// [`NO_DESKTOP`], so a plain browser keeps the text-entry fallback.
    PickFolder {
        reply: oneshot::Sender<Result<Option<String>, String>>,
    },
}

/// Pinned refusal when no desktop is attached (standalone serve / browser).
pub const NO_DESKTOP: &str = "window management requires the chan desktop app";

/// The sender the control socket holds. Bounded so a runaway caller can't
/// grow the queue unbounded; 32 is far above any realistic concurrency of
/// interactive `cs window` calls.
pub type DesktopWindowSender = mpsc::Sender<DesktopWindowOp>;

/// Desktop integration handed to the embedded server. `window_ops` is
/// `None` in standalone mode (lifecycle ops refuse); `window_titles` is
/// always present (empty when no desktop writes to it).
#[derive(Clone, Default)]
pub struct DesktopBridge {
    pub window_ops: Option<DesktopWindowSender>,
    pub window_titles: SharedWindowTitles,
}

impl DesktopBridge {
    /// Send an op and await its reply, mapping the channel-closed / sender
    /// failures to a user-facing string. `None` (standalone) → [`NO_DESKTOP`].
    /// Returns `Err` when no desktop is attached or the manager is gone.
    pub async fn dispatch<T>(
        &self,
        make_op: impl FnOnce(oneshot::Sender<Result<T, String>>) -> DesktopWindowOp,
    ) -> Result<T, String> {
        let Some(sender) = self.window_ops.as_ref() else {
            return Err(NO_DESKTOP.to_string());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        sender
            .send(make_op(reply_tx))
            .await
            .map_err(|_| "desktop window manager unavailable".to_string())?;
        reply_rx
            .await
            .map_err(|_| "desktop window manager dropped the request".to_string())?
    }
}
