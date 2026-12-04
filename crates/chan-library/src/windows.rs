//! The authoritative window set: the library-owned window registry plus its
//! wire contract.
//!
//! The library is the single authority for which windows exist. Every window (a
//! standalone terminal or a workspace view) is a durable [`PersistedWindow`] in
//! the [`WindowRegistry`], keyed by a library-minted
//! [`WindowRecord::window_id`]. Clients (native desktop windows, browser tabs,
//! `cs`) are pure views: they read the window set ([`WindowSet`]) and reconcile
//! their surface to it; they never mint an id and never parse one. A client
//! brings a window into being by asking the library to mint one
//! ([`CreateWindow`]).
//!
//! Durable vs wire split. [`PersistedWindow`] is the durable on-disk row (id,
//! kind, title, ordinal, workspace path). [`WindowRecord`] is what the HTTP feed
//! serves: the durable row plus live state assembled at read time (the owning
//! library's id, the serving tenant's `prefix`/`token`, the `connected`
//! presence flag and the `holders` of the window's sockets, see
//! [`PersistedWindow::to_record`]). So the registry owns durability plus the
//! mint; the route layer assembles the live view.
//!
//! Id scope. `window_id` is unique within its minting library only: libraries
//! mint independently, with no global authority. The globally-unique key is the
//! composite `(library_id, window_id)`, which is what a client aggregating
//! libraries keys on. Within a library, uniqueness is structural: the mint
//! re-rolls against the registry, so it never collides regardless of entropy
//! width.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::terminal_sessions::{
    TmuxConnectionStatus, TmuxOrigin, TmuxSessionStatus, TmuxWindowStatus,
};
use crate::workspace_persist::save_atomic;

/// Maximum user-supplied text appended to a non-control window's generated
/// `Terminal Window N` / `Window N` label. Counted in Unicode scalar values by
/// the authoritative server; the launcher's HTML `maxlength` is an earlier
/// input guard.
pub const MAX_WINDOW_LABEL_CHARS: usize = 64;

// ---------------------------------------------------------------------------
// The window wire contract. The serde field names ARE the wire, so a one-sided
// rename compiles green and breaks at runtime; the `*_wire` byte tests pin them.
// ---------------------------------------------------------------------------

/// Window flavour. `rename_all = "lowercase"` pins the wire tags
/// `"terminal"` / `"workspace"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowKind {
    Terminal,
    Workspace,
}

/// Which client surface minted a window. `Native` (a desktop or CLI mint) is
/// the default; `Browser` marks a window minted from a browser tab, which
/// chan-desktop must NOT reconcile into a native twin (its watcher skips
/// non-native records). Client-claimed at mint (the server cannot infer the
/// acting surface), the same honest-client trust as the acting window id.
/// `rename_all = "lowercase"` pins the wire tags `"native"` / `"browser"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowOrigin {
    #[default]
    Native,
    Browser,
}

impl WindowOrigin {
    /// A native (desktop/CLI) mint. The reconciler shows only native records;
    /// the serde skip predicate keeps a native row's on-disk/wire shape
    /// unchanged.
    pub fn is_native(&self) -> bool {
        matches!(self, WindowOrigin::Native)
    }
}

/// One library-owned window: the authoritative record every client reconciles
/// to. Assembled at read time from a [`PersistedWindow`] plus live state.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowRecord {
    /// Library-minted, persisted, opaque, stable across reconnect AND library
    /// restart. THE reconciliation key. Clients MUST NOT parse it. Unique
    /// within its minting library; the global key is the composite
    /// `(library_id, window_id)`.
    pub window_id: String,
    /// Owning library identity: `"local"` for the baked-in local-disk library,
    /// `lib-<hex>` for a devserver. Routes the attach, groups the per-library
    /// window menu, decorates remote titles, and forms the global key.
    pub library_id: String,
    /// Window flavour.
    pub kind: WindowKind,
    /// Library-composed and persisted display title, auto-derived (no user
    /// rename): [`window_title`]'s machine-neutral `chan Window 1` or
    /// `Terminal Window 2`, or a control row's own title (`Control Terminal`,
    /// a tmux connection's). A client that names the window's machine puts
    /// the machine ahead of it ([`window_title_on_machine`]), composing from
    /// `kind`/`ordinal`/`workspace_path` and never by parsing this string,
    /// since another release's library may send it in another form.
    pub title: String,
    /// Per-(kind, workspace/library) "Window N": library-owned, persisted,
    /// stable. On the wire so a client can recompose the title fully.
    pub ordinal: u32,
    /// Optional user text appended to the generated `Window N` display label.
    /// Kept separate from the library-owned title and ordinal so clients never
    /// need to parse either. Empty is the default and is omitted from the wire.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// `kind == Workspace`: the full workspace root path. `None` for a terminal
    /// window; omitted from the wire when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    /// Route prefix of the tenant serving this window's content. The client
    /// attaches under it.
    pub prefix: String,
    /// Per-tenant bearer for `prefix`; empty when the owning tenant is off (a
    /// persisted workspace window whose workspace is not mounted, so the desktop
    /// turns it on before attaching).
    pub token: String,
    /// A durable library record exists (survives client disconnect AND library
    /// restart). True for every feed row in this model.
    pub persisted: bool,
    /// A `/ws` socket tagged with `window_id` is live right now: some client has
    /// it open (visible OR buried; the server cannot tell those apart).
    pub connected: bool,
    /// The clients that hold a live `/ws` socket for `window_id`: the tags
    /// those sockets came with (`/ws?w=<id>&h=<holder>`), each once and
    /// sorted. A client that put its own tag on its socket reads here whether
    /// that socket is live, which `connected` cannot say when another client
    /// holds the same window. A socket with no tag counts toward `connected`
    /// and is in no list, so a connected window can list none. `None`,
    /// omitted from the wire, is a record whose sender cannot say, a server
    /// that does not count holders, and is not an empty list: this library
    /// always sends the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holders: Option<Vec<String>>,
    /// A file transfer (upload or download) is in flight for this window right
    /// now. Volatile per-push state (the whole set is re-assembled each push), so
    /// a client with no `/ws` view of the serving tenant -- the desktop onto a
    /// remote devserver -- still learns a window is mid-transfer and can guard its
    /// close. `#[serde(default)]`: a record without the field reads `false`.
    #[serde(default)]
    pub active_transfer: bool,
    /// This is a CONTROL terminal: a devserver's script-connection window
    /// (running the connect script; the desktop surfaces it in that
    /// devserver's feed, tagged with the devserver's `library_id`, and the
    /// launcher renders it FIRST in the devserver's window list), or a tmux
    /// control-mode connection's control window while the connection runs
    /// (`tmux` then says which). Omitted from the wire when false (the common
    /// case), so only a control window carries it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub control: bool,
    /// Set on a window of a tmux control-mode connection: which connection,
    /// and whether this is its control window. It lasts the connection and
    /// is never written to disk; omitted from the wire on a plain row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux: Option<TmuxWindowMark>,
    /// Server-persisted visibility: `true` ⇒ the window is BURIED/hidden (the
    /// desktop keeps it closed on connect; the launcher renders it as hidden).
    /// The server is the source of truth (set via `POST …/visibility`), so a
    /// desktop connect mirrors the saved layout instead of force-opening every
    /// window. Omitted from the wire when false (the common case) -- the launcher
    /// treats absent as visible.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// Which client surface minted this window. `browser` marks a browser-tab
    /// mint that chan-desktop skips (never opens a native twin); omitted from
    /// the wire when native (the common case), and absent reads as native so
    /// existing rows stay native.
    #[serde(default, skip_serializing_if = "WindowOrigin::is_native")]
    pub origin: WindowOrigin,
    /// A workspace window asks its first page to open a terminal when no layout is saved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start_terminal: bool,
    /// A native surface owns this ordinary terminal's exit decision.
    /// Present while active, awaiting an answer, or kept after exit; absent
    /// for older peers and windows without a native exit owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_terminal: Option<NativeTerminalClaim>,
}

/// The exact exited session and native surface awaiting a close decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeTerminalExit {
    pub session: String,
    pub generation: u64,
}

/// The native incarnation that will answer a standalone terminal exit.
/// Persisted because a remote native surface can outlive its library host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeTerminalClaim {
    pub native_window: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<NativeTerminalExit>,
    /// Last known active incarnation, retained across host restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<NativeTerminalExit>,
    /// Keep was answered; the exit still prevents an automatic fresh shell.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept: bool,
}

fn native_terminal_row(row: &PersistedWindow) -> bool {
    row.kind == WindowKind::Terminal && row.origin.is_native() && !row.control && row.tmux.is_none()
}

impl std::fmt::Debug for WindowRecord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WindowRecord")
            .field("window_id", &self.window_id)
            .field("library_id", &self.library_id)
            .field("kind", &self.kind)
            .field("title", &self.title)
            .field("ordinal", &self.ordinal)
            .field("label", &self.label)
            .field("workspace_path", &self.workspace_path)
            .field("prefix", &self.prefix)
            .field("token", &"[REDACTED]")
            .field("persisted", &self.persisted)
            .field("connected", &self.connected)
            .field("holders", &self.holders)
            .field("active_transfer", &self.active_transfer)
            .field("control", &self.control)
            .field("tmux", &self.tmux)
            .field("hidden", &self.hidden)
            .field("origin", &self.origin)
            .field("start_terminal", &self.start_terminal)
            .finish()
    }
}

/// The window-set watch frame: a full snapshot pushed on connect and on every
/// change (mint, discard, bury, connect, disconnect), driven by the registry's
/// [`WindowRegistry::change_notify`]. A full snapshot rather than a delta keeps
/// the reconcile idempotent and lets a dropped frame self-heal on the next one.
/// (The plain list endpoint returns the bare `Vec<WindowRecord>`; the watch
/// wraps it so a future frame can add sibling fields.)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSet {
    pub windows: Vec<WindowRecord>,
    /// Per-tenant leaders for leader-gated affordances: tenant route `prefix` ->
    /// that tenant's leader `window_id`. A launcher correlates
    /// `leaders[record.prefix]` and checks it against its own window ids to know
    /// where it leads. Additive: absent (omitted) when no mounted tenant has a
    /// live leader, and a client that ignores it still reconciles windows.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub leaders: BTreeMap<String, String>,
    /// The live tmux control-mode connections, one record each, for the
    /// launcher's card per connection. Omitted when there is none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tmux_connections: Vec<TmuxConnectionRecord>,
}

/// The mark a window of a tmux control-mode connection carries: which
/// connection it belongs to, and whether it is the connection's control
/// window (the terminal `tmux -CC` ran in) or one of its tmux windows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmuxWindowMark {
    /// The connection's id: its control session's id, unique across the host
    /// for the connection's life.
    pub connection: String,
    /// The connection's control window, as against a tmux window of it.
    pub control: bool,
    /// The row's label is one the user gave it in Computers. It stands while
    /// it is set: tmux's names for the window are left to the connection's
    /// record and label the row again once the user clears theirs. Known to
    /// this process alone, since the wire carries the label and not whose
    /// it is.
    #[serde(skip)]
    pub user_label: bool,
}

/// One live tmux control-mode connection, as the window feed and
/// `GET /api/library/tmux` list it: the launcher's card. Assembled by the
/// host from the status the connection's gate publishes on each structural
/// change, kept in the window registry for the connection's life.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmuxConnectionRecord {
    /// The connection's id: its control session's id. Requests go to
    /// `POST /api/library/tmux/{connection}/request`.
    pub connection: String,
    /// The library whose terminal the connection runs in; the card groups
    /// under it.
    pub library_id: String,
    /// The foreground that printed the marker, which titles the card.
    pub origin: TmuxOrigin,
    /// The connected tmux's version, `major.minor`.
    pub version: String,
    /// The tmux session the client is attached to, once announced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<TmuxSessionStatus>,
    /// Every window tmux listed, in id order, with the chan window minted
    /// for each that has one.
    pub windows: Vec<TmuxWindowStatus>,
    /// Most tmux windows opened as chan windows at the attach; the rest open
    /// on request.
    pub window_cap: usize,
    /// The most recent errors, oldest first.
    pub errors: Vec<String>,
    /// The connection's control window: the row marked
    /// `tmux: {connection, control: true}`.
    pub control_window: String,
}

impl TmuxConnectionRecord {
    /// The record of `connection`, whose control session's terminal belongs
    /// to `library_id` and whose control window is `control_window`, from the
    /// status its gate published.
    pub fn new(
        connection: &str,
        library_id: &str,
        control_window: &str,
        status: TmuxConnectionStatus,
    ) -> Self {
        Self {
            connection: connection.to_owned(),
            library_id: library_id.to_owned(),
            origin: status.origin,
            version: status.version,
            session: status.session,
            windows: status.windows,
            window_cap: status.window_cap,
            errors: status.errors,
            control_window: control_window.to_owned(),
        }
    }
}

/// Body of `POST /api/library/windows`, the mint request. The client supplies
/// the kind (plus `workspace_path` for a workspace window); the library supplies
/// the `window_id`, persists the record, and returns the assembled
/// [`WindowRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateWindow {
    pub kind: WindowKind,
    /// Required for `kind == Workspace`; omitted for a terminal window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    /// Client-claimed affinity: `browser` when a browser tab mints the window,
    /// so chan-desktop never opens a native twin. Absent (the desktop / CLI
    /// mint) reads as native; honest-client input, same trust as the acting
    /// window id.
    #[serde(default, skip_serializing_if = "WindowOrigin::is_native")]
    pub origin: WindowOrigin,
    /// The caller's claimed acting window id, checked against the target tenant's
    /// leader for the create gate. Honest-client input, not proof of identity;
    /// absent on a legacy / desktop-launcher caller, which the gate allows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acting_window_id: Option<String>,
    /// A workspace window asks its first page to open a terminal when no layout is saved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start_terminal: bool,
}

// ---------------------------------------------------------------------------
// Durable registry (the source of truth).
// ---------------------------------------------------------------------------

/// The durable on-disk row for one window: everything that survives a library
/// restart. The live `prefix`/`token`/`connected`/`holders` are NOT here; they
/// are assembled at read time (see [`Self::to_record`]). Field names are the
/// persisted contract, pinned by `persisted_window_pins_field_names`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedWindow {
    pub window_id: String,
    pub kind: WindowKind,
    pub title: String,
    pub ordinal: u32,
    /// User-supplied terminal/workspace-window caption. Empty on legacy rows
    /// and omitted from disk to preserve their existing shape.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    /// A control terminal: a devserver's connect-script window, the transient
    /// row minted via [`WindowRegistry::create_control`] (per-connection,
    /// desktop-driven, reaped on PTY exit), or a tmux connection's control
    /// window while the connection runs
    /// ([`WindowRegistry::create_tmux_control_window`]; released to a plain
    /// row when it ends). A control row is NEVER written to disk (see
    /// `WindowRegistry::save_best_effort`). `skip_serializing_if` default
    /// keeps a normal row's on-disk shape unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub control: bool,
    /// Set on a window of a tmux control-mode connection: the connection
    /// and whether this is its control window. The connection does not
    /// survive the process, so no save writes a marked row: a crash leaves
    /// no buried window behind. Like `control`, the mark is on the wire for
    /// the readers of the window set, not in the store; the control window
    /// loses it when the connection ends and is saved from then on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux: Option<TmuxWindowMark>,
    /// Owning library override. `None` ⇒ this row belongs to the host's own
    /// library (the common case; assembly stamps the host's `library_id`).
    /// `Some(id)` ⇒ a FOREIGN library_id, used by the control row: it is minted
    /// in the desktop's LOCAL embedded library but GROUPS under the remote
    /// devserver's `library_id`. (Local-vs-remote OPEN routing keys off
    /// `control`, NOT this id -- see the desktop opener.) `skip_serializing_if`
    /// default keeps a normal row's on-disk shape unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_id: Option<String>,
    /// Server-persisted visibility: `true` ⇒ buried/hidden. The
    /// devserver is the source of truth; the desktop mirrors it on connect.
    /// Surfaced on the wire as [`WindowRecord::hidden`]. `skip_serializing_if`
    /// default keeps an existing/visible row's on-disk shape unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// Which client surface minted this window. Persisted so a browser-minted
    /// window stays browser across a restart (chan-desktop keeps skipping it).
    /// `skip_serializing_if` default keeps a native row's on-disk shape
    /// unchanged; absent reads as native.
    #[serde(default, skip_serializing_if = "WindowOrigin::is_native")]
    pub origin: WindowOrigin,
    /// A workspace window asks its first page to open a terminal when no layout is saved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start_terminal: bool,
    /// Installed before a native page starts a shell. Absent keeps legacy
    /// exit cleanup; a prior desktop ignores this and can explicitly close
    /// a retained row. Metadata edits do not change the native incarnation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_terminal: Option<NativeTerminalClaim>,
}

impl PersistedWindow {
    /// Assemble the wire [`WindowRecord`] from this durable row plus the live
    /// state the route layer holds: the owning `library_id`, the serving
    /// tenant's `prefix` + `token` (empty when the tenant is off), whether
    /// a `/ws` socket is currently `connected`, and the `holders` of the
    /// window's sockets, empty when none is tagged or none is live.
    /// `persisted` is always true for a row that exists in the registry.
    pub fn to_record(
        &self,
        library_id: String,
        prefix: String,
        token: String,
        connected: bool,
        holders: Vec<String>,
    ) -> WindowRecord {
        WindowRecord {
            window_id: self.window_id.clone(),
            library_id,
            kind: self.kind,
            title: self.title.clone(),
            ordinal: self.ordinal,
            label: self.label.clone(),
            workspace_path: self.workspace_path.clone(),
            prefix,
            token,
            // A control row is transient (in-memory only, never on disk), so it
            // is NOT persisted; every other registry row is durable.
            persisted: !self.control,
            connected,
            holders: Some(holders),
            // The live transfer bit is overlaid by the feed assembly
            // (`assemble_window_records`), the one place that holds tenant
            // transfer state; a freshly assembled/minted record defaults off.
            active_transfer: false,
            control: self.control,
            tmux: self.tmux.clone(),
            hidden: self.hidden,
            origin: self.origin,
            start_terminal: self.start_terminal,
            native_terminal: self.native_terminal.clone(),
        }
    }
}

/// Per-library state that lives beside the window set but is NOT a window: the
/// first-open marker. Kept in a sibling `*-state.json` rather than a field on
/// the window-set store so the window store stays one JSON array of window
/// rows (the readable ones are `PersistedWindow`, whose serde shape is the
/// persisted contract pinned by `persisted_window_pins_field_names`; the rows
/// this build cannot read it keeps opaque and writes back at the array's tail)
/// and so this internal lifecycle flag can never leak into the window feed.
/// Field names are the persisted contract.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct LibraryState {
    /// The library has already minted its one first-open terminal. Once set, an
    /// emptied window registry (the user closed every window) does NOT re-mint:
    /// "closed it → reopening comes up with no terminal".
    #[serde(default)]
    first_open_done: bool,
}

/// A persisted row this build cannot read, held as the JSON value the file
/// carried so every save writes it back rather than replacing the file with a
/// set that omits it. It never reaches the window set, the feed, or any
/// consumer; `window_id` is read out of the raw value only so the mint treats
/// that id as taken.
struct UnreadableRow {
    window_id: Option<String>,
    raw: serde_json::Value,
}

/// The library's window registry: the durable window set, the mint, and the
/// change broadcaster. Library-level (one per library; a workspace window and a
/// terminal window both live here), persisted to `store_path`. Cheap to share
/// behind an `Arc`; the route layer holds one and reads/writes it per request.
pub struct WindowRegistry {
    store_path: PathBuf,
    /// Sibling state store (`<store_path stem>-state.json`) for the first-open
    /// marker. Derived once at open so the marker and the window set always sit
    /// in the same library directory.
    state_path: PathBuf,
    windows: Mutex<Vec<PersistedWindow>>,
    /// Rows this build could not read, in their on-disk order. Fixed for the
    /// registry's life: nothing edits or lists them, and every save writes
    /// them back after the durable rows.
    unreadable: Vec<UnreadableRow>,
    /// A failed whole-store read cannot prove that an absent id was discarded.
    store_readable: bool,
    // Allocated while holding the data lock; saves may acquire their lock in
    // a different order, but only newer snapshots may reach disk.
    next_save: AtomicU64,
    latest_save: Mutex<u64>,
    #[cfg(test)]
    pre_save_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    fail_after_save: std::sync::atomic::AtomicBool,
    /// Per-library state that is not a window (the first-open marker). Guarded
    /// independently of `windows` since the open path reads/sets it without
    /// touching the window set.
    state: Mutex<LibraryState>,
    /// Fires on every change (create/remove). The watch endpoint awaits this
    /// and republishes a fresh [`WindowSet`] snapshot. A consumer must register
    /// its `notified()` BEFORE taking its snapshot, so a change between snapshot
    /// and re-await is not missed (`Notify` stores no permit for
    /// `notify_waiters`).
    notify: Arc<Notify>,
    /// Ids of the throwaway terminal windows ([`Self::create_throwaway_terminal`]):
    /// ordinary rows in the window set that no save writes, so they last only
    /// as long as this process. An id stays here after its row is removed: a
    /// save of a snapshot taken before the removal must still leave the row
    /// out, and ids are random 64-bit values that a later mint will not
    /// reuse. Locked last, after `windows` when both are held.
    throwaway: Mutex<HashSet<String>>,
    /// Mints that should not take initial OS focus if built natively. This
    /// lives only for this process, so restored records use the default.
    /// Locked after `windows` when both are held.
    background_mints: Mutex<HashSet<String>>,
    /// The live tmux control-mode connections by id, as the host reports
    /// them from each gate's status: in memory only, since a connection
    /// ends with the process. Locked alone.
    tmux_connections: Mutex<BTreeMap<String, TmuxConnectionRecord>>,
}

impl WindowRegistry {
    /// Open the registry at `store_path`, loading any persisted window set plus
    /// the sibling first-open state. An absent store starts empty rather than
    /// refusing to start (the windows reappear as clients re-create them). The
    /// set is read row by row, so a row this build cannot read (a `kind` or
    /// `origin` tag it does not know, a damaged row) costs that row alone: it
    /// is logged, held outside the window set, and written back by every save,
    /// so this build never replaces rows another build wrote with a set that
    /// omits them. A store that is not a JSON array at all, or a state file
    /// that does not parse, starts from the empty set or the default state,
    /// logged.
    pub fn open(store_path: PathBuf) -> Self {
        let loaded = match read_store(&store_path) {
            Ok(Some(bytes)) => read_window_rows(&store_path, &bytes),
            Ok(None) => Some((Vec::new(), Vec::new())),
            Err(_) => None,
        };
        let store_readable = loaded.is_some();
        let (windows, unreadable) = loaded.unwrap_or_default();
        let state_path = state_path_for(&store_path);
        let state = read_store(&state_path)
            .ok()
            .flatten()
            .and_then(|bytes| match serde_json::from_slice(&bytes) {
                Ok(state) => Some(state),
                Err(error) => {
                    tracing::warn!(
                        store = %state_path.display(),
                        %error,
                        "unreadable library state; starting from the default"
                    );
                    None
                }
            })
            .unwrap_or_default();
        Self {
            store_path,
            state_path,
            windows: Mutex::new(windows),
            unreadable,
            store_readable,
            next_save: AtomicU64::new(0),
            latest_save: Mutex::new(0),
            #[cfg(test)]
            pre_save_hook: Mutex::new(None),
            #[cfg(test)]
            fail_after_save: std::sync::atomic::AtomicBool::new(false),
            state: Mutex::new(state),
            notify: Arc::new(Notify::new()),
            throwaway: Mutex::new(HashSet::new()),
            background_mints: Mutex::new(HashSet::new()),
            tmux_connections: Mutex::new(BTreeMap::new()),
        }
    }

    /// Whether this library has already minted its first-open terminal. The open
    /// path gates the one-shot mint on `!first_open_done()` (and an empty
    /// registry), so a closed-then-reopened library does not re-mint.
    pub fn first_open_done(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .first_open_done
    }

    /// Mark the first-open terminal as minted and persist it atomically (same
    /// tmp+fsync+rename discipline as the window set). Idempotent: a no-op once
    /// already set. Persisted before the open path returns so a crash right
    /// after the mint cannot re-mint on the next boot.
    pub fn mark_first_open_done(&self) {
        let snapshot = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.first_open_done {
                return;
            }
            state.first_open_done = true;
            state.clone()
        };
        if let Err(e) = save_atomic(&self.state_path, &snapshot) {
            tracing::warn!("persisting library first-open state: {e}");
        }
    }

    /// Whether the durable window set is currently empty. The open path mints
    /// the first-open terminal only on an empty registry, so a library that
    /// already has persisted windows never gets an extra one. Rows this build
    /// cannot read do not count: it can neither show them nor mint against
    /// them. A set first-open marker stops the mint in a library another build
    /// has already opened; an unmarked library holding only rows this build
    /// cannot read opens as empty and mints one.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Mint and persist a new NATIVE window of `kind` (with `workspace_path` for
    /// a workspace window). The library owns the id, the ordinal, and the title;
    /// returns the durable row. Fires the change notification. A convenience
    /// wrapper over [`Self::create_with_origin`] for a native mint.
    pub fn create(&self, kind: WindowKind, workspace_path: Option<String>) -> PersistedWindow {
        self.create_with_origin(kind, workspace_path, WindowOrigin::Native)
    }

    /// Mint and persist a new window with an explicit client `origin`, stamped at
    /// creation so a browser-minted row is never briefly visible as native to the
    /// desktop reconciler. Otherwise identical to [`Self::create`].
    pub fn create_with_origin(
        &self,
        kind: WindowKind,
        workspace_path: Option<String>,
        origin: WindowOrigin,
    ) -> PersistedWindow {
        self.create_with_origin_and_start(kind, workspace_path, origin, false)
    }

    /// Mint a workspace window with its optional first-load terminal request.
    pub fn create_with_origin_and_start(
        &self,
        kind: WindowKind,
        workspace_path: Option<String>,
        origin: WindowOrigin,
        start_terminal: bool,
    ) -> PersistedWindow {
        self.create_with_origin_and_start_focus(kind, workspace_path, origin, start_terminal, true)
    }

    /// Mint with a native initial-focus request. The request is held beside
    /// the registry row, never written to the window store.
    pub fn create_with_origin_and_start_focus(
        &self,
        kind: WindowKind,
        workspace_path: Option<String>,
        origin: WindowOrigin,
        start_terminal: bool,
        focus: bool,
    ) -> PersistedWindow {
        let (row, snapshot) = {
            let mut windows = self.lock();
            let window_id = mint_id(&windows, &self.unreadable);
            let ordinal = next_ordinal(&windows, kind, workspace_path.as_deref());
            let title = window_title(kind, ordinal, workspace_path.as_deref());
            let row = PersistedWindow {
                window_id,
                kind,
                title,
                ordinal,
                label: String::new(),
                workspace_path,
                control: false,
                tmux: None,
                library_id: None,
                hidden: false,
                origin,
                start_terminal,
                native_terminal: None,
            };
            windows.push(row.clone());
            if !focus {
                self.background_mints
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(row.window_id.clone());
            }
            (row, self.save_snapshot(&windows))
        };
        self.save_best_effort(&snapshot);
        self.notify.notify_waiters();
        row
    }

    /// Read the local native builder's initial-focus choice without consuming it.
    /// A failed build must leave a background mint unfocused on retry.
    pub fn requests_initial_focus(&self, window_id: &str) -> bool {
        !self
            .background_mints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(window_id)
    }

    /// Clear the background choice after the native window builds successfully.
    pub fn clear_initial_focus_suppression(&self, window_id: &str) {
        self.background_mints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(window_id);
    }

    /// A focused request supersedes a background mint before its first build.
    pub fn request_focus(&self, window_id: &str) {
        self.background_mints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(window_id);
    }

    /// Mint a throwaway terminal window: a native standalone terminal row,
    /// ordinal and title minted like [`Self::create_with_origin`]'s, that no
    /// save writes, so a relaunch does not restore it. Unlike every other
    /// create it does NOT fire the change notification: the caller prepares
    /// the window's first content under its id first and then fires
    /// [`Self::change_notify`], so the surface that opens the window already
    /// sees that content.
    pub fn create_throwaway_terminal(&self) -> PersistedWindow {
        let mut windows = self.lock();
        let window_id = mint_id(&windows, &self.unreadable);
        let ordinal = next_ordinal(&windows, WindowKind::Terminal, None);
        let row = PersistedWindow {
            window_id,
            kind: WindowKind::Terminal,
            title: window_title(WindowKind::Terminal, ordinal, None),
            ordinal,
            label: String::new(),
            workspace_path: None,
            control: false,
            tmux: None,
            library_id: None,
            hidden: false,
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        self.throwaway_ids().insert(row.window_id.clone());
        windows.push(row.clone());
        row
    }

    /// Whether `window_id` is a throwaway terminal window.
    pub fn is_throwaway(&self, window_id: &str) -> bool {
        self.throwaway_ids().contains(window_id)
    }

    fn throwaway_ids(&self) -> MutexGuard<'_, HashSet<String>> {
        self.throwaway.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Mint a transient devserver CONTROL terminal row: `kind = Terminal`,
    /// `control = true`, `ordinal 0` (rendered first), tagged with the FOREIGN
    /// devserver `library_id` so it GROUPS under that devserver. The desktop
    /// supplies the `window_id` (the stable native control-window label) so the
    /// launcher's hide/open resolves straight to the live window. The session
    /// runs on a LOCAL control tenant; the assembly resolves its prefix/token
    /// from there (Local-vs-remote OPEN routing keys off `control`, not the
    /// foreign id). NOT persisted to disk (per-connection; reaped on PTY exit)  --
    /// a re-connect under the same label replaces any stale row. Fires the
    /// change notification.
    pub fn create_control(&self, window_id: String, library_id: String) -> PersistedWindow {
        let row = PersistedWindow {
            window_id,
            kind: WindowKind::Terminal,
            title: "Control Terminal".to_string(),
            ordinal: 0,
            label: String::new(),
            workspace_path: None,
            control: true,
            tmux: None,
            library_id: Some(library_id),
            hidden: false,
            // A control terminal is a desktop-native window.
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        {
            let mut windows = self.lock();
            // Re-connect reuses the stable label; drop any prior row first so the
            // set never carries two control rows for one devserver.
            windows.retain(|w| w.window_id != row.window_id);
            windows.push(row.clone());
        }
        // No persist: control rows are in-memory only (save_best_effort filters
        // them anyway); just signal the feed.
        self.notify.notify_waiters();
        row
    }

    /// Mint a window for a tmux control-mode connection's tmux window: a row
    /// of `kind` for `workspace_path`, native, shown, labelled with the tmux
    /// window's name cut to the label bound, and marked with `connection`,
    /// which keeps it out of every save: the connection ends with the
    /// process, so a crash leaves no row behind.
    /// Ordinal and title are minted like [`Self::create_with_origin`]'s, and
    /// a save of the durable rows made while the row lives leaves it out.
    /// Fires the change notification.
    pub fn create_tmux_window(
        &self,
        kind: WindowKind,
        workspace_path: Option<String>,
        connection: &str,
        label: &str,
    ) -> PersistedWindow {
        let mark = TmuxWindowMark {
            connection: connection.to_owned(),
            control: false,
            user_label: false,
        };
        self.mint_tmux_row(kind, workspace_path, mark, None, label, false)
    }

    /// Mint the control window of the tmux control-mode connection
    /// `connection`: a row of `kind` for `workspace_path` that is `control`,
    /// hidden (the launcher shows it as the connection's card's control row,
    /// shown on request) and marked as the connection's control window,
    /// titled `title` (from the connection's origin) over the ordinal a
    /// plain window of the family would take, which titles it again when
    /// the connection ends ([`Self::release_tmux_control`]). Never saved
    /// while marked. Fires the change notification.
    pub fn create_tmux_control_window(
        &self,
        kind: WindowKind,
        workspace_path: Option<String>,
        connection: &str,
        title: &str,
    ) -> PersistedWindow {
        let mark = TmuxWindowMark {
            connection: connection.to_owned(),
            control: true,
            user_label: false,
        };
        self.mint_tmux_row(kind, workspace_path, mark, Some(title), "", true)
    }

    fn mint_tmux_row(
        &self,
        kind: WindowKind,
        workspace_path: Option<String>,
        mark: TmuxWindowMark,
        title: Option<&str>,
        label: &str,
        hidden: bool,
    ) -> PersistedWindow {
        let row = {
            let mut windows = self.lock();
            let window_id = mint_id(&windows, &self.unreadable);
            let ordinal = next_ordinal(&windows, kind, workspace_path.as_deref());
            let title = title
                .map(str::to_owned)
                .unwrap_or_else(|| window_title(kind, ordinal, workspace_path.as_deref()));
            let row = PersistedWindow {
                window_id,
                kind,
                title,
                ordinal,
                label: label.chars().take(MAX_WINDOW_LABEL_CHARS).collect(),
                workspace_path,
                control: mark.control,
                tmux: Some(mark),
                library_id: None,
                hidden,
                origin: WindowOrigin::Native,
                start_terminal: false,
                native_terminal: None,
            };
            windows.push(row.clone());
            row
        };
        self.notify.notify_waiters();
        row
    }

    /// Make the existing row `window_id` the control window of `connection`
    /// again, titled `title`: a control window released by an earlier
    /// connection whose terminal ran `tmux -CC` once more. The row keeps its
    /// ordinal and visibility and leaves the save set while marked. Returns
    /// whether a row matched; fires the change notification when so.
    pub fn mark_tmux_control(&self, window_id: &str, connection: &str, title: &str) -> bool {
        let (matched, snapshot) = {
            let mut windows = self.lock();
            let matched = match windows.iter_mut().find(|w| w.window_id == window_id) {
                Some(w) => {
                    w.control = true;
                    w.native_terminal = None;
                    w.tmux = Some(TmuxWindowMark {
                        connection: connection.to_owned(),
                        control: true,
                        user_label: false,
                    });
                    w.title = title.to_owned();
                    true
                }
                None => false,
            };
            (matched, self.save_snapshot(&windows))
        };
        if matched {
            // The row leaves the store with the mark, as a fresh control
            // window never enters it.
            self.save_best_effort(&snapshot);
            self.notify.notify_waiters();
        }
        matched
    }

    /// The connection of control window `window_id` ended: the row becomes a
    /// plain window of its family, with `control` and the mark cleared, the
    /// title its ordinal composes and shown, so the shell that drew again is
    /// in front, saved from now on like any other. Returns the row as it now
    /// reads, or `None` when `window_id` names no marked control window;
    /// fires the change notification on a release.
    pub fn release_tmux_control(&self, window_id: &str) -> Option<PersistedWindow> {
        let (released, snapshot) = {
            let mut windows = self.lock();
            let released = windows
                .iter_mut()
                .find(|w| {
                    w.window_id == window_id && w.tmux.as_ref().is_some_and(|mark| mark.control)
                })
                .map(|w| {
                    w.control = false;
                    w.tmux = None;
                    w.hidden = false;
                    w.title = window_title(w.kind, w.ordinal, w.workspace_path.as_deref());
                    w.clone()
                });
            (released, self.save_snapshot(&windows))
        };
        if released.is_some() {
            self.save_best_effort(&snapshot);
            self.notify.notify_waiters();
        }
        released
    }

    /// Record or replace the live connection `record.connection`. Fires the
    /// change notification, so the feed's next frame carries it.
    pub fn set_tmux_connection(&self, record: TmuxConnectionRecord) {
        self.tmux_connections_lock()
            .insert(record.connection.clone(), record);
        self.notify.notify_waiters();
    }

    /// Drop the live connection `connection`. Returns whether one was held;
    /// fires the change notification when so.
    pub fn remove_tmux_connection(&self, connection: &str) -> bool {
        let removed = self.tmux_connections_lock().remove(connection).is_some();
        if removed {
            self.notify.notify_waiters();
        }
        removed
    }

    /// The live connections, in id order.
    pub fn tmux_connections(&self) -> Vec<TmuxConnectionRecord> {
        self.tmux_connections_lock().values().cloned().collect()
    }

    fn tmux_connections_lock(&self) -> MutexGuard<'_, BTreeMap<String, TmuxConnectionRecord>> {
        self.tmux_connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Drop the window `window_id` from the durable set: the discard mechanism.
    /// The policy of when to discard versus bury lives in the route/desktop
    /// layer. Returns whether a row was removed; fires the change notification
    /// when so.
    pub fn remove(&self, window_id: &str) -> bool {
        let (removed, snapshot) = {
            let mut windows = self.lock();
            let before = windows.len();
            windows.retain(|w| w.window_id != window_id);
            (windows.len() != before, self.save_snapshot(&windows))
        };
        if removed {
            self.background_mints
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(window_id);
            self.save_best_effort(&snapshot);
            self.notify.notify_waiters();
        }
        removed
    }

    /// Remove `window_id` ONLY if it is a NON-CONTROL terminal window whose PTY
    /// exited while detached. A
    /// workspace window (its panes' deaths must not close it) and a control
    /// window (the desktop exit-watcher owns those) are left untouched, so this
    /// is safe to fire from the shared terminal tenant's reap hook. Returns
    /// whether a row was removed; fires the change notification when so.
    pub fn remove_terminal(&self, window_id: &str) -> bool {
        let (removed, snapshot) = {
            let mut windows = self.lock();
            let before = windows.len();
            windows.retain(|w| {
                !(w.window_id == window_id
                    && matches!(w.kind, WindowKind::Terminal)
                    && !w.control
                    && w.native_terminal.is_none())
            });
            (windows.len() != before, self.save_snapshot(&windows))
        };
        if removed {
            self.background_mints
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(window_id);
            self.save_best_effort(&snapshot);
            self.notify.notify_waiters();
        }
        removed
    }

    /// Claim a shown, ordinary native terminal before its page can start a
    /// shell. Replacing the native incarnation keeps an unanswered exit, so
    /// rebuilding a surface cannot silently respawn its shell.
    pub fn claim_native_terminal(
        &self,
        window_id: &str,
        native_window: &str,
    ) -> Result<NativeTerminalClaim, String> {
        if native_window.is_empty() || native_window.len() > 128 {
            return Err("invalid native window identity".into());
        }
        let mut result = Err("native terminal window is no longer shown".into());
        self.update_row(window_id, |row| {
            if !native_terminal_row(row) || row.hidden {
                return false;
            }
            let claim = NativeTerminalClaim {
                native_window: native_window.to_owned(),
                pending: row
                    .native_terminal
                    .as_ref()
                    .and_then(|claim| claim.pending.clone()),
                active: row
                    .native_terminal
                    .as_ref()
                    .and_then(|claim| claim.active.clone()),
                kept: row.native_terminal.as_ref().is_some_and(|claim| claim.kept),
            };
            let changed = row.native_terminal.as_ref() != Some(&claim);
            result = Ok(claim.clone());
            row.native_terminal = Some(claim);
            changed
        });
        result
    }

    /// Retain a claimed native row on exit. The host has already checked that
    /// the exited session did not move and no other live session occupies it.
    /// An unclaimed row returns false and follows the legacy reap path.
    pub fn defer_terminal_exit(&self, window_id: &str, exit: NativeTerminalExit) -> bool {
        let mut retained = false;
        self.update_row(window_id, |row| {
            if !native_terminal_row(row) || row.hidden {
                return false;
            }
            let Some(claim) = row.native_terminal.as_mut() else {
                return false;
            };
            retained = true;
            if claim.pending.as_ref() == Some(&exit) || claim.active.as_ref() != Some(&exit) {
                return false;
            }
            claim.pending = Some(exit);
            claim.active = None;
            claim.kept = false;
            true
        });
        retained
    }

    /// New work or a rebind invalidates the old exit. The current native
    /// incarnation keeps ownership of later exits; unrelated metadata does not.
    pub fn set_native_terminal_session(&self, window_id: &str, active: Option<NativeTerminalExit>) {
        self.update_row(window_id, |row| {
            let Some(claim) = row.native_terminal.as_mut() else {
                return false;
            };
            let changed = claim.active != active || claim.pending.is_some() || claim.kept;
            claim.active = active;
            claim.pending = None;
            claim.kept = false;
            changed
        });
    }

    /// A claimed session could not be restored. Its saved incarnation is the
    /// only identity used for this handoff, never a guessed session generation.
    pub fn defer_missing_native_terminal(&self, window_id: &str, session: Option<&str>) {
        self.update_row(window_id, |row| {
            if !native_terminal_row(row) || row.hidden {
                return false;
            }
            let Some(claim) = row.native_terminal.as_mut() else {
                return false;
            };
            let Some(active) = claim.active.as_ref() else {
                return false;
            };
            if session.is_some_and(|id| id != active.session) {
                return false;
            }
            claim.pending = claim.active.take();
            claim.kept = false;
            true
        });
    }

    /// Consume only this native incarnation's exact exit. The host checks
    /// current sessions before calling. A close removes the row under the
    /// same lock as the identity check; Keep retains its layout and claim.
    pub fn answer_terminal_exit(
        &self,
        window_id: &str,
        expected: &NativeTerminalClaim,
        keep: bool,
    ) -> bool {
        let snapshot = {
            let mut windows = self.lock();
            let Some(index) = windows.iter().position(|row| {
                row.window_id == window_id
                    && native_terminal_row(row)
                    && !row.hidden
                    && expected.pending.is_some()
                    && !expected.kept
                    && row.native_terminal.as_ref() == Some(expected)
            }) else {
                return false;
            };
            if keep {
                windows[index].native_terminal.as_mut().unwrap().kept = true;
            } else {
                windows.remove(index);
            }
            self.save_snapshot(&windows)
        };
        self.save_best_effort(&snapshot);
        self.notify.notify_waiters();
        true
    }

    /// Set window `window_id`'s persisted visibility. Returns `None` for a missing row or whether a matched row changed. An idempotent setting still matches, but only a change persists a durable row and fires the feed notification. Showing a matched row also clears pending background focus suppression, even when its visibility was already set. A control row remains in memory.
    pub fn set_hidden(&self, window_id: &str, hidden: bool) -> Option<bool> {
        let (matched, changed) = self.update_row(window_id, |w| {
            if !hidden {
                self.clear_initial_focus_suppression(window_id);
            }
            let changed = w.hidden != hidden || (hidden && w.native_terminal.is_some());
            w.hidden = hidden;
            if hidden {
                w.native_terminal = None;
            }
            changed
        });
        matched.then_some(changed)
    }

    /// Set `window_id`'s user caption. The route layer excludes generated
    /// control terminals and validates the text; the registry owns persistence
    /// and the watch notification. Returns whether a row matched. Setting the
    /// existing value is an idempotent match and does not rewrite the store.
    ///
    /// A tmux window's row has a label without the user: its tmux window's
    /// name. A caption given to it stands in that name's place until the
    /// user clears it, and an empty caption hands the row back to tmux, with
    /// the name the connection's record holds for the window applied at
    /// once. The caption lasts as long as the row, which is never saved.
    pub fn set_label(&self, window_id: &str, label: String) -> bool {
        self.set_label_shown(window_id, label).0
    }

    /// [`Self::set_label`], answering beside the match the label the row
    /// shows once set, when that is another than it showed before: the
    /// caption, or tmux's name for a tmux window whose caption was cleared.
    /// It is what the window's page is told, and `None` tells it nothing.
    pub fn set_label_shown(&self, window_id: &str, label: String) -> (bool, Option<String>) {
        // Read ahead of the rows' lock, so the two locks never nest.
        let tmux_label = self.tmux_window_label(window_id);
        let mut shown = None;
        let (matched, _) = self.update_row(window_id, |w| {
            let label = match w.tmux.as_mut().filter(|mark| !mark.control) {
                Some(mark) => {
                    mark.user_label = !label.is_empty();
                    if mark.user_label {
                        label
                    } else {
                        tmux_label.unwrap_or_default()
                    }
                }
                None => label,
            };
            if w.label == label {
                return false;
            }
            w.label = label.clone();
            shown = Some(label);
            true
        });
        (matched, shown)
    }

    /// The label row `window_id` carries; `None` for no such row.
    #[cfg(test)]
    pub(crate) fn label(&self, window_id: &str) -> Option<String> {
        self.lock()
            .iter()
            .find(|w| w.window_id == window_id)
            .map(|w| w.label.clone())
    }

    /// Label the tmux window row `window_id` with `label`, its tmux window's
    /// name cut to the label bound, as [`Self::create_tmux_window`] does.
    /// A row the user labelled in Computers keeps that label: tmux renames a
    /// window whenever its active pane's command changes, and the user's
    /// name for the window is not tmux's to replace. Returns the label
    /// stored when it changed; any other row, a control row included, is
    /// left alone. Fires the change notification on a change and saves
    /// nothing, since the row is never saved.
    pub fn relabel_tmux_window(&self, window_id: &str, label: &str) -> Option<String> {
        let label: String = label.chars().take(MAX_WINDOW_LABEL_CHARS).collect();
        let changed = {
            let mut windows = self.lock();
            let row = windows.iter_mut().find(|w| {
                w.window_id == window_id
                    && w.tmux
                        .as_ref()
                        .is_some_and(|mark| !mark.control && !mark.user_label)
            });
            match row {
                Some(w) if w.label != label => {
                    w.label = label.clone();
                    true
                }
                _ => false,
            }
        };
        if !changed {
            return None;
        }
        self.notify.notify_waiters();
        Some(label)
    }

    /// The label tmux's name makes for the tmux window whose chan window is
    /// `window_id`, cut to the label bound, from the record of the
    /// connection that lists it; `None` when no live connection does.
    fn tmux_window_label(&self, window_id: &str) -> Option<String> {
        self.tmux_connections_lock()
            .values()
            .flat_map(|record| &record.windows)
            .find(|window| window.chan_window.as_deref() == Some(window_id))
            .map(|window| {
                window
                    .label()
                    .chars()
                    .take(MAX_WINDOW_LABEL_CHARS)
                    .collect()
            })
    }

    /// Apply `edit` to row `window_id` and return `(matched, changed)`.
    /// Persists and fires the change notification only when `edit` reports a
    /// change.
    fn update_row(
        &self,
        window_id: &str,
        edit: impl FnOnce(&mut PersistedWindow) -> bool,
    ) -> (bool, bool) {
        let (matched, changed, snapshot) = {
            let mut windows = self.lock();
            let mut matched = false;
            let mut changed = false;
            if let Some(w) = windows.iter_mut().find(|w| w.window_id == window_id) {
                matched = true;
                changed = edit(w);
            }
            (matched, changed, self.save_snapshot(&windows))
        };
        if changed {
            self.save_best_effort(&snapshot);
            self.notify.notify_waiters();
        }
        (matched, changed)
    }

    /// Snapshot the durable window set, ordered for stable display: terminals
    /// before workspaces, then by `(workspace_path, ordinal, window_id)`. The
    /// route layer maps each row through [`PersistedWindow::to_record`]. Rows
    /// this build cannot read are never in it (see [`Self::open`]).
    pub fn snapshot(&self) -> Vec<PersistedWindow> {
        let mut windows = self.lock().clone();
        windows.sort_by(|a, b| {
            kind_order(a.kind)
                .cmp(&kind_order(b.kind))
                .then_with(|| a.workspace_path.cmp(&b.workspace_path))
                .then_with(|| a.ordinal.cmp(&b.ordinal))
                .then_with(|| a.window_id.cmp(&b.window_id))
        });
        windows
    }

    /// Read one managed row without confusing unreadable registry state with
    /// confirmed absence. Unlike the display snapshot, this drives an
    /// irreversible client discard, so a poisoned lock or an unreadable row
    /// that might own this id must remain a recoverable service failure.
    pub(crate) fn managed_window(
        &self,
        window_id: &str,
    ) -> Result<Option<PersistedWindow>, crate::Error> {
        let windows = self
            .windows
            .lock()
            .map_err(|_| crate::Error::Config("window registry lock unavailable".into()))?;
        if let Some(row) = windows.iter().find(|row| row.window_id == window_id) {
            return Ok(Some(row.clone()));
        }
        if !self.store_readable
            || self
                .unreadable
                .iter()
                .any(|row| row.window_id.as_deref().is_none_or(|id| id == window_id))
        {
            return Err(crate::Error::Config(
                "window registry membership unavailable".into(),
            ));
        }
        Ok(None)
    }

    /// The change-notification handle for the watch endpoint. Register
    /// `notify.notified()` *before* taking a snapshot to avoid missing a change
    /// that lands between the snapshot and the next await.
    pub fn change_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    /// Persist the window set, logging on failure rather than propagating: a
    /// failed save must not abort a window create/remove (the in-memory set is
    /// still correct; the on-disk copy catches up on the next change).
    fn save_best_effort(&self, (generation, windows): &(u64, Vec<PersistedWindow>)) {
        #[cfg(test)]
        {
            let hook = self.pre_save_hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let mut latest_save = self.latest_save.lock().unwrap_or_else(|e| e.into_inner());
        if *generation <= *latest_save {
            return;
        }
        // A directory-sync error can follow a successful rename. Once a newer
        // save starts, older snapshots must stay excluded even on an error.
        *latest_save = *generation;
        // Control rows are transient/per-connection, tmux-marked windows
        // last their connection and throwaway terminals last one process
        // (in-memory only): never write them, so a desktop crash can't
        // strand a stale window on the next boot. Every other row is
        // written, a tmux control window once its connection released it
        // included, and so is every row this build could not read, so the
        // file never loses what another build wrote.
        let durable: Vec<&PersistedWindow> = {
            let throwaway = self.throwaway_ids();
            windows
                .iter()
                .filter(|w| !w.control && w.tmux.is_none() && !throwaway.contains(&w.window_id))
                .collect()
        };
        let result = save_atomic(
            &self.store_path,
            &StoredRows {
                durable: &durable,
                unreadable: &self.unreadable,
            },
        );
        #[cfg(test)]
        let result = result.and_then(|()| {
            if self.fail_after_save.swap(false, Ordering::Relaxed) {
                Err(std::io::Error::other("injected error after publication"))
            } else {
                Ok(())
            }
        });
        if let Err(e) = result {
            tracing::warn!("persisting window registry: {e}");
        }
    }

    fn save_snapshot(
        &self,
        windows: &MutexGuard<'_, Vec<PersistedWindow>>,
    ) -> (u64, Vec<PersistedWindow>) {
        let generation = self.next_save.fetch_add(1, Ordering::Relaxed) + 1;
        (generation, (*windows).clone())
    }

    /// Recover from a poisoned lock instead of propagating the panic: the
    /// critical sections are simple Vec ops that cannot leave the set
    /// inconsistent, and registry bookkeeping must never abort a window path.
    fn lock(&self) -> MutexGuard<'_, Vec<PersistedWindow>> {
        self.windows.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The on-disk array: this build's durable rows, then the rows it could not
/// read, each written back as the JSON value the file carried. Row order on
/// disk is not a contract (`WindowRegistry::snapshot` sorts for display), so
/// the unreadable rows keep their own relative order at the tail rather than
/// the indexes they were read at.
struct StoredRows<'a> {
    durable: &'a [&'a PersistedWindow],
    unreadable: &'a [UnreadableRow],
}

impl Serialize for StoredRows<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq as _;
        let mut seq = serializer.serialize_seq(Some(self.durable.len() + self.unreadable.len()))?;
        for row in self.durable {
            seq.serialize_element(row)?;
        }
        for row in self.unreadable {
            seq.serialize_element(&row.raw)?;
        }
        seq.end()
    }
}

/// Terminals sort before workspaces in the display order.
fn kind_order(kind: WindowKind) -> u8 {
    match kind {
        WindowKind::Terminal => 0,
        WindowKind::Workspace => 1,
    }
}

/// Whether `id` names a row in the set, readable or not. The mint re-rolls
/// against both so a build that can read the unreadable rows never finds two
/// rows under one id.
fn id_is_taken(windows: &[PersistedWindow], unreadable: &[UnreadableRow], id: &str) -> bool {
    windows.iter().any(|w| w.window_id == id)
        || unreadable
            .iter()
            .any(|row| row.window_id.as_deref() == Some(id))
}

/// Mint a fresh `w-<16 hex>` id (8 random bytes), re-rolling against the current
/// set so the per-library id is unique structurally, not reliant on entropy
/// width. The opaque id never carries meaning; clients treat it as a black box.
fn mint_id(windows: &[PersistedWindow], unreadable: &[UnreadableRow]) -> String {
    mint_id_from(windows, unreadable, random_window_id)
}

/// The re-roll loop behind [`mint_id`], over any candidate source, so a test
/// can offer a taken id first and see the loop pass over it.
fn mint_id_from(
    windows: &[PersistedWindow],
    unreadable: &[UnreadableRow],
    mut candidate: impl FnMut() -> String,
) -> String {
    loop {
        let id = candidate();
        if !id_is_taken(windows, unreadable, &id) {
            return id;
        }
    }
}

/// One random `w-<16 hex>` candidate id.
fn random_window_id() -> String {
    use std::fmt::Write as _;
    let mut bytes = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut id = String::with_capacity(18);
    id.push_str("w-");
    for b in bytes {
        let _ = write!(id, "{b:02x}");
    }
    id
}

/// Allocate "Window N" within the same `(kind, workspace_path)` family.
/// Terminals reuse the lowest free number to mirror terminal-tab numbering.
/// Workspace windows allocate above the current maximum so a window minted
/// after persisted rows are restored sorts after every restored row.
fn next_ordinal(
    windows: &[PersistedWindow],
    kind: WindowKind,
    workspace_path: Option<&str>,
) -> u32 {
    let family = || {
        windows
            .iter()
            .filter(|w| w.kind == kind && w.workspace_path.as_deref() == workspace_path)
    };
    match kind {
        WindowKind::Terminal => {
            let used: HashSet<u32> = family().map(|w| w.ordinal).collect();
            (1u32..)
                .find(|n| !used.contains(n))
                .expect("u32 always has a free ordinal for a realistic window count")
        }
        WindowKind::Workspace => family()
            .map(|w| w.ordinal)
            .max()
            .unwrap_or(0)
            // The ordinals come from the persisted store, so a damaged one
            // can hold any value; an ordinal only orders and titles windows.
            .saturating_add(1),
    }
}

/// The machine-neutral title of a window, from its naming fields:
/// `{workspace} Window N` for a workspace window, where the workspace is its
/// root's last path component, and `Terminal Window N` for a terminal; a
/// workspace root with no last component to name reads `Window N`. The library
/// persists it as the row's [`WindowRecord::title`], which `cs window list`
/// prints with the caption after it, and chan-desktop builds a watched
/// window's OS title from [`window_title_on_machine`], so that OS title ends
/// with what `cs window list` prints for the window. Other names differ: the
/// browser tab and the launcher's rows name a window by its ordinal and
/// caption alone (`Window 1 [notes]`), a control row's title is its minting's
/// (`Control Terminal`, where the desktop shows `Control Terminal - NAME`),
/// and a devserver of another release lists its rows under titles in its
/// own form. No machine and no glyph: a library cannot tell how the client
/// that lists its rows names it.
pub fn window_title(kind: WindowKind, ordinal: u32, workspace_path: Option<&str>) -> String {
    match (kind, workspace_name(kind, workspace_path)) {
        (_, Some(workspace)) => format!("{workspace} Window {ordinal}"),
        (WindowKind::Terminal, None) => format!("Terminal Window {ordinal}"),
        (WindowKind::Workspace, None) => format!("Window {ordinal}"),
    }
}

/// [`window_title`] behind `machine`, the name of the machine that serves the
/// window: `geekom / chan Window 1` for a workspace window, the workspace set
/// off by ` / `, and `geekom Terminal Window 2` for a terminal. The client
/// adds its own glyph ahead of the machine and the caption after.
pub fn window_title_on_machine(
    machine: &str,
    kind: WindowKind,
    ordinal: u32,
    workspace_path: Option<&str>,
) -> String {
    let title = window_title(kind, ordinal, workspace_path);
    match workspace_name(kind, workspace_path) {
        Some(_) => format!("{machine} / {title}"),
        None => format!("{machine} {title}"),
    }
}

/// The workspace a workspace window names: its root's last path component,
/// the short name both a local and a remote root read by. `None` for a
/// terminal and for a root with no last component (`/`).
fn workspace_name(kind: WindowKind, workspace_path: Option<&str>) -> Option<&str> {
    match kind {
        WindowKind::Terminal => None,
        WindowKind::Workspace => workspace_path
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| name.to_str()),
    }
}

/// Read a store file. An absent file is every library's first run and stays
/// silent; any other failure is logged, since the registry starts without the
/// file and its next save replaces whatever is there.
fn read_store(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            tracing::warn!(
                store = %path.display(),
                %error,
                "unreadable store; starting without it"
            );
            Err(error)
        }
    }
}

/// Read the persisted window set one row at a time, so a row this build cannot
/// read (a `kind` or `origin` tag it does not know, a damaged row) costs that
/// row alone rather than the whole set. Each such row is logged once with the
/// store path and its `window_id`, or its index when even that is unreadable,
/// and returned beside the readable rows so a save can write it back. A store
/// that is not a JSON array holds no row this build can keep.
///
/// Every readable plain row's title is composed again from its naming fields
/// ([`window_title`]), so a title another build stored in another form never
/// reaches the window set. A control or tmux-marked row keeps the title it
/// carries, since its title is not composed from those fields; no save writes
/// such a row, so only a store this build did not write holds one.
fn read_window_rows(
    store_path: &Path,
    bytes: &[u8],
) -> Option<(Vec<PersistedWindow>, Vec<UnreadableRow>)> {
    let rows: Vec<serde_json::Value> = match serde_json::from_slice(bytes) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(
                store = %store_path.display(),
                %error,
                "unreadable window store; starting with no windows"
            );
            return None;
        }
    };
    let mut windows = Vec::with_capacity(rows.len());
    let mut unreadable = Vec::new();
    for (index, value) in rows.into_iter().enumerate() {
        match PersistedWindow::deserialize(&value) {
            Ok(mut row) => {
                if !row.control && row.tmux.is_none() {
                    row.title = window_title(row.kind, row.ordinal, row.workspace_path.as_deref());
                }
                windows.push(row);
            }
            Err(error) => {
                let window_id = value
                    .get("window_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                let row = match &window_id {
                    Some(id) => format!("window_id {id}"),
                    None => format!("index {index}"),
                };
                tracing::warn!(
                    store = %store_path.display(),
                    %row,
                    %error,
                    "unreadable window row is kept on disk and hidden from the window set"
                );
                unreadable.push(UnreadableRow {
                    window_id,
                    raw: value,
                });
            }
        }
    }
    Some((windows, unreadable))
}

/// The sibling state-store path for a window store: `<dir>/<stem>-state.json`
/// next to `<dir>/<stem>.json`. Co-locating the first-open marker with the
/// window set keeps both in the one library directory.
fn state_path_for(store_path: &Path) -> PathBuf {
    let stem = store_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "windows".to_string());
    store_path.with_file_name(format!("{stem}-state.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn registry() -> (WindowRegistry, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = WindowRegistry::open(dir.path().join("windows.json"));
        (reg, dir)
    }

    /// Run `f` with every `tracing` event on this thread collected as one line
    /// (`LEVEL field=value ... message=...`), so a test pins what the registry
    /// logs without a subscriber crate in the dependency graph.
    fn capture_logs<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
        struct Capture(Arc<Mutex<Vec<String>>>);
        impl tracing::Subscriber for Capture {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                struct Line(String);
                impl tracing::field::Visit for Line {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        use std::fmt::Write as _;
                        let _ = write!(self.0, " {}={value:?}", field.name());
                    }
                }
                let mut line = Line(event.metadata().level().to_string());
                event.record(&mut line);
                self.0.lock().unwrap().push(line.0);
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }
        let lines = Arc::new(Mutex::new(Vec::new()));
        let out = {
            let _default = tracing::subscriber::set_default(Capture(Arc::clone(&lines)));
            // While at most one dispatcher is registered, tracing-core takes a
            // callsite's interest from the default of whichever thread
            // registers it first, so a test that reaches a callsite first on a
            // thread with no capture caches it as never enabled for every
            // thread. A second registered dispatcher, held as long as the
            // capture, makes registration consult every registered dispatcher
            // instead, and the rebuild after it corrects a callsite another
            // thread registered in the meantime.
            let _registered = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            tracing::callsite::rebuild_interest_cache();
            f()
        };
        let lines = lines.lock().unwrap().clone();
        (out, lines)
    }

    /// Set in the re-run of [`a_capture_sees_a_callsite_another_thread_registered_first`],
    /// the one run in which its half does real work.
    const CALLSITE_CHILD: &str = "CHAN_TEST_CAPTURE_CALLSITE_CHILD";

    /// A warning only the capture pin reaches, so its first registration is
    /// the one the pin arranges.
    fn warn_from_a_callsite_of_its_own() {
        tracing::warn!("a warning only the capture pin logs");
    }

    // The re-run's half. Alone in its process, the capture is the only
    // dispatcher registered unless the capture registers another, so the
    // callsite, first registered on a thread with no subscriber, caches the
    // interest it caches when a test without a capture reaches it first.
    #[test]
    fn a_capture_sees_a_callsite_another_thread_registered_first_child() {
        if std::env::var_os(CALLSITE_CHILD).is_none() {
            return;
        }
        let ((), lines) = capture_logs(|| {
            std::thread::spawn(warn_from_a_callsite_of_its_own)
                .join()
                .unwrap();
            warn_from_a_callsite_of_its_own();
        });
        assert_eq!(
            lines.len(),
            1,
            "the capture sees the warning its own thread logs: {lines:?}"
        );
    }

    #[test]
    fn a_capture_sees_a_callsite_another_thread_registered_first() {
        let caller = std::thread::current()
            .name()
            .expect("libtest caller name")
            .to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .env(CALLSITE_CHILD, "1")
            .args([
                "--exact",
                "windows::tests::a_capture_sees_a_callsite_another_thread_registered_first_child",
                "--nocapture",
                "--test-threads=2",
                "--color=never",
            ])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "capture child failed\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            stdout.contains("test result: ok. 1 passed;"),
            "capture child did not run one test:\n{stdout}"
        );
        let passed = format!("test {caller}_child ... ok");
        assert!(
            stdout.lines().any(|line| line == passed),
            "capture child did not run its caller's child: {caller}\n{stdout}"
        );
    }

    // A stored workspace ordinal at the top of the range (a damaged or
    // hand-edited store) still mints the next window instead of panicking.
    #[test]
    fn a_maximal_stored_ordinal_still_mints_a_workspace_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("windows.json");
        WindowRegistry::open(path.clone()).create(WindowKind::Workspace, Some("/w".into()));
        let mut rows: Vec<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(&path).expect("store")).expect("rows");
        rows[0]["ordinal"] = json!(u32::MAX);
        std::fs::write(&path, serde_json::to_vec(&rows).expect("encode")).expect("write");

        let next = WindowRegistry::open(path).create(WindowKind::Workspace, Some("/w".into()));
        assert_eq!(next.ordinal, u32::MAX);
    }

    // --- wire byte pins -----------------------------------------------------

    #[test]
    fn window_save_cannot_overwrite_a_newer_snapshot() {
        let (store, dir) = registry();
        let store = std::sync::Arc::new(store);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let wait = std::time::Duration::from_secs(5);
        *store.pre_save_hook.lock().unwrap() = Some(Box::new(move || {
            entered_tx.send(()).expect("save entered");
            release_rx.recv_timeout(wait).expect("release first save");
        }));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let first = {
            let store = std::sync::Arc::clone(&store);
            std::thread::spawn(move || {
                store.create(WindowKind::Terminal, None);
                done_tx.send(()).expect("first save done");
            })
        };
        entered_rx
            .recv_timeout(wait)
            .expect("first snapshot captured");
        store.create(WindowKind::Terminal, None);
        release_tx.send(()).expect("release stale snapshot");
        done_rx.recv_timeout(wait).expect("first writer finishes");
        first.join().expect("first writer");

        assert_eq!(
            WindowRegistry::open(dir.path().join("windows.json")).snapshot(),
            store.snapshot(),
            "an older save must not replace the newer durable state"
        );
    }

    #[test]
    fn failed_save_after_publication_cannot_restore_a_stale_snapshot() {
        let (store, dir) = registry();
        let store = std::sync::Arc::new(store);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let wait = std::time::Duration::from_secs(5);
        *store.pre_save_hook.lock().unwrap() = Some(Box::new(move || {
            entered_tx.send(()).expect("save entered");
            release_rx.recv_timeout(wait).expect("release first save");
        }));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let first = {
            let store = std::sync::Arc::clone(&store);
            std::thread::spawn(move || {
                store.create(WindowKind::Terminal, None);
                done_tx.send(()).expect("first save done");
            })
        };
        entered_rx
            .recv_timeout(wait)
            .expect("first snapshot captured");
        store.fail_after_save.store(true, Ordering::Relaxed);
        store.create(WindowKind::Terminal, None);
        assert_eq!(
            WindowRegistry::open(dir.path().join("windows.json")).snapshot(),
            store.snapshot(),
            "the newer snapshot was published before the save reported an error"
        );
        release_tx.send(()).expect("release stale snapshot");
        done_rx.recv_timeout(wait).expect("first writer finishes");
        first.join().expect("first writer");

        assert_eq!(
            WindowRegistry::open(dir.path().join("windows.json")).snapshot(),
            store.snapshot(),
            "an older save must not replace the newer durable state"
        );
    }

    #[test]
    fn window_kind_wire() {
        assert_eq!(
            serde_json::to_value(WindowKind::Terminal).unwrap(),
            json!("terminal")
        );
        assert_eq!(
            serde_json::to_value(WindowKind::Workspace).unwrap(),
            json!("workspace")
        );
        assert_eq!(
            serde_json::from_value::<WindowKind>(json!("workspace")).unwrap(),
            WindowKind::Workspace
        );
    }

    #[test]
    fn window_record_terminal_wire() {
        // Local terminal, live client; `workspace_path` omitted.
        let rec = WindowRecord {
            window_id: "w-1a2b3c4d5e6f7081".into(),
            library_id: "local".into(),
            kind: WindowKind::Terminal,
            title: "Terminal Window 1".into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: None,
            prefix: "/api/terminal".into(),
            token: "tok_term".into(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        let v = serde_json::to_value(&rec).unwrap();
        assert_eq!(
            v,
            json!({
                "window_id": "w-1a2b3c4d5e6f7081",
                "library_id": "local",
                "kind": "terminal",
                "title": "Terminal Window 1",
                "ordinal": 1,
                "prefix": "/api/terminal",
                "token": "tok_term",
                "persisted": true,
                "connected": true,
                "active_transfer": false,
            })
        );
        assert_eq!(rec, serde_json::from_value(v).unwrap());
        let debug = format!("{rec:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("tok_term"));
    }

    #[test]
    fn window_record_workspace_off_wire() {
        // Devserver library, workspace OFF (empty token), no client. `title`
        // is the machine-neutral one; a client names the machine.
        let rec = WindowRecord {
            window_id: "w-99aa88bb77cc66dd".into(),
            library_id: "lib-0f1e2d3c4b5a6978".into(),
            kind: WindowKind::Workspace,
            title: "notes Window 2".into(),
            ordinal: 2,
            label: "release checks".into(),
            workspace_path: Some("/home/u/notes".into()),
            prefix: "/api/notes-1a2b3c".into(),
            token: String::new(),
            persisted: true,
            connected: false,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        assert_eq!(
            serde_json::to_value(&rec).unwrap(),
            json!({
                "window_id": "w-99aa88bb77cc66dd",
                "library_id": "lib-0f1e2d3c4b5a6978",
                "kind": "workspace",
                "title": "notes Window 2",
                "ordinal": 2,
                "label": "release checks",
                "workspace_path": "/home/u/notes",
                "prefix": "/api/notes-1a2b3c",
                "token": "",
                "persisted": true,
                "connected": false,
                "active_transfer": false,
            })
        );
        // `#[serde(default)]`: a record minted before this field existed (no
        // `active_transfer` key) deserializes with the bit off -- the desktop
        // simply sees no in-flight transfer until the next push carries one.
        let legacy = json!({
            "window_id": "w-99aa88bb77cc66dd",
            "library_id": "lib-0f1e2d3c4b5a6978",
            "kind": "workspace",
            "title": "notes Window 2",
            "ordinal": 2,
            "workspace_path": "/home/u/notes",
            "prefix": "/api/notes-1a2b3c",
            "token": "",
            "persisted": true,
            "connected": false,
        });
        let legacy = serde_json::from_value::<WindowRecord>(legacy).unwrap();
        assert!(!legacy.active_transfer);
        assert_eq!(legacy.label, "", "legacy rows default to no user text");
    }

    /// A record's `holders` is optional on the wire. A record that carries
    /// the list keeps it through a decode and an encode, an empty one as an
    /// empty one; a record without the field stays without it, which reads
    /// "cannot say" and not "none".
    #[test]
    fn window_record_holders_wire() {
        let bare = json!({
            "window_id": "w-1a2b3c4d5e6f7081",
            "library_id": "lib-0f1e2d3c4b5a6978",
            "kind": "terminal",
            "title": "Terminal Window 1",
            "ordinal": 1,
            "prefix": "/api/terminal",
            "token": "tok_term",
            "persisted": true,
            "connected": true,
            "active_transfer": false,
        });
        let through = |wire: &serde_json::Value| {
            serde_json::to_value(serde_json::from_value::<WindowRecord>(wire.clone()).unwrap())
                .unwrap()
        };
        assert_eq!(
            through(&bare),
            bare,
            "a record without holders gained or lost a field"
        );
        assert_eq!(
            serde_json::from_value::<WindowRecord>(bare.clone())
                .unwrap()
                .holders,
            None,
            "a record without the field does not read as one whose sender cannot say"
        );
        for holders in [json!([]), json!(["desk-a", "tab-b"])] {
            let mut wire = bare.clone();
            wire["holders"] = holders;
            assert_eq!(
                through(&wire),
                wire,
                "a record's holders did not survive a decode and an encode"
            );
        }
        let mut none = bare.clone();
        none["holders"] = json!([]);
        assert_eq!(
            serde_json::from_value::<WindowRecord>(none)
                .unwrap()
                .holders,
            Some(Vec::new()),
            "an empty list does not read as no holder"
        );
    }

    #[test]
    fn window_set_wire() {
        let set = WindowSet {
            windows: vec![WindowRecord {
                window_id: "w-1a2b3c4d5e6f7081".into(),
                library_id: "local".into(),
                kind: WindowKind::Terminal,
                title: "Terminal Window 1".into(),
                ordinal: 1,
                label: String::new(),
                workspace_path: None,
                prefix: "/api/terminal".into(),
                token: "tok_term".into(),
                persisted: true,
                connected: true,
                holders: None,
                active_transfer: true,
                control: false,
                tmux: None,
                hidden: false,
                origin: WindowOrigin::Native,
                start_terminal: false,
                native_terminal: None,
            }],
            leaders: BTreeMap::new(),
            tmux_connections: Vec::new(),
        };
        let v = serde_json::to_value(&set).unwrap();
        assert_eq!(v["windows"][0]["window_id"], "w-1a2b3c4d5e6f7081");
        assert_eq!(v["windows"][0]["active_transfer"], true);
        // A non-control, visible window omits `control`, `tmux` AND `hidden`
        // from the wire.
        assert!(v["windows"][0].get("control").is_none());
        assert!(v["windows"][0].get("tmux").is_none());
        assert!(v["windows"][0].get("hidden").is_none());
        assert_eq!(v["windows"].as_array().unwrap().len(), 1);
        // An empty leaders map and an empty connection list are
        // skip-if-empty: absent on the wire.
        assert!(v.get("leaders").is_none());
        assert!(v.get("tmux_connections").is_none());
        assert_eq!(set, serde_json::from_value(v).unwrap());

        // A live connection rides the frame as one record.
        let mut with_connection = set.clone();
        with_connection.tmux_connections = vec![connection_record("term-a")];
        let v = serde_json::to_value(&with_connection).unwrap();
        assert_eq!(v["tmux_connections"][0]["connection"], "term-a");
        assert_eq!(v["tmux_connections"][0]["control_window"], "w-0");
        assert_eq!(with_connection, serde_json::from_value(v).unwrap());

        // A populated leaders map serializes as tenant `prefix` -> leader
        // `window_id`, keyed by the prefix a launcher reads off each record.
        let mut leaders = BTreeMap::new();
        leaders.insert(
            "/api/notes-1a2b3c".to_string(),
            "w-leaderwindow0001".to_string(),
        );
        let with_leaders = WindowSet {
            windows: vec![],
            leaders,
            tmux_connections: Vec::new(),
        };
        let v = serde_json::to_value(&with_leaders).unwrap();
        assert_eq!(v["leaders"]["/api/notes-1a2b3c"], "w-leaderwindow0001");
        assert_eq!(with_leaders, serde_json::from_value(v).unwrap());
    }

    #[test]
    fn control_record_via_to_record_is_terminal_first_and_control_flagged() {
        // A control row assembles through `to_record`: terminal kind, ordinal
        // 0, control flagged, and `hidden` on the wire.
        let row = PersistedWindow {
            window_id: "control-terminal-ds1".into(),
            kind: WindowKind::Terminal,
            title: "Control Terminal".into(),
            ordinal: 0,
            label: String::new(),
            workspace_path: None,
            control: true,
            tmux: None,
            library_id: Some("lib-0f1e2d3c4b5a6978".into()),
            hidden: true,
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        let rec = row.to_record(
            "lib-0f1e2d3c4b5a6978".into(),
            "/control-0".into(),
            "tok_ctl".into(),
            true,
            Vec::new(),
        );
        assert_eq!(rec.kind, WindowKind::Terminal);
        assert_eq!(rec.library_id, "lib-0f1e2d3c4b5a6978");
        assert_eq!(rec.ordinal, 0, "rendered first");
        assert!(rec.control);
        assert!(rec.hidden);
        assert!(!rec.persisted, "transient, desktop-driven lifecycle");
        // `control` AND `hidden` are on the wire when true.
        let v = serde_json::to_value(&rec).unwrap();
        assert_eq!(v["control"], true);
        assert_eq!(v["hidden"], true);
        assert_eq!(rec, serde_json::from_value(v).unwrap());
    }

    #[test]
    fn create_window_wire() {
        let term = CreateWindow {
            kind: WindowKind::Terminal,
            workspace_path: None,
            origin: WindowOrigin::Native,
            start_terminal: false,
            acting_window_id: None,
        };
        assert_eq!(
            serde_json::to_value(&term).unwrap(),
            json!({ "kind": "terminal" })
        );
        assert_eq!(
            term,
            serde_json::from_value(json!({ "kind": "terminal" })).unwrap()
        );

        let ws = CreateWindow {
            kind: WindowKind::Workspace,
            workspace_path: Some("/home/u/notes".into()),
            origin: WindowOrigin::Native,
            start_terminal: false,
            acting_window_id: None,
        };
        assert_eq!(
            serde_json::to_value(&ws).unwrap(),
            json!({ "kind": "workspace", "workspace_path": "/home/u/notes" })
        );
    }

    #[test]
    fn terminal_start_intent_round_trips_and_defaults_off() {
        let plain: CreateWindow = serde_json::from_value(json!({
            "kind": "workspace",
            "workspace_path": "/home/u/notes"
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&plain).unwrap().get("start_terminal"),
            None
        );

        let requested: CreateWindow = serde_json::from_value(json!({
            "kind": "workspace",
            "workspace_path": "/home/u/notes",
            "start_terminal": true
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&requested).unwrap()["start_terminal"],
            true
        );

        let (registry, dir) = registry();
        let row = registry.create_with_origin_and_start(
            WindowKind::Workspace,
            Some("/home/u/notes".into()),
            WindowOrigin::Browser,
            true,
        );
        let restored = WindowRegistry::open(dir.path().join("windows.json"))
            .snapshot()
            .into_iter()
            .find(|saved| saved.window_id == row.window_id)
            .expect("persisted window");
        assert_eq!(
            serde_json::to_value(&restored).unwrap()["start_terminal"],
            true
        );
        let record = restored.to_record(
            "local".into(),
            "/notes".into(),
            "token".into(),
            false,
            vec![],
        );
        assert_eq!(
            serde_json::to_value(record).unwrap()["start_terminal"],
            true
        );
    }

    #[test]
    fn initial_focus_is_set_at_mint_and_not_persisted() {
        let (registry, dir) = registry();
        let background = registry.create_with_origin_and_start_focus(
            WindowKind::Terminal,
            None,
            WindowOrigin::Native,
            false,
            false,
        );
        let focused = registry.create_with_origin_and_start_focus(
            WindowKind::Workspace,
            Some("/notes".into()),
            WindowOrigin::Native,
            false,
            true,
        );
        assert!(!registry.requests_initial_focus(&background.window_id));
        assert!(registry.requests_initial_focus(&focused.window_id));
        // A failed build only reads the choice; its retry still builds unfocused.
        assert!(!registry.requests_initial_focus(&background.window_id));
        registry.clear_initial_focus_suppression(&background.window_id);
        assert!(registry.requests_initial_focus(&background.window_id));

        let pending = registry.create_with_origin_and_start_focus(
            WindowKind::Terminal,
            None,
            WindowOrigin::Native,
            false,
            false,
        );
        registry.request_focus(&pending.window_id);
        assert!(registry.requests_initial_focus(&pending.window_id));

        let restored = WindowRegistry::open(dir.path().join("windows.json"));
        assert!(restored
            .snapshot()
            .iter()
            .any(|row| row.window_id == background.window_id));
        assert!(restored
            .snapshot()
            .iter()
            .any(|row| row.window_id == focused.window_id));
        assert!(restored.requests_initial_focus(&background.window_id));
        assert!(restored.requests_initial_focus(&focused.window_id));
    }

    #[test]
    fn window_origin_browser_wire() {
        // `native` is skip-if-default (absent on the wire); `browser` is explicit.
        assert_eq!(
            serde_json::to_value(WindowOrigin::Browser).unwrap(),
            json!("browser")
        );
        assert_eq!(
            serde_json::from_value::<WindowOrigin>(json!("native")).unwrap(),
            WindowOrigin::Native
        );

        // A browser mint carries the affinity; an absent origin reads as native
        // (so an existing client / row stays native).
        let browser = CreateWindow {
            kind: WindowKind::Workspace,
            workspace_path: Some("/n".into()),
            origin: WindowOrigin::Browser,
            start_terminal: false,
            acting_window_id: None,
        };
        assert_eq!(
            serde_json::to_value(&browser).unwrap(),
            json!({ "kind": "workspace", "workspace_path": "/n", "origin": "browser" })
        );
        let native: CreateWindow = serde_json::from_value(json!({ "kind": "terminal" })).unwrap();
        assert_eq!(native.origin, WindowOrigin::Native);

        // A browser row surfaces `origin` on the feed and round-trips; flipping it
        // back to native drops it off the wire.
        let mut rec = PersistedWindow {
            window_id: "w-b".into(),
            kind: WindowKind::Workspace,
            title: "n Window 1".into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: Some("/n".into()),
            control: false,
            tmux: None,
            library_id: None,
            hidden: false,
            origin: WindowOrigin::Browser,
            start_terminal: false,
            native_terminal: None,
        }
        .to_record(
            "local".into(),
            "/api/n-0".into(),
            "tok".into(),
            true,
            Vec::new(),
        );
        assert_eq!(rec.origin, WindowOrigin::Browser);
        let v = serde_json::to_value(&rec).unwrap();
        assert_eq!(v["origin"], "browser");
        assert_eq!(rec, serde_json::from_value(v).unwrap());
        rec.origin = WindowOrigin::Native;
        let v = serde_json::to_value(&rec).unwrap();
        assert!(
            v.get("origin").is_none(),
            "native origin is skip-if-default"
        );
    }

    #[test]
    fn persisted_window_pins_field_names() {
        let p = PersistedWindow {
            window_id: "w-deadbeefdeadbeef".into(),
            kind: WindowKind::Workspace,
            title: "n Window 1".into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: Some("/n".into()),
            control: false,
            tmux: None,
            library_id: None,
            hidden: false,
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(
            v,
            json!({
                "window_id": "w-deadbeefdeadbeef",
                "kind": "workspace",
                "title": "n Window 1",
                "ordinal": 1,
                "workspace_path": "/n",
            })
        );
        assert_eq!(p, serde_json::from_value(v).unwrap());
        let mut labeled = p.clone();
        labeled.label = "release checks".into();
        assert_eq!(
            serde_json::to_value(&labeled).unwrap()["label"],
            "release checks"
        );
        // A terminal row omits workspace_path AND the default control/library_id/hidden.
        let t = PersistedWindow {
            window_id: "w-0".into(),
            kind: WindowKind::Terminal,
            title: "Terminal Window 1".into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: None,
            control: false,
            tmux: None,
            library_id: None,
            hidden: false,
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        assert_eq!(
            serde_json::to_value(&t).unwrap(),
            json!({ "window_id": "w-0", "kind": "terminal", "title": "Terminal Window 1", "ordinal": 1 })
        );
        // A control row carries `control` + the foreign `library_id`; all of
        // control/library_id/hidden are skip-if-default so they appear ONLY when set.
        let c = PersistedWindow {
            window_id: "control-terminal-ds1".into(),
            kind: WindowKind::Terminal,
            title: "Control Terminal".into(),
            ordinal: 0,
            label: String::new(),
            workspace_path: None,
            control: true,
            tmux: None,
            library_id: Some("lib-f81913a8ca0a6ff6".into()),
            hidden: false,
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        let cv = serde_json::to_value(&c).unwrap();
        assert_eq!(
            cv,
            json!({
                "window_id": "control-terminal-ds1",
                "kind": "terminal",
                "title": "Control Terminal",
                "ordinal": 0,
                "control": true,
                "library_id": "lib-f81913a8ca0a6ff6",
            })
        );
        assert_eq!(c, serde_json::from_value(cv).unwrap());
        // A hidden durable row carries `hidden` on disk (skip-if-default ⇒ present
        // only when true).
        let h = PersistedWindow {
            window_id: "w-1".into(),
            kind: WindowKind::Terminal,
            title: "Terminal Window 2".into(),
            ordinal: 2,
            label: String::new(),
            workspace_path: None,
            control: false,
            tmux: None,
            library_id: None,
            hidden: true,
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        let hv = serde_json::to_value(&h).unwrap();
        assert_eq!(hv["hidden"], true);
        assert_eq!(h, serde_json::from_value(hv).unwrap());
    }

    // --- control window -----------------------------------------------------

    #[test]
    fn create_control_row_shape() {
        let (reg, _d) = registry();
        let c = reg.create_control("control-terminal-ds1".into(), "lib-remote".into());
        assert_eq!(c.window_id, "control-terminal-ds1"); // desktop-supplied label
        assert!(c.control);
        assert_eq!(c.kind, WindowKind::Terminal); // no Control kind
        assert_eq!(c.ordinal, 0);
        assert_eq!(c.title, "Control Terminal");
        assert_eq!(c.library_id.as_deref(), Some("lib-remote")); // foreign id
        assert!(c.workspace_path.is_none());
        // It is in the live snapshot.
        assert!(reg
            .snapshot()
            .iter()
            .any(|w| w.window_id == "control-terminal-ds1" && w.control));
        // Re-create under the same label replaces (never duplicates).
        reg.create_control("control-terminal-ds1".into(), "lib-remote".into());
        assert_eq!(
            reg.snapshot()
                .iter()
                .filter(|w| w.window_id == "control-terminal-ds1")
                .count(),
            1
        );
    }

    #[test]
    fn control_rows_are_in_memory_only() {
        let (reg, dir) = registry();
        let path = dir.path().join("windows.json");
        reg.create_control("control-terminal-ds1".into(), "lib-remote".into());
        // A durable create triggers a save WHILE the control row is present; the
        // save filters control rows, so disk holds only the durable row.
        let durable = reg.create(WindowKind::Terminal, None);
        let reloaded = WindowRegistry::open(path);
        let ids: Vec<String> = reloaded
            .snapshot()
            .into_iter()
            .map(|w| w.window_id)
            .collect();
        assert!(ids.contains(&durable.window_id), "durable row persists");
        assert!(
            !ids.iter().any(|id| id == "control-terminal-ds1"),
            "control row is never written to disk"
        );
    }

    #[test]
    fn throwaway_terminals_live_in_memory_only() {
        let (reg, dir) = registry();
        let path = dir.path().join("windows.json");
        let throwaway = reg.create_throwaway_terminal();
        assert!(reg.is_throwaway(&throwaway.window_id));
        assert_eq!(throwaway.kind, WindowKind::Terminal);
        assert!(!throwaway.control, "an ordinary standalone terminal row");
        assert!(
            reg.snapshot()
                .iter()
                .any(|w| w.window_id == throwaway.window_id),
            "the row is in the live window set"
        );
        // A durable create saves WHILE the throwaway row is present; the save
        // leaves it out.
        let durable = reg.create(WindowKind::Terminal, None);
        assert_eq!(
            durable.ordinal,
            throwaway.ordinal + 1,
            "the throwaway row takes its place in the window numbering"
        );
        let ids: Vec<String> = WindowRegistry::open(path.clone())
            .snapshot()
            .into_iter()
            .map(|w| w.window_id)
            .collect();
        assert!(ids.contains(&durable.window_id), "durable row persists");
        assert!(
            !ids.contains(&throwaway.window_id),
            "throwaway row is never written to disk"
        );
        // Removed, it stays left out of a save of an older snapshot.
        assert!(reg.remove(&throwaway.window_id));
        assert!(reg.is_throwaway(&throwaway.window_id));
    }

    #[test]
    fn tmux_windows_live_in_memory_only() {
        let (reg, dir) = registry();
        let path = dir.path().join("windows.json");
        let long = "n".repeat(MAX_WINDOW_LABEL_CHARS + 5);
        let tmux =
            reg.create_tmux_window(WindowKind::Workspace, Some("/w".into()), "term-1", &long);
        assert_eq!(
            tmux.tmux,
            Some(TmuxWindowMark {
                connection: "term-1".into(),
                control: false,
                user_label: false,
            })
        );
        assert!(!tmux.hidden, "minted shown: its tabs are parked for it");
        assert!(!tmux.control);
        assert_eq!(tmux.kind, WindowKind::Workspace);
        assert_eq!(tmux.workspace_path.as_deref(), Some("/w"));
        assert_eq!(tmux.origin, WindowOrigin::Native);
        assert_eq!(
            tmux.label.chars().count(),
            MAX_WINDOW_LABEL_CHARS,
            "the name is cut to the label bound"
        );
        assert!(
            reg.snapshot().iter().any(|w| w.window_id == tmux.window_id),
            "the set holds the row while the connection lives"
        );
        assert!(!path.exists(), "the mint writes nothing");
        // A durable create saves while the tmux row is present; the save
        // leaves the tmux row out.
        let durable = reg.create(WindowKind::Workspace, Some("/w".into()));
        assert_eq!(
            durable.ordinal,
            tmux.ordinal + 1,
            "the tmux row takes its place in the window numbering"
        );
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(stored.contains(&durable.window_id));
        assert!(
            !stored.contains(&tmux.window_id),
            "a tmux window is never written to disk, so a crash strands none"
        );
        let ids: Vec<String> = WindowRegistry::open(path)
            .snapshot()
            .into_iter()
            .map(|w| w.window_id)
            .collect();
        assert_eq!(ids, vec![durable.window_id.clone()]);
        assert!(reg.remove(&tmux.window_id));
        assert!(reg.snapshot().iter().all(|w| w.window_id != tmux.window_id));
    }

    #[test]
    fn tmux_mark_is_an_object_on_the_wire_and_omitted_on_a_plain_row() {
        let (reg, _dir) = registry();
        let row = reg.create_tmux_window(WindowKind::Terminal, None, "term-9", "shell");
        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(
            json["tmux"],
            json!({"connection": "term-9", "control": false})
        );
        assert_eq!(json["label"], json!("shell"));
        let plain = serde_json::to_value(reg.create(WindowKind::Terminal, None)).unwrap();
        assert!(
            plain.get("tmux").is_none(),
            "a plain row carries no mark, as a row an older build wrote"
        );
        let read: PersistedWindow = serde_json::from_value(plain).unwrap();
        assert!(read.tmux.is_none());
    }

    #[test]
    fn a_tmux_control_window_is_minted_hidden_and_released_to_a_plain_terminal_window() {
        let (reg, dir) = registry();
        let path = dir.path().join("windows.json");
        let control = reg.create_tmux_control_window(
            WindowKind::Terminal,
            None,
            "term-3",
            "tmux -CC on this machine",
        );
        assert!(control.control);
        assert!(control.hidden, "minted hidden: the card's control row");
        assert_eq!(control.title, "tmux -CC on this machine");
        assert_eq!(control.ordinal, 1, "numbered like a plain window");
        assert_eq!(
            serde_json::to_value(&control).unwrap()["tmux"],
            json!({"connection": "term-3", "control": true})
        );
        let record = control.to_record("local".into(), "/t".into(), "tok".into(), false, vec![]);
        assert!(
            !record.persisted,
            "not saved while it is the control window"
        );
        assert!(!path.exists(), "the mint writes nothing");
        // A tmux window of the same connection numbers after it.
        let window = reg.create_tmux_window(WindowKind::Terminal, None, "term-3", "shell");
        assert_eq!(window.ordinal, 2);
        // Releasing a tmux window, or an unknown id, does nothing.
        assert!(reg.release_tmux_control(&window.window_id).is_none());
        assert!(reg.release_tmux_control("w-missing").is_none());
        // The release: a plain terminal window of its ordinal, saved.
        let released = reg
            .release_tmux_control(&control.window_id)
            .expect("the control window is released");
        assert!(!released.control);
        assert!(released.tmux.is_none());
        assert_eq!(released.title, "Terminal Window 1");
        assert!(
            !released.hidden,
            "the released window is shown, so the shell that drew again is in front"
        );
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(
            stored.contains(&control.window_id),
            "a released control window is a durable row: {stored}"
        );
        assert!(!stored.contains(&window.window_id));
        assert!(
            reg.release_tmux_control(&control.window_id).is_none(),
            "released once"
        );
        // The same terminal runs `tmux -CC` again: the row is the control
        // window once more, in place, and leaves the store.
        assert!(reg.mark_tmux_control(&control.window_id, "term-3", "tmux -CC from ssh box"));
        assert!(!reg.mark_tmux_control("w-missing", "term-3", "x"));
        let marked = reg
            .snapshot()
            .into_iter()
            .find(|w| w.window_id == control.window_id)
            .unwrap();
        assert!(marked.control);
        assert_eq!(marked.title, "tmux -CC from ssh box");
        assert_eq!(
            marked.tmux,
            Some(TmuxWindowMark {
                connection: "term-3".into(),
                control: true,
                user_label: false,
            })
        );
        assert_eq!(marked.ordinal, 1, "the ordinal is kept across the marks");
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(!stored.contains(&control.window_id), "{stored}");
    }

    /// A tmux window's row is labelled by tmux until the user labels it in
    /// Computers. The user's label then stands against every name tmux gives
    /// the window, and clearing it hands the row back to tmux at once.
    #[test]
    fn a_users_label_on_a_tmux_window_row_stands_until_it_is_cleared() {
        let (reg, _dir) = registry();
        let row = reg.create_tmux_window(WindowKind::Terminal, None, "term-a", "bash");
        let id = row.window_id.as_str();
        // The connection's record of the window, as each status brings it.
        let record = |name: &str| {
            let mut record = connection_record("term-a");
            record.windows[0].name = name.into();
            record.windows[0].chan_window = Some(id.to_owned());
            record
        };
        let rename = |name: &str| {
            let told = reg.relabel_tmux_window(id, name);
            reg.set_tmux_connection(record(name));
            told
        };
        reg.set_tmux_connection(record("bash"));
        // With no label of the user's, the row follows tmux.
        assert_eq!(rename("top"), Some("top".into()));
        assert_eq!(reg.label(id).as_deref(), Some("top"));
        // The user labels the window: the row shows the label, and its page
        // is to be told.
        assert_eq!(
            reg.set_label_shown(id, "deploy".into()),
            (true, Some("deploy".into()))
        );
        // tmux renames the window, as it does at each switch between panes:
        // the label stands and there is nothing to tell the page.
        for name in ["bash", "top", "vim"] {
            assert_eq!(rename(name), None, "tmux renamed the window {name}");
            assert_eq!(reg.label(id).as_deref(), Some("deploy"));
        }
        // The same label again is a match that changes and tells nothing.
        assert_eq!(reg.set_label_shown(id, "deploy".into()), (true, None));
        // Cleared, the row shows the name tmux has for the window by then,
        // and follows tmux from there.
        assert_eq!(
            reg.set_label_shown(id, String::new()),
            (true, Some("vim".into()))
        );
        assert_eq!(rename("zsh"), Some("zsh".into()));
        // A label that reads as tmux's name is still the user's.
        assert_eq!(reg.set_label_shown(id, "zsh".into()), (true, None));
        assert_eq!(rename("htop"), None);
        assert_eq!(reg.label(id).as_deref(), Some("zsh"));
        // A window tmux has no name for reads as its id once cleared.
        reg.set_tmux_connection(record(""));
        assert_eq!(
            reg.set_label_shown(id, String::new()),
            (true, Some("tmux @1".into()))
        );
        // The tmux name is cut to the label bound, as at the mint.
        assert!(reg.set_label(id, "mine".into()));
        reg.set_tmux_connection(record(&"n".repeat(MAX_WINDOW_LABEL_CHARS + 9)));
        assert_eq!(
            reg.set_label_shown(id, String::new()),
            (true, Some("n".repeat(MAX_WINDOW_LABEL_CHARS)))
        );
        // A window no connection lists has no name to return to.
        assert!(reg.set_label(id, "mine".into()));
        assert!(reg.remove_tmux_connection("term-a"));
        assert_eq!(
            reg.set_label_shown(id, String::new()),
            (true, Some(String::new()))
        );
        // A plain window's caption is the text given, the empty one too, and
        // a row that is not there matches nothing.
        let plain = reg.create(WindowKind::Terminal, None);
        assert_eq!(
            reg.set_label_shown(&plain.window_id, "notes".into()),
            (true, Some("notes".into()))
        );
        assert_eq!(
            reg.set_label_shown(&plain.window_id, String::new()),
            (true, Some(String::new()))
        );
        assert_eq!(reg.set_label_shown("nope", "x".into()), (false, None));
    }

    fn connection_record(connection: &str) -> TmuxConnectionRecord {
        TmuxConnectionRecord {
            connection: connection.into(),
            library_id: "local".into(),
            origin: TmuxOrigin {
                program: "ssh".into(),
                command: Some("ssh geekom".into()),
                local: false,
            },
            version: "3.8".into(),
            session: Some(TmuxSessionStatus {
                id: "$0".into(),
                name: "main".into(),
            }),
            windows: vec![TmuxWindowStatus {
                id: "@1".into(),
                name: "shell".into(),
                panes: 2,
                open: true,
                chan_window: Some("w-1".into()),
            }],
            window_cap: 8,
            errors: vec!["no such window".into()],
            control_window: "w-0".into(),
        }
    }

    #[test]
    fn tmux_connection_records_are_kept_by_id_and_pin_their_wire() {
        let (reg, _dir) = registry();
        assert!(reg.tmux_connections().is_empty());
        reg.set_tmux_connection(connection_record("term-b"));
        reg.set_tmux_connection(connection_record("term-a"));
        let mut replaced = connection_record("term-b");
        replaced.windows.clear();
        reg.set_tmux_connection(replaced.clone());
        let listed = reg.tmux_connections();
        assert_eq!(
            listed
                .iter()
                .map(|r| r.connection.as_str())
                .collect::<Vec<_>>(),
            vec!["term-a", "term-b"],
            "in id order, one record per connection"
        );
        assert_eq!(listed[1], replaced, "a later record replaces the earlier");
        assert!(reg.remove_tmux_connection("term-b"));
        assert!(!reg.remove_tmux_connection("term-b"));
        assert_eq!(reg.tmux_connections().len(), 1);
        let wire = serde_json::to_value(connection_record("term-a")).unwrap();
        assert_eq!(
            wire,
            json!({
                "connection": "term-a",
                "library_id": "local",
                "origin": {"program": "ssh", "command": "ssh geekom", "local": false},
                "version": "3.8",
                "session": {"id": "$0", "name": "main"},
                "windows": [{"id": "@1", "name": "shell", "panes": 2, "open": true, "chan_window": "w-1"}],
                "window_cap": 8,
                "errors": ["no such window"],
                "control_window": "w-0",
            })
        );
        let read: TmuxConnectionRecord = serde_json::from_value(wire).unwrap();
        assert_eq!(read, connection_record("term-a"));
    }

    #[tokio::test]
    async fn a_connection_record_fires_the_change_notification() {
        let (reg, _dir) = registry();
        let notify = reg.change_notify();
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        reg.set_tmux_connection(connection_record("term-a"));
        tokio::time::timeout(std::time::Duration::from_secs(5), notified)
            .await
            .expect("the record notifies the window feed");
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        assert!(reg.remove_tmux_connection("term-a"));
        tokio::time::timeout(std::time::Duration::from_secs(5), notified)
            .await
            .expect("the removal notifies the window feed");
    }

    #[tokio::test]
    async fn a_tmux_mint_fires_the_change_notification() {
        let (reg, _dir) = registry();
        let notify = reg.change_notify();
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        reg.create_tmux_window(WindowKind::Terminal, None, "term-1", "shell");
        tokio::time::timeout(std::time::Duration::from_secs(5), notified)
            .await
            .expect("the mint notifies the window feed");
    }

    #[tokio::test]
    async fn a_throwaway_mint_leaves_the_change_notification_to_its_caller() {
        let (reg, _dir) = registry();
        let notify = reg.change_notify();
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        reg.create_throwaway_terminal();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), notified.as_mut())
                .await
                .is_err(),
            "the mint itself is silent"
        );
        notify.notify_waiters();
        tokio::time::timeout(std::time::Duration::from_millis(50), notified)
            .await
            .expect("the caller's notify reaches a waiter registered before the mint");
    }

    // --- visibility ---------------------------------------------------------

    #[test]
    fn set_hidden_toggles_and_matches() {
        let (reg, _d) = registry();
        let w = reg.create(WindowKind::Terminal, None);
        let hidden_of = |reg: &WindowRegistry, id: &str| {
            reg.snapshot()
                .into_iter()
                .find(|x| x.window_id == id)
                .map(|x| x.hidden)
        };
        // Unknown id ⇒ no match.
        assert_eq!(reg.set_hidden("nope", true), None);
        // Bury: matches, and the snapshot reflects it.
        assert_eq!(reg.set_hidden(&w.window_id, true), Some(true));
        assert_eq!(hidden_of(&reg, &w.window_id), Some(true));
        // Idempotent: setting the value it already holds still MATCHES (route 204,
        // not 404).
        assert_eq!(reg.set_hidden(&w.window_id, true), Some(false));
        // Unbury.
        assert_eq!(reg.set_hidden(&w.window_id, false), Some(true));
        assert_eq!(hidden_of(&reg, &w.window_id), Some(false));
    }

    #[test]
    fn showing_a_background_mint_clears_initial_focus_suppression() {
        let (reg, _dir) = registry();
        let reg = Arc::new(reg);
        let window = reg.create_with_origin_and_start_focus(
            WindowKind::Terminal,
            None,
            WindowOrigin::Browser,
            false,
            false,
        );
        assert!(!reg.requests_initial_focus(&window.window_id));
        assert_eq!(reg.set_hidden("missing", false), None);
        assert!(!reg.requests_initial_focus(&window.window_id));
        assert_eq!(reg.set_hidden(&window.window_id, true), Some(true));
        assert!(!reg.requests_initial_focus(&window.window_id));
        let before_save = Arc::clone(&reg);
        let shown_id = window.window_id.clone();
        *reg.pre_save_hook.lock().unwrap() = Some(Box::new(move || {
            assert!(before_save.requests_initial_focus(&shown_id));
        }));
        assert_eq!(reg.set_hidden(&window.window_id, false), Some(true));
        assert!(reg.requests_initial_focus(&window.window_id));

        let visible = reg.create_with_origin_and_start_focus(
            WindowKind::Terminal,
            None,
            WindowOrigin::Browser,
            false,
            false,
        );
        assert!(!reg.requests_initial_focus(&visible.window_id));
        assert_eq!(reg.set_hidden(&visible.window_id, false), Some(false));
        assert!(reg.requests_initial_focus(&visible.window_id));
    }

    /// A durable window's hidden state survives a reload (server is the source of
    /// truth).
    #[test]
    fn hidden_persists_across_reload() {
        let (reg, dir) = registry();
        let path = dir.path().join("windows.json");
        let w = reg.create(WindowKind::Terminal, None);
        assert_eq!(reg.set_hidden(&w.window_id, true), Some(true));
        let reloaded = WindowRegistry::open(path);
        assert_eq!(
            reloaded
                .snapshot()
                .into_iter()
                .find(|x| x.window_id == w.window_id)
                .map(|x| x.hidden),
            Some(true),
            "hidden persisted to disk"
        );
    }

    #[test]
    fn terminal_label_persists_across_reload_and_can_be_cleared() {
        let (reg, dir) = registry();
        let path = dir.path().join("windows.json");
        let window = reg.create(WindowKind::Terminal, None);
        assert!(!reg.set_label("nope", "ignored".into()));
        assert!(reg.set_label(&window.window_id, "release checks".into()));
        let reloaded = WindowRegistry::open(path.clone());
        assert_eq!(
            reloaded
                .snapshot()
                .into_iter()
                .find(|row| row.window_id == window.window_id)
                .map(|row| row.label),
            Some("release checks".into())
        );
        assert!(reloaded.set_label(&window.window_id, String::new()));
        let cleared = WindowRegistry::open(path);
        assert_eq!(
            cleared
                .snapshot()
                .into_iter()
                .find(|row| row.window_id == window.window_id)
                .map(|row| row.label),
            Some(String::new())
        );
    }

    // --- mint / ordinal / title --------------------------------------------

    #[test]
    fn mint_is_w_prefixed_hex_and_unique() {
        let (reg, _d) = registry();
        let mut ids = HashSet::new();
        for _ in 0..50 {
            let w = reg.create(WindowKind::Terminal, None);
            assert!(w.window_id.starts_with("w-"), "id: {}", w.window_id);
            assert_eq!(w.window_id.len(), 18, "w- + 16 hex chars");
            assert!(
                w.window_id[2..].chars().all(|c| c.is_ascii_hexdigit()),
                "id tail must be hex: {}",
                w.window_id
            );
            assert!(ids.insert(w.window_id), "minted a duplicate id");
        }
    }

    #[test]
    fn terminal_ordinal_is_lowest_free_and_workspace_families_are_independent() {
        let (reg, _d) = registry();
        // Terminals number independently: 1, 2, 3.
        let t1 = reg.create(WindowKind::Terminal, None);
        let t2 = reg.create(WindowKind::Terminal, None);
        let t3 = reg.create(WindowKind::Terminal, None);
        assert_eq!((t1.ordinal, t2.ordinal, t3.ordinal), (1, 2, 3));

        // A workspace numbers from 1 again (separate family); a different
        // workspace path is also its own family.
        let wa = reg.create(WindowKind::Workspace, Some("/a".into()));
        let wb = reg.create(WindowKind::Workspace, Some("/b".into()));
        assert_eq!((wa.ordinal, wb.ordinal), (1, 1));
        let wa2 = reg.create(WindowKind::Workspace, Some("/a".into()));
        assert_eq!(wa2.ordinal, 2);

        // Removing terminal #2 frees the slot; the next terminal reuses 2.
        assert!(reg.remove(&t2.window_id));
        let t = reg.create(WindowKind::Terminal, None);
        assert_eq!(t.ordinal, 2, "lowest-free is reused, not monotonic");
    }

    #[test]
    fn a_minted_window_is_titled_without_a_machine() {
        let (reg, _d) = registry();
        let t = reg.create(WindowKind::Terminal, None);
        assert_eq!(t.title, "Terminal Window 1");
        let w = reg.create(WindowKind::Workspace, Some("/home/u/src/chan".into()));
        assert_eq!(w.title, "chan Window 1");
        let throwaway = reg.create_throwaway_terminal();
        assert_eq!(throwaway.title, "Terminal Window 2");
    }

    #[test]
    fn a_window_title_names_the_workspace_folder_and_no_machine() {
        assert_eq!(
            window_title(WindowKind::Workspace, 1, Some("/home/u/src/chan")),
            "chan Window 1"
        );
        // Wherever on disk the root lives, and with a trailing slash.
        assert_eq!(
            window_title(WindowKind::Workspace, 2, Some("/tmp/scratch/")),
            "scratch Window 2"
        );
        // A root with no last component to name, and a row with no root.
        assert_eq!(
            window_title(WindowKind::Workspace, 3, Some("/")),
            "Window 3"
        );
        assert_eq!(window_title(WindowKind::Workspace, 1, None), "Window 1");
        assert_eq!(
            window_title(WindowKind::Terminal, 2, None),
            "Terminal Window 2"
        );
        for title in [
            window_title(WindowKind::Workspace, 1, Some("/home/u/src/chan")),
            window_title(WindowKind::Terminal, 1, None),
        ] {
            assert!(!title.contains('/'), "no path: {title}");
            assert!(title.is_ascii(), "no glyph: {title}");
        }
    }

    #[test]
    fn a_title_on_a_machine_ends_with_the_window_title() {
        let cases = [
            (
                WindowKind::Workspace,
                1,
                Some("/home/u/src/chan"),
                "geekom / chan Window 1",
            ),
            (WindowKind::Terminal, 2, None, "geekom Terminal Window 2"),
            (WindowKind::Workspace, 4, None, "geekom Window 4"),
        ];
        for (kind, ordinal, path, expected) in cases {
            let on_machine = window_title_on_machine("geekom", kind, ordinal, path);
            assert_eq!(on_machine, expected);
            assert!(on_machine.ends_with(&window_title(kind, ordinal, path)));
        }
    }

    /// A store another build wrote holds titles in another form: each row
    /// loads with the title its fields compose, and the next save writes that.
    #[test]
    fn a_stored_title_in_another_form_loads_recomposed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("windows.json");
        let rows = json!([
            {
                "window_id": "w-term",
                "kind": "terminal",
                "title": "\u{2302} Terminal Window 1",
                "ordinal": 1,
            },
            {
                "window_id": "w-notes",
                "kind": "workspace",
                "title": "\u{1F5A5}\u{FE0E} /opt/notes Window 3",
                "ordinal": 3,
                "workspace_path": "/opt/notes",
                "label": "release checks",
            },
        ]);
        std::fs::write(&path, serde_json::to_vec(&rows).expect("encode")).expect("write store");
        let reg = WindowRegistry::open(path.clone());
        let titles: Vec<(String, String, String)> = reg
            .snapshot()
            .into_iter()
            .map(|w| (w.window_id, w.title, w.label))
            .collect();
        assert_eq!(
            titles,
            vec![
                ("w-term".into(), "Terminal Window 1".into(), String::new()),
                (
                    "w-notes".into(),
                    "notes Window 3".into(),
                    "release checks".into()
                ),
            ],
            "the title is composed again and the caption kept apart"
        );
        reg.create(WindowKind::Terminal, None);
        let stored = std::fs::read_to_string(&path).expect("read store");
        assert!(!stored.contains("/opt/notes Window"), "{stored}");
        assert!(!stored.contains('\u{2302}'), "{stored}");
        assert!(stored.contains("\"notes Window 3\""), "{stored}");
        assert!(stored.contains("\"Terminal Window 1\""), "{stored}");
    }

    /// No save writes a control or tmux-marked row, but a store this build
    /// did not write may hold one: it keeps the title it carries, which no
    /// naming field composes, rather than `Terminal Window 0`.
    #[test]
    fn a_stored_control_or_tmux_row_keeps_its_title() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("windows.json");
        let rows = json!([
            {
                "window_id": "control-terminal-ds1",
                "kind": "terminal",
                "title": "Control Terminal",
                "ordinal": 0,
                "control": true,
                "library_id": "lib-f81913a8ca0a6ff6",
            },
            {
                "window_id": "w-tmux",
                "kind": "terminal",
                "title": "tmux -CC on this machine",
                "ordinal": 1,
                "tmux": { "connection": "term-1", "control": true },
            },
            {
                "window_id": "w-plain",
                "kind": "terminal",
                "title": "\u{2302} Terminal Window 2",
                "ordinal": 2,
            },
        ]);
        std::fs::write(&path, serde_json::to_vec(&rows).expect("encode")).expect("write store");
        let reg = WindowRegistry::open(path);
        let title = |id: &str| {
            reg.snapshot()
                .into_iter()
                .find(|w| w.window_id == id)
                .map(|w| w.title)
                .expect("the row loads")
        };
        assert_eq!(title("control-terminal-ds1"), "Control Terminal");
        assert_eq!(title("w-tmux"), "tmux -CC on this machine");
        assert_eq!(title("w-plain"), "Terminal Window 2");
    }

    // --- persistence / assembly --------------------------------------------

    #[test]
    fn persist_round_trips_across_reopen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("windows.json");
        let ids: Vec<String> = {
            let reg = WindowRegistry::open(path.clone());
            let a = reg.create(WindowKind::Terminal, None);
            let b = reg.create(WindowKind::Workspace, Some("/n".into()));
            vec![a.window_id, b.window_id]
        };
        // A fresh registry over the same store sees the same windows.
        let reopened = WindowRegistry::open(path.clone());
        let snap = reopened.snapshot();
        assert_eq!(snap.len(), 2);
        for id in &ids {
            assert!(snap.iter().any(|w| &w.window_id == id), "missing {id}");
        }
        // 0600 + no leftover tmp.
        assert!(!path.with_extension("json.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "store must be 0600");
        }
    }

    #[test]
    fn first_open_marker_round_trips_and_is_co_located() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("windows.json");
        {
            let reg = WindowRegistry::open(store.clone());
            // Fresh registry: empty + unmarked.
            assert!(reg.is_empty());
            assert!(!reg.first_open_done());
            reg.mark_first_open_done();
            assert!(reg.first_open_done());
            // Idempotent: a second mark is a no-op.
            reg.mark_first_open_done();
            assert!(reg.first_open_done());
        }
        // The marker survives a reopen and lives in the sibling state file
        // co-located with the window store.
        let state_file = dir.path().join("windows-state.json");
        assert!(
            state_file.exists(),
            "marker persists to a sibling state file"
        );
        let reopened = WindowRegistry::open(store);
        assert!(reopened.first_open_done(), "marker survives reopen");
    }

    // --- rows this build cannot read -----------------------------------------

    /// Write a store holding one row every build reads beside one row whose
    /// `kind` tag no build knows, and return the path with both rows as written.
    fn store_with_an_unknown_kind(dir: &Path) -> (PathBuf, serde_json::Value, serde_json::Value) {
        let path = dir.join("windows.json");
        let readable = json!({
            "window_id": "w-readable",
            "kind": "terminal",
            "title": "Terminal Window 1",
            "ordinal": 1,
        });
        let unknown = json!({
            "window_id": "w-unknown",
            "kind": "panel",
            "title": "Panel Window 1",
            "ordinal": 1,
        });
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&json!([readable, unknown])).expect("encode"),
        )
        .expect("write store");
        (path, readable, unknown)
    }

    /// The store is read row by row, so a row whose `kind` this build does not
    /// know costs that row alone: the readable row beside it is in the window
    /// set, and the loss is logged once with the store path and the row's id.
    #[test]
    fn an_unreadable_row_costs_only_that_row() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, _readable, _unknown) = store_with_an_unknown_kind(dir.path());

        let (reg, logs) = capture_logs(|| WindowRegistry::open(path.clone()));
        let ids: Vec<String> = reg.snapshot().into_iter().map(|w| w.window_id).collect();
        assert_eq!(
            ids,
            vec!["w-readable".to_string()],
            "the readable row survives its neighbour"
        );
        assert!(!reg.is_empty());
        assert_eq!(logs.len(), 1, "one warning per unreadable row: {logs:?}");
        let line = &logs[0];
        assert!(line.starts_with("WARN"), "logged at warn: {line}");
        assert!(
            line.contains(&format!("store={}", path.display())),
            "names the store: {line}"
        );
        assert!(
            line.contains("row=window_id w-unknown"),
            "names the row: {line}"
        );
        assert!(line.contains("panel"), "carries the parse error: {line}");
    }

    #[test]
    fn managed_window_requires_confirmed_absence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, readable, _) = store_with_an_unknown_kind(dir.path());
        let reg = WindowRegistry::open(path.clone());
        assert!(reg.managed_window("w-readable").unwrap().is_some());
        assert!(reg.managed_window("w-unknown").is_err());
        assert!(reg.managed_window("w-missing").unwrap().is_none());

        std::fs::write(&path, serde_json::to_vec(&json!([readable, 7])).unwrap()).unwrap();
        let reg = WindowRegistry::open(path.clone());
        assert!(reg.managed_window("w-readable").unwrap().is_some());
        assert!(reg.managed_window("w-missing").is_err());

        std::fs::write(&path, b"not JSON").unwrap();
        assert!(WindowRegistry::open(path)
            .managed_window("w-missing")
            .is_err());
        assert!(WindowRegistry::open(dir.path().to_path_buf())
            .managed_window("w-missing")
            .is_err());
        assert!(WindowRegistry::open(dir.path().join("absent.json"))
            .managed_window("w-missing")
            .unwrap()
            .is_none());
    }

    #[test]
    fn managed_window_refuses_a_poisoned_registry_lock() {
        let (reg, _dir) = registry();
        let row = reg.create(WindowKind::Terminal, None);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = reg.windows.lock().unwrap();
            panic!("poison registry");
        }));
        assert!(reg.managed_window(&row.window_id).is_err());
        assert!(reg.managed_window("w-missing").is_err());
    }

    /// The other closed tag, `origin`, and a row that is not even an object
    /// are each costed alone; the log names a row by its id when the raw value
    /// carries one, else by its index in the array.
    #[test]
    fn an_unreadable_row_is_named_by_id_or_by_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("windows.json");
        let rows = json!([
            {
                "window_id": "w-readable",
                "kind": "terminal",
                "title": "Terminal Window 1",
                "ordinal": 1,
            },
            {
                "window_id": "w-tablet",
                "kind": "terminal",
                "title": "Terminal Window 2",
                "ordinal": 2,
                "origin": "tablet",
            },
            7,
        ]);
        std::fs::write(&path, serde_json::to_vec(&rows).expect("encode")).expect("write store");

        let (reg, logs) = capture_logs(|| WindowRegistry::open(path.clone()));
        let ids: Vec<String> = reg.snapshot().into_iter().map(|w| w.window_id).collect();
        assert_eq!(ids, vec!["w-readable".to_string()]);
        assert_eq!(logs.len(), 2, "one warning per unreadable row: {logs:?}");
        assert!(
            logs[0].contains("row=window_id w-tablet"),
            "named by id: {}",
            logs[0]
        );
        assert!(
            logs[0].contains("tablet"),
            "carries the parse error: {}",
            logs[0]
        );
        assert!(
            logs[1].contains("row=index 2"),
            "named by index: {}",
            logs[1]
        );
    }

    /// A store that is not a JSON array holds no row this build can keep: the
    /// registry starts empty and says so.
    #[test]
    fn a_store_that_is_not_an_array_starts_empty_with_a_warning() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("windows.json");
        std::fs::write(&path, b"{\"windows\": []}").expect("write store");

        let (reg, logs) = capture_logs(|| WindowRegistry::open(path.clone()));
        assert!(reg.is_empty());
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert!(logs[0].starts_with("WARN"), "{}", logs[0]);
        assert!(
            logs[0].contains(&format!("store={}", path.display())),
            "names the store: {}",
            logs[0]
        );
        assert!(logs[0].contains("unreadable window store"), "{}", logs[0]);
    }

    /// A store that cannot be read at all (a directory in its place) starts the
    /// registry empty and says so. An absent store stays silent: that is every
    /// library's first run.
    #[test]
    fn a_store_that_cannot_be_read_starts_empty_with_a_warning() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("windows.json");
        std::fs::create_dir(&path).expect("a directory in the store's place");

        let (reg, logs) = capture_logs(|| WindowRegistry::open(path.clone()));
        assert!(reg.is_empty());
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert!(logs[0].starts_with("WARN"), "{}", logs[0]);
        assert!(
            logs[0].contains(&format!("store={}", path.display())),
            "names the store: {}",
            logs[0]
        );
        assert!(logs[0].contains("unreadable store"), "{}", logs[0]);

        let (_reg, logs) = capture_logs(|| WindowRegistry::open(dir.path().join("absent.json")));
        assert!(
            logs.is_empty(),
            "an absent store is the first run: {logs:?}"
        );
    }

    /// A first-open state file that does not parse falls back to the default
    /// state and says so.
    #[test]
    fn an_unreadable_state_file_falls_back_to_the_default_with_a_warning() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("windows.json");
        let state = dir.path().join("windows-state.json");
        std::fs::write(&state, b"[1, 2]").expect("write state");

        let (reg, logs) = capture_logs(|| WindowRegistry::open(store));
        assert!(!reg.first_open_done());
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert!(logs[0].starts_with("WARN"), "{}", logs[0]);
        assert!(
            logs[0].contains(&format!("store={}", state.display())),
            "names the state file: {}",
            logs[0]
        );
        assert!(logs[0].contains("unreadable library state"), "{}", logs[0]);
    }

    /// A row this build cannot read is written back by every save, so the
    /// build that wrote it finds it on its next open, while this build's
    /// listing never carries it.
    #[test]
    fn a_save_writes_an_unreadable_row_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, readable, unknown) = store_with_an_unknown_kind(dir.path());
        let rows_on_disk = |path: &Path| -> Vec<serde_json::Value> {
            serde_json::from_slice(&std::fs::read(path).expect("store")).expect("rows")
        };

        let reg = WindowRegistry::open(path.clone());
        let minted = reg.create(WindowKind::Terminal, None);
        assert_eq!(
            rows_on_disk(&path),
            vec![
                readable,
                serde_json::to_value(&minted).expect("row"),
                unknown.clone()
            ],
            "a mint writes the unreadable row back beside the rows it can read"
        );
        assert!(reg.remove("w-readable"));
        assert_eq!(
            rows_on_disk(&path),
            vec![serde_json::to_value(&minted).expect("row"), unknown],
            "a removal keeps the unreadable row too"
        );

        let reopened = WindowRegistry::open(path);
        let ids: Vec<String> = reopened
            .snapshot()
            .into_iter()
            .map(|w| w.window_id)
            .collect();
        assert_eq!(
            ids,
            vec![minted.window_id],
            "the listing never carries the unreadable row"
        );
    }

    /// The mint never re-uses the id of a row this build cannot read, so a
    /// build that can read it never finds two rows under one id.
    #[test]
    fn the_mint_treats_an_unreadable_rows_id_as_taken() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, _readable, _unknown) = store_with_an_unknown_kind(dir.path());
        let reg = WindowRegistry::open(path);
        let windows = reg.lock();
        let mut candidates = ["w-unknown", "w-fresh"].into_iter();
        let id = mint_id_from(&windows, &reg.unreadable, || {
            candidates.next().expect("a candidate").to_string()
        });
        assert_eq!(id, "w-fresh", "the mint passes over an unreadable row's id");
    }

    #[test]
    fn snapshot_orders_terminals_before_workspaces() {
        let (reg, _d) = registry();
        reg.create(WindowKind::Workspace, Some("/z".into()));
        reg.create(WindowKind::Terminal, None);
        reg.create(WindowKind::Workspace, Some("/a".into()));
        let kinds: Vec<WindowKind> = reg.snapshot().iter().map(|w| w.kind).collect();
        assert_eq!(
            kinds,
            vec![
                WindowKind::Terminal,
                WindowKind::Workspace,
                WindowKind::Workspace
            ]
        );
        // Workspaces ordered by path (/a before /z).
        let paths: Vec<Option<String>> = reg
            .snapshot()
            .into_iter()
            .filter(|w| w.kind == WindowKind::Workspace)
            .map(|w| w.workspace_path)
            .collect();
        assert_eq!(paths, vec![Some("/a".into()), Some("/z".into())]);
    }

    #[test]
    fn workspace_minted_after_restore_sorts_last_even_with_an_ordinal_gap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("windows.json");
        let (first_id, third_id) = {
            let registry = WindowRegistry::open(store.clone());
            let first = registry.create(WindowKind::Workspace, Some("/notes".into()));
            let removed = registry.create(WindowKind::Workspace, Some("/notes".into()));
            let third = registry.create(WindowKind::Workspace, Some("/notes".into()));
            assert!(registry.remove(&removed.window_id));
            (first.window_id, third.window_id)
        };

        let restored = WindowRegistry::open(store);
        let requested = restored.create(WindowKind::Workspace, Some("/notes".into()));
        let rows: Vec<_> = restored
            .snapshot()
            .into_iter()
            .filter(|row| row.workspace_path.as_deref() == Some("/notes"))
            .collect();

        assert_eq!(
            rows.iter().map(|row| row.ordinal).collect::<Vec<_>>(),
            vec![1, 3, 4],
        );
        assert_eq!(
            rows.iter()
                .map(|row| row.window_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                first_id.as_str(),
                third_id.as_str(),
                requested.window_id.as_str()
            ],
        );
    }

    #[test]
    fn to_record_assembles_live_state() {
        let p = PersistedWindow {
            window_id: "w-abc".into(),
            kind: WindowKind::Workspace,
            title: "n Window 1".into(),
            ordinal: 1,
            label: "release checks".into(),
            workspace_path: Some("/n".into()),
            control: false,
            tmux: None,
            library_id: None,
            hidden: false,
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        let rec = p.to_record(
            "local".into(),
            "/api/n-0".into(),
            String::new(),
            false,
            Vec::new(),
        );
        assert_eq!(rec.window_id, "w-abc");
        assert_eq!(rec.library_id, "local");
        assert_eq!(rec.prefix, "/api/n-0");
        assert_eq!(rec.token, "");
        assert!(rec.persisted, "a non-control registry row is persisted");
        assert!(!rec.control);
        assert!(!rec.connected);
        // `to_record` leaves the transfer bit off; the feed assembly overlays it.
        assert!(!rec.active_transfer);
        assert_eq!(
            rec.holders,
            Some(Vec::new()),
            "a record this library assembles says its holders, none here"
        );
        // The durable fields carry through unchanged.
        assert_eq!(rec.kind, WindowKind::Workspace);
        assert_eq!(rec.ordinal, 1);
        assert_eq!(rec.label, "release checks");
        assert_eq!(rec.workspace_path.as_deref(), Some("/n"));

        // A control row assembles to control:true + persisted:false, carrying the
        // foreign library_id passed by the assembly.
        let c = PersistedWindow {
            window_id: "control-terminal-ds1".into(),
            kind: WindowKind::Terminal,
            title: "Control Terminal".into(),
            ordinal: 0,
            label: String::new(),
            workspace_path: None,
            control: true,
            tmux: None,
            library_id: Some("lib-remote".into()),
            hidden: false,
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        let crec = c.to_record(
            "lib-remote".into(),
            "/control-0".into(),
            "tok".into(),
            true,
            vec!["desk-a".into()],
        );
        assert!(crec.control);
        assert!(!crec.persisted, "a control row is transient, not persisted");
        assert_eq!(crec.library_id, "lib-remote");
        assert_eq!(crec.prefix, "/control-0");
        assert!(crec.connected);
        assert_eq!(crec.holders, Some(vec!["desk-a".to_string()]));
    }

    #[test]
    fn remove_is_idempotent_and_persists() {
        let (reg, _d) = registry();
        let w = reg.create(WindowKind::Terminal, None);
        assert!(reg.remove(&w.window_id), "first remove drops the row");
        assert!(reg.snapshot().is_empty());
        assert!(!reg.remove(&w.window_id), "second remove is a no-op false");
        assert!(!reg.remove("w-nope"), "unknown id is false");
    }

    #[test]
    fn remove_terminal_only_removes_non_control_terminal_rows() {
        // The shared terminal tenant's hook drops a standalone
        // terminal row, but must never touch a workspace window (its panes'
        // deaths must not close it) or a control window (the desktop
        // exit-watcher owns those).
        let (reg, _d) = registry();
        let term = reg.create(WindowKind::Terminal, None);
        let ws = reg.create(WindowKind::Workspace, Some("/tmp/ws".to_string()));
        let ctrl = reg.create_control("ctl-win".to_string(), "lib-remote".to_string());

        assert!(!reg.remove_terminal(&ws.window_id), "workspace row kept");
        assert!(!reg.remove_terminal(&ctrl.window_id), "control row kept");
        assert!(reg.remove_terminal(&term.window_id), "terminal row reaped");
        assert!(
            !reg.remove_terminal(&term.window_id),
            "second remove is a no-op false"
        );
        assert!(!reg.remove_terminal("w-nope"), "unknown id is false");

        let ids: Vec<String> = reg.snapshot().into_iter().map(|w| w.window_id).collect();
        assert!(ids.contains(&ws.window_id), "workspace survives");
        assert!(ids.contains(&ctrl.window_id), "control survives");
        assert!(!ids.contains(&term.window_id), "terminal gone");
    }

    // --- change notification (watch broadcaster contract) ------------------

    #[tokio::test]
    async fn change_notify_wakes_a_waiter_on_create() {
        let reg = Arc::new(WindowRegistry::open(
            tempfile::tempdir().unwrap().path().join("w.json"),
        ));
        let notify = reg.change_notify();
        let waiter = tokio::spawn(async move { notify.notified().await });
        // Let the spawned task poll `notified()` once so its waiter is parked
        // before we fire (current-thread runtime makes this deterministic).
        tokio::task::yield_now().await;
        reg.create(WindowKind::Terminal, None);
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("change_notify woke the waiter")
            .expect("waiter task ok");
    }
}

#[cfg(test)]
mod native_terminal_tests {
    use super::*;

    fn exit(generation: u64) -> NativeTerminalExit {
        NativeTerminalExit {
            session: "term-exited".into(),
            generation,
        }
    }

    #[test]
    fn native_terminal_claim_excludes_other_owners_and_legacy_rows_still_reap() {
        let dir = tempfile::tempdir().unwrap();
        let registry = WindowRegistry::open(dir.path().join("windows.json"));
        let terminal = registry.create(WindowKind::Terminal, None);
        assert!(registry.remove_terminal(&terminal.window_id));
        for (kind, origin) in [
            (WindowKind::Workspace, WindowOrigin::Native),
            (WindowKind::Terminal, WindowOrigin::Browser),
        ] {
            let row = registry.create_with_origin(kind, None, origin);
            assert!(registry
                .claim_native_terminal(&row.window_id, "native-1")
                .is_err());
        }
        let control =
            registry.create_tmux_control_window(WindowKind::Terminal, None, "tmux", "tmux");
        assert!(registry
            .claim_native_terminal(&control.window_id, "native-1")
            .is_err());
        let terminal = registry.create(WindowKind::Terminal, None);
        registry.set_hidden(&terminal.window_id, true);
        assert!(registry
            .claim_native_terminal(&terminal.window_id, "native-1")
            .is_err());
    }

    #[test]
    fn native_terminal_exit_survives_restart_keep_and_new_native_incarnation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        let registry = WindowRegistry::open(path.clone());
        let row = registry.create(WindowKind::Terminal, None);
        registry
            .claim_native_terminal(&row.window_id, "native-1")
            .unwrap();
        registry.set_native_terminal_session(&row.window_id, Some(exit(7)));
        // Restart restore can identify the lost shell from the row even when
        // the host's PTY manifest could not be read.
        let registry = WindowRegistry::open(path.clone());
        registry.defer_missing_native_terminal(&row.window_id, None);
        assert!(!registry.remove_terminal(&row.window_id));
        let old = registry.snapshot()[0].native_terminal.clone().unwrap();
        assert_eq!(old.pending, Some(exit(7)));
        let current = registry
            .claim_native_terminal(&row.window_id, "native-2")
            .unwrap();
        assert!(!registry.answer_terminal_exit(&row.window_id, &old, false));
        assert!(registry.answer_terminal_exit(&row.window_id, &current, true));
        assert!(!registry.answer_terminal_exit(&row.window_id, &current, false));
        let kept = WindowRegistry::open(path).snapshot()[0]
            .native_terminal
            .clone()
            .unwrap();
        assert!(kept.kept);
        assert_eq!(
            kept.pending,
            Some(exit(7)),
            "Keep must suppress automatic replacement shells"
        );
        assert!(
            !registry.remove_terminal(&row.window_id),
            "an older desktop retains a claimed row until explicit close"
        );
    }

    #[test]
    fn native_terminal_exit_answers_reject_new_work_hide_and_duplicate_close() {
        let dir = tempfile::tempdir().unwrap();
        let registry = WindowRegistry::open(dir.path().join("windows.json"));
        let row = registry.create(WindowKind::Terminal, None);
        registry
            .claim_native_terminal(&row.window_id, "native")
            .unwrap();
        registry.set_native_terminal_session(&row.window_id, Some(exit(1)));
        assert!(registry.defer_terminal_exit(&row.window_id, exit(1)));
        let old = registry.snapshot()[0].native_terminal.clone().unwrap();
        registry.set_native_terminal_session(&row.window_id, Some(exit(2)));
        assert!(!registry.answer_terminal_exit(&row.window_id, &old, false));
        assert!(registry.defer_terminal_exit(&row.window_id, exit(2)));
        let current = registry.snapshot()[0].native_terminal.clone().unwrap();
        assert!(!registry.answer_terminal_exit(&row.window_id, &old, true));
        assert!(registry.answer_terminal_exit(&row.window_id, &current, false));
        assert!(!registry.answer_terminal_exit(&row.window_id, &current, false));
        assert!(registry.snapshot().is_empty());
        let row = registry.create(WindowKind::Terminal, None);
        registry
            .claim_native_terminal(&row.window_id, "native")
            .unwrap();
        registry.set_native_terminal_session(&row.window_id, Some(exit(3)));
        registry.defer_terminal_exit(&row.window_id, exit(3));
        let current = registry.snapshot()[0].native_terminal.clone().unwrap();
        registry.set_hidden(&row.window_id, true);
        assert!(!registry.answer_terminal_exit(&row.window_id, &current, true));
        assert!(registry.snapshot()[0].native_terminal.is_none());
    }
}
