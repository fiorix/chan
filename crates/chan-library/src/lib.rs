//! The chan library: the authoritative window / terminal / workspace
//! lifecycle.
//!
//! This crate is the source of truth a chan deployment owns -- the
//! per-library standalone terminals and the persisted window/terminal
//! lifecycle. Clients (native desktop windows, browser tabs, `cs`) are views
//! that reconcile to its state; `chan-server` is the HTTP route layer over it.
//!
//! It houses the terminal-session registry plus the terminal config and
//! unix-time helpers the registry needs; `chan-server`'s route layer
//! re-exports them so its handlers reach them unqualified.

#![forbid(unsafe_code)]

mod background_process;
pub mod client_sessions;
pub mod config;
pub mod desktop_window_ops;
pub mod devserver_registry;
pub mod error;
pub mod gateway_registry;
pub mod host;
mod name_casefold;
pub mod participant_names;
pub mod pending_window_commands;
pub mod prefix;
mod root_locks;
pub mod serve_config;
pub mod session_presence;
pub mod tenant;
pub mod terminal_sessions;
pub mod time;
pub mod window_presence;
pub mod window_titles;
pub mod window_transfers;
pub mod windows;
pub mod workspace_persist;

pub use background_process::background_command;
pub use config::{
    TerminalConfig, TerminalFontChoice, TerminalProfile, TerminalTmuxConfig,
    TERMINAL_BACKGROUND_OPACITY_MAX, TERMINAL_BACKGROUND_OPACITY_MIN, TERMINAL_FONT_SIZE_MAX,
    TERMINAL_FONT_SIZE_MIN, TERMINAL_PROFILE_MAX, TERMINAL_SCROLLBACK_MB_MAX,
    TERMINAL_SCROLLBACK_MB_MIN, TERMINAL_SECRET_MASK_SUFFIX_MAX,
};
pub use devserver_registry::{
    ConnectionFace, ConnectionHealth, DevserverEntry, DevserverInput, DevserverRegistry,
    DevserverStatus, CONNECTION_SAMPLE_CAP,
};
pub use error::Error;
pub use gateway_registry::{
    GatewayEntry, GatewayInput, GatewayRegistry, GatewayStatus, WireguardIngressStatus,
    WIREGUARD_NOT_OFFERED,
};
pub use host::{
    DevserverFeedSource, HostedWorkspace, LauncherWorkspace, LocalColorStore, LocalThemeStore,
    WorkspaceHost, WorkspaceLifecycleOutcome, WorkspaceStatus, WORKSPACE_STILL_RELEASING,
};

/// The root check a mount runs after its tenant build, under the root's
/// permit, as a step of chan-workspace's `root_stall` seam: a downstream test
/// holds it with `stall_matching`. Behind `test-util` alone, which enables that
/// seam; this crate's own tests do not.
#[cfg(feature = "test-util")]
pub const ROOT_CHECK_STEP: chan_workspace::paths::root_stall::Step =
    chan_workspace::paths::root_stall::Step::new("WorkspaceHost::open_workspace root check");
pub use prefix::{
    allocate_workspace_prefix, registered_workspace_prefix, workspace_prefix_for, workspace_slug,
};
pub use root_locks::{KeyedLockGuard, KeyedLocks};
pub use serve_config::{sanitize_prefix, ServeConfig, ServeHandle};
pub use tenant::{
    terminal_tenant_root, BrowserWindowTarget, ClearCell, EditorHold, HostControl, MissingPath,
    OpenOutsideAck, PageTelling, PendingHold, StandaloneEditors, StandaloneFiles,
    StandaloneOpenFrame, StopKind, TenantArtifacts, TenantBuilder, TenantStop, TenantTaskOwner,
    TerminalTenantOptions, UnserveMode, UnserveScope, WorkspaceCellHandle, EDITOR_PAGES_EXIT_BOUND,
};
pub use terminal_sessions::shell_profiles::{ProfileSource, ShellKind, ShellProfile};
/// The single-sourced shell resolver (`$SHELL` → passwd → `/bin/sh`); unix-only.
/// Re-exported at the crate root so callers say `chan_library::user_shell()`.
#[cfg(unix)]
pub use terminal_sessions::user_shell;
pub use terminal_sessions::TenantProgram;
pub use workspace_persist::{FileLocalColor, PersistedWorkspace, WorkspaceOverlay};
