//! The `cs` client surface: the clap subcommand tree (`ShellAction` /
//! `TerminalAction`) and the dispatch that turns each action into a
//! control-socket round-trip. Shared by `chan` and `chan-desktop`, so the
//! desktop drives the same `cs` commands without a `chan` binary on PATH.
//!
//! RISK: the clap derive here is wire-load-bearing. Every flag name,
//! `infer_subcommands`, and arg shape is part of the `cs` contract; a
//! drift breaks commands at runtime with a green build. Wire-smoke every
//! `cs` command after touching this file, not just `cargo build`.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use base64::Engine as _;
use chan_revtunnel::{Proto, TunnelSpec};
use chan_workspace::{
    WorkspaceReadiness, WorkspaceRelationshipKind, WorkspaceSearchDomain, WorkspaceSearchError,
    WorkspaceSearchRequest, WorkspaceSearchResult, WorkspaceSearchWarning, WorkspaceSelector,
    WorkspaceSelectorKind, WorkspaceTraversalDirection,
};
use clap::{Args, Parser, Subcommand};

use crate::help;

use crate::control::{
    absolutize, control_socket_env, open_env, open_env_from, send_control_request,
    send_control_request_held, send_control_request_streaming, OpenEnv,
};
use crate::submit::SubmitAgent;
use crate::wire::{
    ControlRequest, PaneOp, PaneSide, PastePrefer, SplitDir, SurveySpec, TabDestination, TeamOp,
    TermWriteSubmit, GRAPH_LINK_PREFIX, MAX_CLIPBOARD_BYTES, MAX_TERMINAL_WRITE_BYTES,
};

/// What `cs` is and what it needs to work. Consts rather than doc
/// comments because clap collapses a doc comment's paragraphs onto one
/// line, which would flatten the tables below.
const CS_LONG_ABOUT: &str = "\
Drive the current chan window from its terminal.

`cs` is the chan binary under a second name, picked by argv[0], so `cs
open x.md` and `chan shell open x.md` are the same command. Every action
reaches the chan server that spawned this terminal, discovered from the
environment, except the offline manual, `cs dump-skill`, and the in-band
reporter, `cs terminal status`. The reporter works in any terminal that
supports OSC 7501. Window actions default to the window that spawned
this terminal; outside a chan terminal they error clearly instead of
guessing.

Actions disambiguate on their first letters, iproute2 style, so `cs o`,
`cs te l`, and `cs sea` resolve to open, terminal list, and search. The
prefix has to be unambiguous: `se` matches both search and session, and
`t` matches both terminal and tunnel, so each is rejected rather than
guessed.";

/// The environment contract and the MCP bridge. This is the page an agent
/// reads to work out where it is running and what it may call.
const CS_AFTER_HELP: &str = r#"THE ENVIRONMENT CONTRACT:
Every chan-spawned terminal carries these. Read them; do not set them.

  CHAN                  1 inside any chan terminal. The detection flag.
  CHAN_CONTROL_SOCKET   the serving chan-server's control socket. Every
                        window command needs it; dump-skill is offline.
                        When it names a devserver socket that is gone,
                        cs asks the devserver sockets beside it which
                        one serves CHAN_WORKSPACE_PATH, and uses that
                        one only when exactly one does. It requires a
                        real directory owned by this user, mode 0700,
                        and an owned socket node. With no usable
                        XDG_RUNTIME_DIR, sockets use the private
                        /tmp/chan-control-<uid> directory. It never
                        searches on Windows.
  CHAN_CONTROL_SOCKET_ERROR
                        when a control bind fails, its reason at spawn.
                        The server keeps serving; with no socket, cs
                        quotes this report from the spawn environment.
  CHAN_WINDOW_ID        the window to act on. Window-targeting commands
                        use it by default; tab openers and pane commands
                        can override it with --window.
  CHAN_TAB_NAME         this tab's name, when it has one. A team member
                        finds its own handle here.
  CHAN_SESSION_ID       this terminal session's id, kept across a restart
                        in place. Survey, export and tunnel use it to
                        show their status on the requesting terminal.
  CHAN_TAB_GROUP        this tab's broadcast group. Always set; the
                        default group is literally "default".
  CHAN_WORKSPACE_PATH   the served workspace root, or $HOME when there
                        is no workspace.
  CHAN_WORKSPACE_NAME   that path's basename.
  CHAN_LIBRARY_ID       the spawning devserver's library, when set. A
                        moved terminal rejects a same-root devserver
                        of another named library; if either side has
                        no id, the workspace-root rule still applies.

WORKSPACE ONLY:
`graph`, `search`, `export`, `session handover`/`takeover`, `terminal team`
(including `--script`), and graph-link `open` need a workspace behind
the window. In a standalone terminal they refuse and say so.

FILESYSTEM REQUIRED:
`open PATH` and `terminal new PATH` need a workspace window or a
standalone terminal whose host serves a filesystem.

Other `terminal` commands, `pane`, `dashboard`, `copy`, `paste`, `upload`,
`download`, `window`, the other `session` commands and `tunnel` work in a
plain terminal window.

No environment variable distinguishes a workspace window from a standalone
terminal. A workspace-only command's refusal IS the check.
`window new|open|hide` additionally need a terminal the desktop app serves
itself; a devserver terminal the desktop views refuses them, and so does a
`chan-term` window started with a command, `--hold`, `--app-id` or
`--title`, which runs in a process of its own. `window rm` also works
headless. `tunnel` needs a devserver terminal viewed in the desktop app or
the phone app; the desktop's own terminals and a standalone `chan serve`
refuse it.

EXAMPLES:
Confirm you are in a chan terminal, and find out which one:
  test -n "$CHAN" && echo "in chan: $CHAN_TAB_NAME @ $CHAN_WORKSPACE_NAME"

Find out whether this window has a workspace:
  cs search --limit 1 x >/dev/null 2>&1 \
    && echo workspace || echo "standalone terminal"

Open a file, create a pane, and place a named terminal exactly:
  cs open notes/plan.md
  right=$(cs pane new right)
  cs terminal new --pane "$right" --side a --tab-name @@Builder

THE MCP BRIDGE:
chan exposes an in-process MCP server so an external agent can edit
through the workspace's gates instead of touching files directly. When it
is enabled for a terminal, that terminal also carries:

  CHAN_MCP_SERVER_JSON   the canonical descriptor, name plus argv
  CHAN_MCP_COMMAND_JSON  the argv alone, as JSON
  CHAN_MCP_COMMAND       the same argv as one shell string
  CHAN_MCP_SOCKET        the bridge socket
  CHAN_MCP_SERVER_NAME   always "chan"

These are OFF by default, for every agent: a stray env descriptor stops
codex from starting, because it wants a file-based config. Turn them on
for a whole team with `cs terminal team new --mcp-env on`, or in the team
setup dialog. Translate the descriptor into whatever shape your agent
wants; chan does not write agent-owned config files.

You do not need MCP to be useful here. `cs search`, `cs open`, and the
rest of this surface work with the descriptor absent.

SEE ALSO:
`cs dump-skill --topic overview` for the two modes, `--topic teams` for
running a team, and `--topic graph` for the project graph.
"#;

/// Top-level `cs` parser: the one argv shape behind every `cs` front end.
/// `chan-desktop` parses `cs` argv directly through [`run_cs`]; the `chan`
/// binary's `parse_cli` routes its `cs -> chan` symlink alias through
/// [`parse_cs`] and dispatches the action exactly as `chan shell <action>`
/// does. One parse means one help rendering, so usage lines read
/// `cs <cmd>` (never `cs shell <cmd>`) under both front ends.
/// `infer_subcommands` mirrors the `chan shell` command so `cs te l` /
/// `cs o` resolve the same way everywhere.
#[derive(Parser, Debug)]
#[command(name = "cs", about = "Drive the current chan window from its terminal")]
#[command(long_about = CS_LONG_ABOUT)]
#[command(after_long_help = CS_AFTER_HELP)]
#[command(infer_subcommands = true)]
pub struct CsCli {
    /// Increase logging. -v = info, -vv = debug, -vvv = trace.
    // Parsed here so every front end accepts the same argv (the flag
    // mirrors the `chan` CLI's global `-v`). The `chan` front end wires
    // the count into its tracing init; chan-desktop's [`run_cs`] runs
    // without a subscriber, so there the count is inert.
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,

    #[command(subcommand)]
    pub action: ShellAction,
}

/// Optional coordinates for a command that surfaces a tab. The target window
/// defaults to `$CHAN_WINDOW_ID`; pane and side stay omitted so the SPA resolves
/// its active pane and visible side at dequeue time.
#[derive(Args, Debug, Clone, Default)]
pub struct TabDestinationArgs {
    /// Target window id (default: $CHAN_WINDOW_ID).
    #[arg(long, value_name = "WINDOW_ID")]
    window: Option<String>,
    /// Target pane id (default: the target window's active pane).
    #[arg(long, value_name = "PANE_ID")]
    pane: Option<String>,
    /// Target Hybrid side (default: the target pane's visible side).
    #[arg(long, value_name = "SIDE")]
    side: Option<PaneSide>,
}

impl TabDestinationArgs {
    fn target_env(&self) -> Result<OpenEnv> {
        open_env_from(
            self.window
                .clone()
                .or_else(|| std::env::var("CHAN_WINDOW_ID").ok()),
            std::env::var("CHAN_CONTROL_SOCKET").ok(),
            std::env::var("CHAN_WORKSPACE_PATH").ok(),
            std::env::var("CHAN_LIBRARY_ID").ok(),
            std::env::var("CHAN").ok().as_deref(),
            std::env::var("CHAN_CONTROL_SOCKET_ERROR").ok().as_deref(),
        )
    }

    fn destination(&self) -> Option<TabDestination> {
        if self.pane.is_none() && self.side.is_none() {
            None
        } else {
            Some(TabDestination {
                pane_id: self.pane.clone(),
                side: self.side,
            })
        }
    }
}

/// Search and traversal flags shared by `cs search` and `chan workspace`.
#[derive(Args, Debug, Clone, Default)]
pub struct WorkspaceSearchArgs {
    /// Query text. Words are joined with spaces; omit for exact selectors or
    /// query-free entity browsing.
    #[arg(value_name = "QUERY", num_args = 0.., verbatim_doc_comment)]
    pub query: Vec<String>,
    /// Exact typed traversal seed (`file:notes/a.md`, `tag:design`, ...).
    #[arg(long = "from", value_name = "TYPE:VALUE")]
    pub from: Vec<String>,
    /// Lexical search or browse domain.
    #[arg(long = "domain", value_name = "DOMAIN")]
    pub domains: Vec<String>,
    /// Traversal depth. Omitted means 1 for exact seeds and 0 otherwise.
    #[arg(long)]
    pub depth: Option<u8>,
    /// Traversal direction: auto, out, in, or both.
    #[arg(long, value_name = "DIRECTION")]
    pub direction: Option<String>,
    /// Relationship kind to retain: link, tag, mention, language, contains.
    #[arg(long = "edge-kind", value_name = "KIND")]
    pub edge_kinds: Vec<String>,
    /// Independent content-hit and entity-match limit.
    #[arg(long)]
    pub limit: Option<u32>,
    /// Graph node limit.
    #[arg(long)]
    pub node_limit: Option<u32>,
    /// Graph relationship limit.
    #[arg(long)]
    pub edge_limit: Option<u32>,
}

impl WorkspaceSearchArgs {
    /// Parse the flags into a wire request, refusing one with no QUERY, no
    /// `--from` and no non-content `--domain` (nothing to search or browse).
    pub fn to_request(&self) -> Result<WorkspaceSearchRequest> {
        let query = self.query.join(" ").trim().to_string();
        let query = (!query.is_empty()).then_some(query);
        let from = self
            .from
            .iter()
            .map(|value| parse_workspace_selector(value))
            .collect::<Result<Vec<_>>>()?;
        let domains = self
            .domains
            .iter()
            .map(|value| parse_search_domain(value))
            .collect::<Result<Vec<_>>>()?;
        let direction = self
            .direction
            .as_deref()
            .map(parse_traversal_direction)
            .transpose()?
            .unwrap_or_default();
        let relationship_kinds = self
            .edge_kinds
            .iter()
            .map(|value| parse_relationship_kind(value))
            .collect::<Result<Vec<_>>>()?;
        let browse = domains
            .iter()
            .any(|domain| *domain != WorkspaceSearchDomain::Content);
        anyhow::ensure!(
            query.is_some() || !from.is_empty() || browse,
            "workspace search requires QUERY, --from, or a non-content --domain"
        );
        Ok(WorkspaceSearchRequest {
            query,
            from,
            domains,
            depth: self.depth,
            direction,
            relationship_kinds,
            limit: self.limit,
            node_limit: self.node_limit,
            edge_limit: self.edge_limit,
        })
    }
}

fn parse_workspace_selector(value: &str) -> Result<WorkspaceSelector> {
    let Some((kind, value)) = value.split_once(':') else {
        anyhow::bail!("invalid --from {value:?}; expected TYPE:VALUE");
    };
    anyhow::ensure!(!value.is_empty(), "invalid --from {kind}:; value is empty");
    let kind = match kind {
        "file" => WorkspaceSelectorKind::File,
        "directory" => WorkspaceSelectorKind::Directory,
        "tag" => WorkspaceSelectorKind::Tag,
        "mention" => WorkspaceSelectorKind::Mention,
        "contact" => WorkspaceSelectorKind::Contact,
        "language" => WorkspaceSelectorKind::Language,
        _ => anyhow::bail!(
            "invalid selector type {kind:?}; expected file, directory, tag, mention, contact, or language"
        ),
    };
    Ok(WorkspaceSelector {
        kind,
        value: value.to_string(),
    })
}

fn parse_search_domain(value: &str) -> Result<WorkspaceSearchDomain> {
    match value {
        "content" => Ok(WorkspaceSearchDomain::Content),
        "file" => Ok(WorkspaceSearchDomain::File),
        "directory" => Ok(WorkspaceSearchDomain::Directory),
        "tag" => Ok(WorkspaceSearchDomain::Tag),
        "mention" => Ok(WorkspaceSearchDomain::Mention),
        "contact" => Ok(WorkspaceSearchDomain::Contact),
        "language" => Ok(WorkspaceSearchDomain::Language),
        _ => anyhow::bail!(
            "invalid domain {value:?}; expected content, file, directory, tag, mention, contact, or language"
        ),
    }
}

fn parse_traversal_direction(value: &str) -> Result<WorkspaceTraversalDirection> {
    match value {
        "auto" => Ok(WorkspaceTraversalDirection::Auto),
        "out" => Ok(WorkspaceTraversalDirection::Out),
        "in" => Ok(WorkspaceTraversalDirection::In),
        "both" => Ok(WorkspaceTraversalDirection::Both),
        _ => anyhow::bail!("invalid direction {value:?}; expected auto, out, in, or both"),
    }
}

fn parse_relationship_kind(value: &str) -> Result<WorkspaceRelationshipKind> {
    match value {
        "link" => Ok(WorkspaceRelationshipKind::Link),
        "tag" => Ok(WorkspaceRelationshipKind::Tag),
        "mention" => Ok(WorkspaceRelationshipKind::Mention),
        "language" => Ok(WorkspaceRelationshipKind::Language),
        "contains" => Ok(WorkspaceRelationshipKind::Contains),
        _ => anyhow::bail!(
            "invalid edge kind {value:?}; expected link, tag, mention, language, or contains"
        ),
    }
}

/// Parse a full `cs` argv (`argv[0]` included) into its [`CsCli`] shape
/// without dispatching. The `chan` binary's cs-symlink path uses this to
/// share the one `cs` parse (and its `cs <cmd>` help rendering) while
/// keeping dispatch and tracing init on its own side. clap prints help /
/// usage and exits the process on a parse error or `--help`.
pub fn parse_cs<I>(args: I) -> CsCli
where
    I: IntoIterator,
    I::Item: Into<std::ffi::OsString> + Clone,
{
    CsCli::parse_from(args)
}

/// Parse a full `cs` argv (`argv[0]` included) and dispatch it. The entry
/// `chan-desktop` calls when invoked through a `cs` name, so desktop users
/// get the `cs` client without a `chan` binary on PATH. Parses through
/// [`parse_cs`], the same parse the `chan` binary's cs path uses.
/// The caller supplies the shared offline manual renderer.
pub async fn run_cs<I>(args: I, dump_skill: fn(DumpSkillArgs) -> Result<()>) -> Result<()>
where
    I: IntoIterator,
    I::Item: Into<std::ffi::OsString> + Clone,
{
    dispatch(parse_cs(args).action, dump_skill).await
}

/// Shared selectors for the manual supplied by the embedding CLI.
#[derive(Args, Debug, Default)]
pub struct DumpSkillArgs {
    /// Print the topic index without the installable frontmatter.
    #[arg(long, conflicts_with = "topic")]
    pub list: bool,
    /// Read a topic; oversized pages list numbered parts.
    #[arg(long, value_name = "SLUG")]
    pub topic: Option<String>,
    /// Read one numbered part of a topic, starting at 1.
    #[arg(long, requires = "topic", value_parser = clap::value_parser!(u32).range(1..))]
    pub part: Option<u32>,
    /// Print the entire manual without the 8 KiB output limit.
    #[arg(long, conflicts_with_all = ["list", "topic", "part"])]
    pub full: bool,
}

#[derive(Subcommand, Debug)]
pub enum ShellAction {
    /// Print the agent skill index or a bounded manual topic
    #[command(long_about = help::CS_DUMP_SKILL)]
    DumpSkill {
        #[command(flatten)]
        args: DumpSkillArgs,
    },
    /// Open a path, a directory, or a chan://graph link in this window
    #[command(long_about = help::CS_OPEN)]
    #[command(after_long_help = help::CS_OPEN_AFTER)]
    Open {
        /// Select the opened tab and pane; default keeps the current focus.
        #[arg(long)]
        focus: bool,
        /// Path or chan://graph link to open; defaults to the current directory.
        #[arg(value_hint = clap::ValueHint::AnyPath)]
        path: Option<String>,
        #[command(flatten)]
        destination: TabDestinationArgs,
    },
    /// Open the workspace graph, focused on an optional path
    #[command(long_about = help::CS_GRAPH)]
    #[command(after_long_help = help::CS_GRAPH_AFTER)]
    Graph {
        /// Select the graph tab and pane; default keeps the current focus.
        #[arg(long)]
        focus: bool,
        /// File or directory to focus; omit to show the whole graph.
        #[arg(value_hint = clap::ValueHint::AnyPath)]
        path: Option<PathBuf>,
        #[command(flatten)]
        destination: TabDestinationArgs,
    },
    /// Open a Dashboard tab in the current window
    #[command(long_about = help::CS_DASHBOARD)]
    #[command(after_long_help = help::CS_DASHBOARD_AFTER)]
    Dashboard {
        /// Select the dashboard tab and pane; default keeps the current focus.
        #[arg(long)]
        focus: bool,
        /// Slot id of the slide the new tab opens on: 3 Metrics,
        /// 0 Workspace, 1 Search, 2 About. A slot the window does not have
        /// opens on Metrics, the default slide.
        #[arg(long = "carousel-index", verbatim_doc_comment)]
        carousel_index: Option<u32>,
        /// Open with carousel auto-rotation OFF (the new tab's
        /// `autoRotate` is false). Default leaves rotation on. Spelled
        /// one-r to match `--carousel-index`.
        #[arg(long = "carousel-off", verbatim_doc_comment)]
        carousel_off: bool,
        #[command(flatten)]
        destination: TabDestinationArgs,
    },
    /// Raise this window's upload picker, targeting a directory
    #[command(long_about = help::CS_UPLOAD)]
    #[command(after_long_help = help::CS_UPLOAD_AFTER)]
    Upload {
        /// Destination directory for the upload picker; a file targets its parent.
        #[arg(value_hint = clap::ValueHint::AnyPath)]
        path: PathBuf,
    },
    /// Download a file or directory through this window
    #[command(long_about = help::CS_DOWNLOAD)]
    #[command(after_long_help = help::CS_DOWNLOAD_AFTER)]
    Download {
        /// File or directory to download.
        #[arg(value_hint = clap::ValueHint::AnyPath)]
        path: PathBuf,
    },
    /// Forward ports of the machine viewing this window back to this host
    #[command(long_about = help::CS_TUNNEL)]
    #[command(after_long_help = help::CS_TUNNEL_AFTER)]
    Tunnel {
        /// Transport to forward: tcp, or udp (not implemented yet).
        #[arg(long, value_name = "PROTO", default_value = "tcp")]
        #[arg(value_parser = parse_tunnel_proto)]
        proto: Proto,
        /// [bind-address:]desktop:devserver, or one side for both ends,
        /// each side a port or a first-last range, e.g. 8080:3000, 3000,
        /// 8000-8010 or 0:3000-3010. Several specs open as one group.
        #[arg(value_name = "SPEC", required = true, num_args = 1..)]
        #[arg(value_parser = parse_tunnel_spec_arg, verbatim_doc_comment)]
        specs: Vec<TunnelSpecArg>,
    },
    /// Copy stdin onto the clipboard of the machine viewing this window
    #[command(long_about = help::CS_COPY)]
    #[command(after_long_help = help::CS_COPY_AFTER)]
    Copy {
        /// Force the clipboard MIME instead of sniffing stdin
        /// (e.g. `text/html`, `image/png`).
        #[arg(long, verbatim_doc_comment)]
        mime: Option<String>,
        /// Treat stdin as HTML (shorthand for `--mime text/html`). Use for an
        /// HTML fragment that would not sniff as a full document.
        #[arg(long, conflicts_with = "mime", verbatim_doc_comment)]
        html: bool,
    },
    /// Write this window's clipboard to stdout as raw bytes
    #[command(long_about = help::CS_PASTE)]
    #[command(after_long_help = help::CS_PASTE_AFTER)]
    Paste {
        /// Emit the plain-text representation only.
        #[arg(long, conflicts_with_all = ["html", "image"])]
        text: bool,
        /// Emit the HTML (rich text) representation.
        #[arg(long, conflicts_with_all = ["text", "image"])]
        html: bool,
        /// Emit the image representation (PNG).
        #[arg(long, conflicts_with_all = ["text", "html"])]
        image: bool,
    },
    /// Drive live terminal tabs: new, write, list, restart, close, read
    #[command(infer_subcommands = true)]
    #[command(long_about = help::CS_TERMINAL)]
    #[command(after_long_help = help::CS_TERMINAL_AFTER)]
    Terminal {
        #[command(subcommand)]
        action: TerminalAction,
    },
    /// Render a workspace file to PDF through an open workspace window
    #[command(long_about = help::CS_EXPORT)]
    #[command(after_long_help = help::CS_EXPORT_AFTER)]
    Export {
        /// Workspace-relative source path (e.g. notes/doc.md).
        #[arg(value_hint = clap::ValueHint::AnyPath)]
        path: String,
        /// Output format. `pdf` is the only registered format today.
        #[arg(long, default_value = "pdf")]
        format: String,
        /// Workspace-relative output path. Defaults to the source with its
        /// extension swapped for the format (notes/doc.md -> notes/doc.pdf).
        #[arg(long, verbatim_doc_comment)]
        out: Option<String>,
    },
    /// Search, browse and traverse this terminal's workspace
    #[command(long_about = help::CS_SEARCH)]
    #[command(after_long_help = help::CS_SEARCH_AFTER)]
    Search {
        #[command(flatten)]
        search: WorkspaceSearchArgs,
        /// Emit the unchanged core JSON result. Compact by default.
        #[arg(long)]
        json: bool,
        /// With --json, pretty-print (indent) the JSON. Ignored without
        /// --json.
        #[arg(long, verbatim_doc_comment)]
        pretty: bool,
    },
    /// List chan's windows and open, hide or remove them
    #[command(infer_subcommands = true)]
    #[command(long_about = help::CS_WINDOW)]
    #[command(after_long_help = help::CS_WINDOW_AFTER)]
    Window {
        #[command(subcommand)]
        action: WindowAction,
    },
    /// Inspect, identify, and detach client sessions
    #[command(infer_subcommands = true)]
    #[command(long_about = help::CS_SESSION)]
    #[command(after_long_help = help::CS_SESSION_AFTER)]
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Inspect or drive a window's tab/pane layout
    #[command(infer_subcommands = true)]
    #[command(long_about = help::CS_PANE)]
    #[command(after_long_help = help::CS_PANE_AFTER)]
    Pane {
        /// Target the window owning this tab, instead of the caller's own
        /// window. Lets `cs pane` run without a $CHAN_WINDOW_ID.
        #[arg(long = "tab-name", global = true, verbatim_doc_comment)]
        #[arg(conflicts_with = "window")]
        tab_name: Option<String>,
        /// Target a window directly instead of using $CHAN_WINDOW_ID.
        #[arg(long, global = true, value_name = "WINDOW_ID")]
        window: Option<String>,
        /// Emit JSON instead of the markdown rendering (layout or exec
        /// result). Compact by default.
        #[arg(long, global = true, verbatim_doc_comment)]
        json: bool,
        /// Indent the JSON output. Only meaningful with `--json`.
        #[arg(long, global = true)]
        pretty: bool,
        /// A layout mutation. Omit for the read-only layout report.
        #[command(subcommand)]
        action: Option<PaneAction>,
    },
}

/// `cs window <action>`: read the window registry and drive the
/// desktop's OS windows. The lifecycle verbs `new`/`open`/`hide` need the
/// chan desktop app, while `rm` also works on a headless devserver, whose
/// server owns the registry row. `new` derives its kind from the calling
/// tenant; the id-bearing verbs act on any window by id. Titles are
/// library-owned and auto-derived; there is no rename verb.
#[derive(Subcommand, Debug)]
pub enum WindowAction {
    /// List the windows chan knows about
    ///
    /// Covers connected windows and ones with only a saved layout.
    /// Markdown by default; `--json [--pretty]` for machine output.
    #[command(verbatim_doc_comment)]
    List {
        /// Emit the raw JSON rows instead of the markdown table.
        /// Compact by default.
        #[arg(long, verbatim_doc_comment)]
        json: bool,
        /// With --json, pretty-print (indent) the JSON. Ignored
        /// without --json.
        #[arg(long, verbatim_doc_comment)]
        pretty: bool,
    },
    /// Open a new window, and print its id
    ///
    /// From a standalone terminal this spawns another terminal window;
    /// from a workspace it spawns another window of that workspace.
    #[command(verbatim_doc_comment)]
    New {
        /// Ask the desktop to raise the new window; the OS may refuse.
        #[arg(long)]
        focus: bool,
    },
    /// Focus a window by id, un-hiding it if hidden
    ///
    /// Best-effort reopens a closed-but-saved workspace window when its
    /// workspace is still running.
    #[command(verbatim_doc_comment)]
    Open {
        /// The window id (see `cs window list`).
        id: String,
    },
    /// Destroy a window by id and delete its saved layout
    ///
    /// Unlike the close button, which only hides. Refuses to kill a window
    /// hosted here when it has live terminals unless `--force` is passed. A
    /// connected devserver's window is removed without that local check.
    /// The desktop refuses, even with `--force`, to remove its last shown
    /// window while other terminals would end with chan.
    #[command(verbatim_doc_comment)]
    Rm {
        /// The window id (see `cs window list`).
        id: String,
        /// Destroy even with live terminal shells.
        #[arg(long)]
        force: bool,
    },
    /// Hide a window by id, keeping it reopenable
    ///
    /// The OS close-button behavior: terminals and layout stay warm.
    /// Refused for the desktop's last shown window while any terminal
    /// runs, since hiding it would quit chan and end them.
    #[command(verbatim_doc_comment)]
    Hide {
        /// The window id (see `cs window list`).
        id: String,
    },
}

/// Inspect and detach library-wide client sessions. Identification and the
/// workspace's leadership commands also carry the caller's window id.
#[derive(Subcommand, Debug)]
pub enum SessionAction {
    /// List client sessions across this server's workspaces and terminals
    ///
    /// Markdown by default; `--json [--pretty]` for machine output.
    #[command(verbatim_doc_comment)]
    List {
        /// Emit the raw JSON rows instead of the markdown table.
        #[arg(long)]
        json: bool,
        /// With --json, pretty-print (indent) the JSON. Ignored without --json.
        #[arg(long)]
        pretty: bool,
    },
    /// Show one client's connections, windows, terminals, and status
    Info {
        /// Exact client id from cs session list.
        id: String,
        /// Emit the raw JSON record.
        #[arg(long)]
        json: bool,
        /// With --json, pretty-print the record.
        #[arg(long)]
        pretty: bool,
    },
    /// Detach a client, keeping its shared windows and running terminals
    Detach {
        /// Exact client id from cs session list.
        id: String,
    },
    /// Identify this client and its workspace participant, or name both
    ///
    /// Reports your client id, holder, name, status, and connections, plus the
    /// calling window's participant when joined in a workspace. A workspace
    /// window with no joined participant reports the client; --name and --reset
    /// refuse there. A standalone terminal window has no participant.
    /// The JSON reply names its tenant kind: workspace or terminal.
    /// If several clients share this window, select Identify this client in
    /// the frontend; scripts must pass --id.
    /// --name sets one name for the client and the workspace participant.
    /// --reset restores the client's generated name and the participant's
    /// gateway identity or generated name.
    /// Markdown by default; --json [--pretty] for machine output.
    #[command(verbatim_doc_comment)]
    #[command(name = "self")]
    SelfCmd {
        /// Select an attached client explicitly when this window has several.
        #[arg(long)]
        id: Option<String>,
        /// Seconds to wait for identification in the current client.
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        /// One display name for this client and its workspace participant.
        #[arg(long, conflicts_with = "reset")]
        name: Option<String>,
        /// Restore the client and participant defaults (gateway identity when present).
        #[arg(long, verbatim_doc_comment)]
        reset: bool,
        /// Emit the raw JSON record instead of the markdown rendering.
        /// Query form only.
        #[arg(long, conflicts_with_all = ["name", "reset"], verbatim_doc_comment)]
        json: bool,
        /// With --json, pretty-print (indent) the JSON. Ignored without --json.
        #[arg(long)]
        pretty: bool,
    },
    /// Request a leader handover, or answer a pending one
    ///
    /// Accept or reject only when you are the leader.
    #[command(verbatim_doc_comment)]
    Handover {
        /// Window id to hand leadership to (default: you).
        #[arg(long)]
        to: Option<String>,
        /// Accept a pending handover request (leader only).
        #[arg(long)]
        accept: bool,
        /// Reject a pending handover request (leader only).
        #[arg(long, conflicts_with = "accept")]
        reject: bool,
        /// Seconds to wait for the leader's answer.
        #[arg(long, default_value_t = 30)]
        timeout: u64,
    },
    /// Take over as leader (only when the leader is gone, unless --force).
    Takeover {
        /// Seize leadership even from a live leader.
        #[arg(long)]
        force: bool,
    },
}

/// `cs pane <action>`: the layout mutations, executed on the target window's
/// live SPA `layout`. Each maps 1:1 to a [`PaneOp`] sent in a
/// [`ControlRequest::PaneExec`].
#[derive(Subcommand, Debug)]
pub enum PaneAction {
    /// List every pane and both of its Hybrid sides.
    List,
    /// Focus (activate) a pane by id.
    Focus {
        /// The pane id to focus (from `cs pane list`).
        pane_id: String,
        /// Select side A or B while focusing.
        #[arg(long)]
        side: Option<PaneSide>,
    },
    /// Create a pane to the right or below another pane.
    New {
        /// Where the new pane goes: `right` or `bottom`.
        dir: SplitDirArg,
        /// Select the new pane; default keeps the focused pane.
        #[arg(long)]
        focus: bool,
        /// The pane to split (default: the active pane).
        #[arg(long = "pane")]
        pane: Option<String>,
    },
    /// Compatibility alias for `cs pane new`.
    #[command(hide = true)]
    Split {
        /// Where the new pane goes: `right` or `bottom`.
        dir: SplitDirArg,
        /// Select the new pane; default keeps the focused pane.
        #[arg(long)]
        focus: bool,
        /// The pane to split (default: the active pane).
        #[arg(long = "pane")]
        pane: Option<String>,
    },
    /// Resize a pane's enclosing split by a ratio delta
    ///
    /// A positive delta grows the pane, so `0.1` and `-0.1` move the
    /// split in opposite directions. No-ops on the sole pane.
    #[command(verbatim_doc_comment)]
    // allow_negative_numbers so a bare `-0.1` is the delta value, not parsed
    // as an (unknown) `-0` flag.
    #[command(allow_negative_numbers = true)]
    Resize {
        /// Ratio delta in -1.0..1.0.
        delta: f64,
        /// The pane to resize (default: the active pane).
        #[arg(long = "pane")]
        pane: Option<String>,
    },
    /// Equalize a pane's nearest enclosing split.
    Equalize {
        /// The pane to equalize (default: the active pane).
        #[arg(long = "pane")]
        pane: Option<String>,
    },
    /// Swap complete Hybrid contents with another pane.
    Swap {
        /// The other pane id.
        other_pane_id: String,
        /// The source pane (default: the active pane).
        #[arg(long = "pane")]
        pane: Option<String>,
    },
    /// Close a pane (the active pane by default).
    Close {
        /// The pane id to close (default: the active pane).
        pane_id: Option<String>,
        /// Close past unsaved or only-copy text and live terminals.
        #[arg(long)]
        force: bool,
    },
    /// Close one tab (the pane's active tab by default).
    CloseTab {
        /// The pane to close a tab in (default: the active pane).
        #[arg(long = "pane")]
        pane: Option<String>,
        /// The tab id to close (default: the pane's active tab).
        #[arg(long = "tab")]
        tab: Option<String>,
        /// Close past unsaved or only-copy text or a live terminal.
        #[arg(long)]
        force: bool,
    },
    /// Close a whole pane (the active one by default).
    #[command(hide = true)]
    ClosePane {
        /// The pane id to close (default: the active pane).
        #[arg(long = "pane")]
        pane: Option<String>,
        /// Close past unsaved or only-copy text and live terminals.
        #[arg(long)]
        force: bool,
    },
    /// Close every tab in every pane.
    CloseAll {
        /// Close past unsaved or only-copy text and live terminals.
        #[arg(long)]
        force: bool,
    },
}

/// `right` | `bottom` for canonical `cs pane new` and its compatibility
/// `split` alias, mapped to the wire [`SplitDir`].
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum SplitDirArg {
    Right,
    Bottom,
}

impl From<SplitDirArg> for SplitDir {
    fn from(dir: SplitDirArg) -> Self {
        match dir {
            SplitDirArg::Right => SplitDir::Right,
            SplitDirArg::Bottom => SplitDir::Bottom,
        }
    }
}

/// `--mcp-env on|off` for `cs terminal team new`: whether the team's terminals
/// get the chan MCP env vars (sets `TeamConfig.mcp_env`). Omitting the flag
/// leaves the field at its config / serde default (OFF).
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
#[value(rename_all = "lower")]
pub enum McpEnvToggle {
    On,
    Off,
}

impl McpEnvToggle {
    fn as_bool(self) -> bool {
        matches!(self, McpEnvToggle::On)
    }
}

impl PaneAction {
    /// Convert the parsed subcommand into the wire [`PaneOp`].
    fn into_op(self) -> PaneOp {
        match self {
            PaneAction::List => unreachable!("pane list is a query, not an exec"),
            PaneAction::Focus { pane_id, side } => PaneOp::Focus { pane_id, side },
            PaneAction::New { dir, pane, focus } | PaneAction::Split { dir, pane, focus } => {
                PaneOp::Split {
                    pane_id: pane,
                    dir: dir.into(),
                    focus,
                }
            }
            PaneAction::Resize { delta, pane } => PaneOp::Resize {
                pane_id: pane,
                delta,
            },
            PaneAction::Equalize { pane } => PaneOp::Equalize { pane_id: pane },
            PaneAction::Swap {
                other_pane_id,
                pane,
            } => PaneOp::Swap {
                pane_id: pane,
                other_pane_id,
            },
            PaneAction::Close { pane_id, force } => PaneOp::ClosePane { pane_id, force },
            PaneAction::CloseTab { pane, tab, force } => PaneOp::CloseTab {
                pane_id: pane,
                tab_id: tab,
                force,
            },
            PaneAction::ClosePane { pane, force } => PaneOp::ClosePane {
                pane_id: pane,
                force,
            },
            PaneAction::CloseAll { force } => PaneOp::CloseAll { force },
        }
    }
}

fn parse_terminal_env(value: &str) -> std::result::Result<(String, String), String> {
    let Some((key, value)) = value.split_once('=') else {
        return Err("expected KEY=VALUE".into());
    };
    if key.trim().is_empty() {
        return Err("environment key must not be empty".into());
    }
    Ok((key.to_string(), value.to_string()))
}

#[derive(Subcommand, Debug)]
pub enum TerminalAction {
    /// Report the calling program's state through OSC 7501
    #[command(long_about = help::CS_TERMINAL_STATUS)]
    #[command(after_long_help = help::CS_TERMINAL_STATUS_AFTER)]
    Status {
        /// idle, working, done, blocked, error or clear.
        state: String,
        /// Blocked reason: permission, question or auth.
        #[arg(long)]
        kind: Option<String>,
        /// Integer percentage from 0 to 100, for working or blocked.
        #[arg(long)]
        progress: Option<String>,
        /// Application name, at most 32 ASCII bytes.
        #[arg(long)]
        app: Option<String>,
        /// Slash-separated record id; omit for the root record.
        #[arg(long)]
        id: Option<String>,
        /// Plain UTF-8 title, at most 192 bytes; encoded by cs.
        #[arg(long)]
        title: Option<String>,
        /// Plain UTF-8 message, at most 2048 bytes; encoded by cs.
        #[arg(long)]
        msg: Option<String>,
        /// Write once, then wait this many whole seconds (0 to 86400).
        #[arg(long, value_name = "SECONDS", default_value_t = 0, value_parser = clap::value_parser!(u64).range(0..=86400))]
        sleep: u64,
    },
    /// Open a new terminal tab in the calling window
    #[command(long_about = help::CS_TERMINAL_NEW)]
    #[command(after_long_help = help::CS_TERMINAL_NEW_AFTER)]
    New {
        /// Working directory, relative to the caller or absolute. In a
        /// workspace window, PATH must resolve inside the workspace root;
        /// a file targets its parent. A standalone host must serve a
        /// filesystem, and PATH must name a directory in its capability root.
        /// Omit for the workspace root or the standalone spawn default.
        #[arg(value_hint = clap::ValueHint::AnyPath, verbatim_doc_comment)]
        path: Option<PathBuf>,
        /// Select the new tab and pane; default runs it in the background.
        #[arg(long)]
        focus: bool,
        /// Tab name ($CHAN_TAB_NAME inside the new terminal).
        #[arg(long = "tab-name")]
        tab_name: Option<String>,
        /// Broadcast group ($CHAN_TAB_GROUP). Defaults to "default".
        #[arg(long = "tab-group")]
        tab_group: Option<String>,
        /// Command to run instead of the default shell.
        #[arg(long, value_name = "COMMAND")]
        command: Option<String>,
        /// Spawn environment entry. It wins over chan's defaults, except that
        /// a locale naming no UTF-8 codeset is replaced by C.UTF-8 and, on
        /// Windows, chan's bin dir is prepended to a PATH; a key chan sets
        /// itself (CHAN, CHAN_TAB_NAME, CHAN_MCP_* and the like) is refused.
        /// NO_COLOR, or TERM=dumb, also stops chan forcing colour with
        /// COLORTERM, CLICOLOR, CLICOLOR_FORCE and FORCE_COLOR; any of those
        /// the server inherited still passes through, and KEY= empties it.
        /// Repeat for multiple entries.
        #[arg(long, value_name = "KEY=VALUE", value_parser = parse_terminal_env)]
        env: Vec<(String, String)>,
        #[command(flatten)]
        destination: TabDestinationArgs,
    },
    /// Queue up to 4096 bytes: raw verbatim, or newline plus agent chord
    #[command(long_about = help::CS_TERMINAL_WRITE)]
    #[command(after_long_help = help::CS_TERMINAL_WRITE_AFTER)]
    Write {
        /// Literal UTF-8 text to write, up to 4096 bytes. Omit with
        /// --stdin to read it instead.
        cmd: Option<String>,
        /// Read up to 4096 UTF-8 bytes from this process's stdin instead of
        /// `cmd`; refuse larger input rather than truncating it.
        #[arg(long, conflicts_with = "cmd")]
        stdin: bool,
        /// Submit the input into each target hands-free (the completion-poke
        /// path), encoded for the AGENT you name. Your value selects the
        /// chord and the server applies it, including to a session whose own
        /// spawn command names no agent, which is how you reach an agent you
        /// started by hand inside a shell session. The server still derives
        /// each session's agent from its spawn command and CHAN_AGENT, but
        /// only to report a disagreement in the ack; it never overrides you.
        /// Naming the wrong agent delivers the wrong chord, and the ack names
        /// every session that disagreed. A non-empty agent body is normalized
        /// to exactly one trailing newline before its chord; an empty body
        /// stays chord-only. ONE chord is encoded per command, so target a
        /// mixed-agent group per session rather than by group. Values:
        /// agy | claude | codex | gemini | kimi | muse | opencode.
        /// Omit the flag to write pure bytes: the input parks in the agent's
        /// compose box unsubmitted (a bare newline is a newline to an agent,
        /// not a submit).
        #[arg(long, value_name = "AGENT", verbatim_doc_comment)]
        submit: Option<SubmitAgent>,
        /// Target every session with this tab name.
        #[arg(long = "tab-name")]
        tab_name: Option<String>,
        /// Target every session in this group (broadcast).
        #[arg(long = "tab-group")]
        tab_group: Option<String>,
    },
    /// List live terminal sessions, grouped, as markdown or JSON
    #[command(long_about = help::CS_TERMINAL_LIST)]
    #[command(after_long_help = help::CS_TERMINAL_LIST_AFTER)]
    List {
        /// Emit machine-readable JSON instead of the markdown table.
        #[arg(long)]
        json: bool,
        /// Indent the JSON output. Only meaningful with `--json`.
        #[arg(long)]
        pretty: bool,
    },
    /// Restart live terminal tabs, optionally overriding command and environment
    #[command(long_about = help::CS_TERMINAL_RESTART)]
    #[command(after_long_help = help::CS_TERMINAL_RESTART_AFTER)]
    Restart {
        /// Restart every session with this tab name.
        #[arg(long = "tab-name")]
        tab_name: Option<String>,
        /// Restart every session in this group.
        #[arg(long = "tab-group")]
        tab_group: Option<String>,
        /// Run this command after restart instead of the original command.
        #[arg(long, value_name = "COMMAND")]
        command: Option<String>,
        /// Override a spawn environment entry; a key chan sets itself (CHAN,
        /// CHAN_TAB_NAME, CHAN_MCP_* and the like) is refused. Repeat for
        /// multiple entries.
        #[arg(long, value_name = "KEY=VALUE", value_parser = parse_terminal_env)]
        env: Vec<(String, String)>,
    },
    /// Close live terminal tabs, freeing their tab names
    #[command(long_about = help::CS_TERMINAL_CLOSE)]
    #[command(after_long_help = help::CS_TERMINAL_CLOSE_AFTER)]
    Close {
        /// Close every session with this tab name.
        #[arg(long = "tab-name")]
        tab_name: Option<String>,
        /// Close every session in this group.
        #[arg(long = "tab-group")]
        tab_group: Option<String>,
    },
    /// Dump one terminal tab's scrollback to stdout
    #[command(long_about = help::CS_TERMINAL_SCROLLBACK)]
    #[command(after_long_help = help::CS_TERMINAL_SCROLLBACK_AFTER)]
    Scrollback {
        /// Tab name of the session to read. Required; must match exactly
        /// one live session.
        #[arg(long = "tab-name", verbatim_doc_comment)]
        tab_name: String,
    },
    /// Ask the host a question and block until they answer
    #[command(long_about = help::CS_TERMINAL_SURVEY)]
    #[command(after_long_help = help::CS_TERMINAL_SURVEY_AFTER)]
    Survey {
        /// Raise the survey on the window owning this tab name.
        #[arg(long = "tab-name")]
        tab_name: Option<String>,
        /// Raise the survey on every window owning a tab in this group.
        #[arg(long = "tab-group")]
        tab_group: Option<String>,
        /// Optional heading shown above the body.
        #[arg(long)]
        title: Option<String>,
        /// An answer option (1..=4). Repeat for each: `--option A
        /// --option B`. The UI numbers them `[1]`..`[4]`.
        #[arg(long = "option", value_name = "LABEL", verbatim_doc_comment)]
        option: Vec<String>,
        /// Seconds to wait for the host's reply before giving up. On elapse the
        /// survey returns no answer, prints `no reply within <secs>s` to
        /// stderr, and exits 124 (the GNU `timeout` convention), so a caller
        /// can tell a timed-out survey from an answered or dismissed one.
        #[arg(long, value_name = "SECS", default_value_t = crate::wire::DEFAULT_SURVEY_TIMEOUT_SECS, verbatim_doc_comment)]
        timeout: u64,
        /// Read the markdown problem body from this process's stdin
        /// instead of the positional `body` (handy for multi-line bodies).
        #[arg(long, conflicts_with = "body", verbatim_doc_comment)]
        stdin: bool,
        /// The markdown problem body. Multiple words join with spaces.
        /// Omit only with `--stdin`.
        #[arg(num_args = 0.., verbatim_doc_comment)]
        body: Vec<String>,
    },
    /// Create, load and spawn a Team Work team of agent terminals
    #[command(infer_subcommands = true)]
    #[command(long_about = help::CS_TERMINAL_TEAM)]
    #[command(after_long_help = help::CS_TERMINAL_TEAM_AFTER)]
    Team {
        #[command(subcommand)]
        action: TeamAction,
    },
}

/// The `cs terminal team` subcommands. `new` takes the config to write
/// (a `--config <file>` path or `--stdin`); `load` takes only the existing
/// team's `dir`. Both accept `--script` to emit the paste-and-run bootstrap
/// instead of running the operation.
#[derive(Subcommand, Debug)]
pub enum TeamAction {
    /// Write a team from a config.toml, then spawn and poke its members
    #[command(long_about = help::CS_TERMINAL_TEAM_NEW)]
    #[command(after_long_help = help::CS_TERMINAL_TEAM_NEW_AFTER)]
    New {
        /// Workspace-relative team directory (the team lives at
        /// `{dir}/config.toml`).
        dir: String,
        /// Select the lead's pane and tab; default keeps the current focus.
        #[arg(long)]
        focus: bool,
        /// Path to the team config.toml to write. Omit with `--stdin`.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Read the team config.toml from this process's stdin instead of
        /// `--config`.
        #[arg(long, verbatim_doc_comment)]
        stdin: bool,
        /// Path to a brief Markdown file folded VERBATIM into the generated
        /// `bootstrap.md` (its own section after the Roster), so a round's
        /// custom operating instructions survive a normal `new`/regenerate.
        /// The CLI reads the file and sends its text; the server never sees the
        /// path. Omit for the generic bootstrap.
        #[arg(long, value_name = "FILE", verbatim_doc_comment)]
        brief: Option<PathBuf>,
        /// Turn the chan MCP env vars ON or OFF for the team's terminals
        /// (sets `mcp_env` in the written config.toml). Default when omitted:
        /// OFF, matching the config default - agents still reach `cs search`
        /// and friends with MCP env off. `on` opts the whole team in; `off`
        /// writes it explicitly. Overrides any `mcp_env` in the input config.
        #[arg(long = "mcp-env", value_name = "ON_OFF", verbatim_doc_comment)]
        mcp_env: Option<McpEnvToggle>,
        /// Stack the team as tabs in one pane, ignoring the config's member
        /// positions. Without it, a config whose members carry `position`
        /// entries lays the team out as a pane grid and needs the target
        /// window to hold a single pane.
        #[arg(long, verbatim_doc_comment)]
        tabs: bool,
        /// Emit the paste-and-run bootstrap shell script to stdout instead
        /// of writing the team. A pure preview: it mutates nothing.
        #[arg(long, verbatim_doc_comment)]
        #[arg(conflicts_with_all = ["window", "pane", "side", "tabs", "focus"])]
        script: bool,
        #[command(flatten)]
        destination: TabDestinationArgs,
    },
    /// Re-read a saved team's config.toml and spawn the team again
    #[command(long_about = help::CS_TERMINAL_TEAM_LOAD)]
    #[command(after_long_help = help::CS_TERMINAL_TEAM_LOAD_AFTER)]
    Load {
        /// Workspace-relative team directory to load.
        dir: String,
        /// Select the lead's pane and tab; default keeps the current focus.
        #[arg(long)]
        focus: bool,
        /// Stack the team as tabs in one pane, ignoring the config's member
        /// positions. Without it, a config whose members carry `position`
        /// entries lays the team out as a pane grid and needs the target
        /// window to hold a single pane.
        #[arg(long, verbatim_doc_comment)]
        tabs: bool,
        /// Emit the paste-and-run bootstrap shell script to stdout.
        #[arg(long, conflicts_with_all = ["window", "pane", "side", "tabs", "focus"])]
        script: bool,
        #[command(flatten)]
        destination: TabDestinationArgs,
    },
}

/// Dispatch a `cs <action>`; the embedding CLI supplies its offline manual
/// renderer because chan-shell cannot depend on the CLI that embeds it.
pub async fn dispatch(
    action: ShellAction,
    dump_skill: fn(DumpSkillArgs) -> Result<()>,
) -> Result<()> {
    match action {
        ShellAction::DumpSkill { args } => dump_skill(args),
        ShellAction::Open {
            path,
            destination,
            focus,
        } => {
            let env = destination.target_env()?;
            let placement = destination.destination();
            if let Some(link) = path.as_deref().filter(|p| p.starts_with(GRAPH_LINK_PREFIX)) {
                let message = send_control_request(
                    &env.control_socket,
                    ControlRequest::OpenGraphLink {
                        window_id: env.window_id,
                        link: link.to_string(),
                        focus,
                        destination: placement,
                    },
                )
                .await?;
                eprintln!("{message}");
                return Ok(());
            }
            // No path -> open the terminal's cwd in the browser.
            let abs = absolutize(path.map(PathBuf::from).unwrap_or(PathBuf::from(".")))?;
            let message = send_control_request(
                &env.control_socket,
                ControlRequest::OpenPath {
                    window_id: env.window_id,
                    path: abs,
                    focus,
                    destination: placement,
                },
            )
            .await?;
            eprintln!("{message}");
            Ok(())
        }
        ShellAction::Graph {
            path,
            destination,
            focus,
        } => {
            let env = destination.target_env()?;
            let abs = path.map(absolutize).transpose()?;
            let message = send_control_request(
                &env.control_socket,
                ControlRequest::OpenGraph {
                    window_id: env.window_id,
                    path: abs,
                    focus,
                    destination: destination.destination(),
                },
            )
            .await?;
            eprintln!("{message}");
            Ok(())
        }
        ShellAction::Dashboard {
            carousel_index,
            carousel_off,
            destination,
            focus,
        } => {
            let env = destination.target_env()?;
            let message = send_control_request(
                &env.control_socket,
                ControlRequest::OpenDashboard {
                    window_id: env.window_id,
                    carousel_index,
                    carousel_off,
                    focus,
                    destination: destination.destination(),
                },
            )
            .await?;
            eprintln!("{message}");
            Ok(())
        }
        ShellAction::Upload { path } => {
            let env = open_env()?;
            // PATH is required (`.` for the current dir). absolutize resolves it
            // against the CLI's cwd; the server selects the workspace root for
            // an in-root path and the shell uid's filesystem reach otherwise.
            let abs = absolutize(path)?;
            let message = send_control_request(
                &env.control_socket,
                ControlRequest::Upload {
                    window_id: env.window_id,
                    path: abs,
                },
            )
            .await?;
            eprintln!("{message}");
            Ok(())
        }
        ShellAction::Download { path } => {
            let env = open_env()?;
            let abs = absolutize(path)?;
            let message = send_control_request(
                &env.control_socket,
                ControlRequest::Download {
                    window_id: env.window_id,
                    path: abs,
                },
            )
            .await?;
            eprintln!("{message}");
            Ok(())
        }
        ShellAction::Tunnel { proto, specs } => cmd_shell_tunnel(proto, specs).await,
        ShellAction::Copy { mime, html } => cmd_shell_copy(mime, html).await,
        ShellAction::Paste { text, html, image } => cmd_shell_paste(text, html, image).await,
        ShellAction::Terminal { action } => cmd_shell_terminal(action).await,
        ShellAction::Window { action } => match action {
            WindowAction::List { json, pretty } => cmd_window_list(json, pretty).await,
            WindowAction::New { focus } => cmd_window_op(ControlRequest::WindowNew { focus }).await,
            WindowAction::Open { id } => cmd_window_op(ControlRequest::WindowOpen { id }).await,
            WindowAction::Rm { id, force } => {
                cmd_window_op(ControlRequest::WindowClose { id, force }).await
            }
            WindowAction::Hide { id } => cmd_window_op(ControlRequest::WindowHide { id }).await,
        },
        ShellAction::Session { action } => match action {
            SessionAction::List { json, pretty } => cmd_session_list(json, pretty).await,
            SessionAction::Info { id, json, pretty } => {
                let socket = control_socket_env()?;
                let raw = send_control_request(&socket, ControlRequest::SessionInfo { id }).await?;
                print_reply(
                    &raw,
                    json,
                    pretty,
                    "session info",
                    render_session_self_markdown,
                )
            }
            SessionAction::Detach { id } => {
                cmd_session_op(ControlRequest::SessionDetach { id }).await
            }
            SessionAction::SelfCmd {
                id,
                timeout,
                name,
                reset,
                json,
                pretty,
            } => cmd_session_self(id, timeout, name, reset, json, pretty).await,
            SessionAction::Handover {
                to,
                accept,
                reject,
                timeout,
            } => {
                let env = open_env()?;
                cmd_session_op(ControlRequest::SessionHandover {
                    window_id: env.window_id,
                    to,
                    accept,
                    reject,
                    timeout_secs: timeout,
                    cancel_on_eof: !accept && !reject,
                })
                .await
            }
            SessionAction::Takeover { force } => {
                let env = open_env()?;
                cmd_session_op(ControlRequest::SessionTakeover {
                    window_id: env.window_id,
                    force,
                })
                .await
            }
        },
        ShellAction::Export { path, format, out } => cmd_shell_export(path, format, out).await,
        ShellAction::Search {
            search,
            json,
            pretty,
        } => cmd_shell_search(search.to_request()?, json, pretty).await,
        ShellAction::Pane {
            tab_name,
            window,
            json,
            pretty,
            action,
        } => cmd_pane(window, tab_name, json, pretty, action).await,
    }
}

/// Print a control reply the way every JSON-answering `cs` command does:
/// `--json` is the server's bytes verbatim, `--json --pretty` re-indents
/// them through a `serde_json::Value` (keys are sorted because serde_json is
/// built without `preserve_order`), and the default is `render`'s markdown,
/// which ends its own output. `noun` names the reply in the parse and format
/// errors.
fn print_reply(
    raw: &str,
    json: bool,
    pretty: bool,
    noun: &str,
    render: impl FnOnce(&str) -> Result<String>,
) -> Result<()> {
    if !json {
        print!("{}", render(raw)?);
        return Ok(());
    }
    let value: Option<serde_json::Value> = if pretty {
        Some(serde_json::from_str(raw).with_context(|| format!("parsing {noun} JSON"))?)
    } else {
        None
    };
    print_json(raw, noun, value.as_ref())
}

/// The `--json` half of a reply: `Some(value)` is re-serialized (a typed
/// result keeps its field order; a `serde_json::Value` sorts its keys because
/// serde_json is built without `preserve_order`), and `None` prints the
/// server's bytes as they came. Both go to stdout so the output pipes
/// cleanly.
fn print_json<T: serde::Serialize>(raw: &str, noun: &str, pretty: Option<&T>) -> Result<()> {
    match pretty {
        Some(value) => {
            let text = serde_json::to_string_pretty(value)
                .with_context(|| format!("formatting {noun} JSON"))?;
            println!("{text}");
        }
        None => println!("{raw}"),
    }
    Ok(())
}

/// `cs window list`: fetch the library's authoritative window set (the same
/// `WindowRecord` feed the desktop watcher and launcher reconcile to) and
/// print it. Session-scoped like `cs terminal list`: needs only
/// $CHAN_CONTROL_SOCKET, no window id. A standalone `chan serve` has no
/// library and lists no windows.
async fn cmd_window_list(json: bool, pretty: bool) -> Result<()> {
    let socket = control_socket_env()?;
    let raw = send_control_request(&socket, ControlRequest::WindowList).await?;
    print_reply(
        &raw,
        json,
        pretty,
        "window list",
        render_window_list_markdown,
    )
}

/// `cs window <new|open|rm|hide>`: send a one-shot window-lifecycle
/// request and print the server's reply (the new window id for `new`, a
/// short confirmation otherwise). Session-scoped like `cs window list`:
/// needs only $CHAN_CONTROL_SOCKET, no window id. `rm` refuses a window hosted
/// here when it has live terminals unless `--force` is passed. A connected
/// devserver's window is removed without that local check.
async fn cmd_window_op(req: ControlRequest) -> Result<()> {
    let socket = control_socket_env()?;
    let is_new = matches!(req, ControlRequest::WindowNew { .. });
    let result = send_control_request(&socket, req).await;
    let message = if is_new {
        match classify_control_result(result)? {
            ControlOutcome::Replied(message) => message,
            ControlOutcome::TimedOut(message) => {
                eprintln!("{message}");
                std::process::exit(crate::exit_code::CONTROL_TIMEOUT);
            }
        }
    } else {
        result?
    };
    println!("{message}");
    Ok(())
}

/// Render the `cs window list` rows (library `WindowRecord`s:
/// `{window_id, library_id, kind, title, ordinal, label, connected, …}`) as
/// a markdown table. Titles are library-owned and auto-derived, the
/// machine-neutral end of the title a window shows elsewhere
/// (`chan Window 1`), and the cell adds the user's caption the way the
/// desktop's title does ([`crate::captioned_window_title`]), read from the
/// record's `label` as it is now; `--json` keeps the two fields apart.
/// `connected` means a live `/ws` socket is tagged with the window right
/// now. Every row in the set is a persisted library record, so `connected`
/// is the only status axis.
fn render_window_list_markdown(raw: &str) -> Result<String> {
    let value: serde_json::Value = serde_json::from_str(raw).context("parsing window list JSON")?;
    let rows = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("window list JSON is not an array"))?;
    if rows.is_empty() {
        return Ok("No windows.\n".to_string());
    }
    let mut out = String::from(
        "| window | library | kind | title | # | status |\n\
         | --- | --- | --- | --- | --- | --- |\n",
    );
    for row in rows {
        let id = row.get("window_id").and_then(|v| v.as_str()).unwrap_or("?");
        let library = row.get("library_id").and_then(|v| v.as_str()).unwrap_or("");
        let kind = row.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        // The caption is user text, so a `|` in it must not end the cell.
        let title = crate::captioned_window_title(
            row.get("title").and_then(|v| v.as_str()).unwrap_or(""),
            row.get("label").and_then(|v| v.as_str()).unwrap_or(""),
        )
        .replace('|', "\\|");
        let ordinal = row.get("ordinal").and_then(|v| v.as_u64()).unwrap_or(0);
        let connected = row
            .get("connected")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let status = if connected { "connected" } else { "offline" };
        out.push_str(&format!(
            "| {id} | {library} | {kind} | {title} | {ordinal} | {status} |\n"
        ));
    }
    Ok(out)
}

/// Fetch the library's client roster using only $CHAN_CONTROL_SOCKET.
async fn cmd_session_list(json: bool, pretty: bool) -> Result<()> {
    let socket = control_socket_env()?;
    let raw = send_control_request(&socket, ControlRequest::SessionList).await?;
    print_reply(
        &raw,
        json,
        pretty,
        "session list",
        render_session_list_markdown,
    )
}

/// `cs session <detach|handover|takeover>`: send a session command and print the
/// server's reply. A `handover` request BLOCKS here until the leader accepts /
/// rejects or the timeout elapses. The timeout reaches the caller as an
/// ordinary error (exit 1): nothing here downcasts it to the 124 exit.
async fn cmd_session_op(req: ControlRequest) -> Result<()> {
    let socket = control_socket_env()?;
    let held = matches!(
        &req,
        ControlRequest::SessionHandover {
            cancel_on_eof: true,
            ..
        }
    );
    let message = if held {
        send_control_request_held(&socket, req).await?
    } else {
        send_control_request(&socket, req).await?
    };
    println!("{message}");
    Ok(())
}

/// Render the client and its optional workspace participant as JSON or
/// Markdown. Naming and reset print a confirmation for each affected record.
async fn cmd_session_self(
    id: Option<String>,
    timeout: u64,
    name: Option<String>,
    reset: bool,
    json: bool,
    pretty: bool,
) -> Result<()> {
    let env = open_env()?;
    let is_query = name.is_none() && !reset;
    use std::io::IsTerminal;
    let identify = id.is_none() && std::io::stdin().is_terminal();
    let request = ControlRequest::SessionSelf {
        window_id: env.window_id,
        id,
        identify,
        timeout_secs: timeout,
        name,
        reset,
    };
    let raw = if identify {
        send_control_request_held(&env.control_socket, request).await?
    } else {
        send_control_request(&env.control_socket, request).await?
    };
    if !is_query {
        let value: serde_json::Value = serde_json::from_str(&raw)?;
        let client = format!(
            "session {} named {}",
            value["id"].as_str().unwrap_or("?"),
            value["name"].as_str().unwrap_or("?")
        );
        if let Some(participant) = value.get("participant").filter(|p| p.is_object()) {
            println!(
                "{client}; participant {} named {}",
                participant["window_id"].as_str().unwrap_or("?"),
                participant["name"].as_str().unwrap_or("?")
            );
        } else if value["tenant"] == "workspace" {
            println!("{client}; this workspace window has no joined participant");
        } else {
            println!("{client}; this standalone terminal window has no participant");
        }
        return Ok(());
    }
    print_reply(
        &raw,
        json,
        pretty,
        "session self",
        render_session_self_markdown,
    )
}

/// Render the library's client roster, with attachment counts visible without JSON.
fn render_session_list_markdown(raw: &str) -> Result<String> {
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(raw).context("parsing session list JSON")?;
    if rows.is_empty() {
        return Ok("No client sessions.\n".into());
    }
    let mut out = String::from(
        "| session | name | status | windows | terminals |\n| --- | --- | --- | --- | --- |\n",
    );
    for row in rows {
        let field = |key: &str| row[key].as_str().unwrap_or("?").replace('|', "\\|");
        let connections = row["connections"].as_array().cloned().unwrap_or_default();
        let windows: std::collections::BTreeSet<_> = connections
            .iter()
            .filter_map(|c| c["window_id"].as_str())
            .filter(|s| !s.is_empty())
            .collect();
        let terminals: std::collections::BTreeSet<_> = connections
            .iter()
            .filter_map(|c| c["terminal_id"].as_str())
            .collect();
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            field("id"),
            field("name"),
            field("status"),
            windows.len(),
            terminals.len()
        ));
    }
    Ok(out)
}

/// Render a client and its connections. A self response also includes the
/// calling window's participant or an absence described by its tenant kind.
/// The participant's wire `role` prints as `origin`: `local` for `leader`,
/// `gateway` for `follower`; `--json` keeps the wire field.
fn render_session_self_markdown(raw: &str) -> Result<String> {
    let value: serde_json::Value =
        serde_json::from_str(raw).context("parsing session info JSON")?;
    let mut out = String::from("| field | value |\n| --- | --- |\n");
    for key in [
        "id",
        "holder",
        "name",
        "status",
        "connected_at",
        "last_seen",
    ] {
        let v = &value[key];
        let text = v
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| v.to_string())
            .replace('|', "\\|");
        out.push_str(&format!("| {key} | {text} |\n"));
    }
    out.push_str("\n| window | kind | tenant | transport | terminal | grid |\n| --- | --- | --- | --- | --- | --- |\n");
    if let Some(connections) = value["connections"].as_array() {
        for c in connections {
            let field = |key: &str| c[key].as_str().unwrap_or("-").replace('|', "\\|");
            let grid = match (c["cols"].as_u64(), c["rows"].as_u64()) {
                (Some(cols), Some(rows)) => format!("{cols}x{rows}"),
                _ => "-".into(),
            };
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {grid} |\n",
                field("window_id"),
                field("kind"),
                field("tenant"),
                field("transport"),
                field("terminal_id")
            ));
        }
    }
    if let Some(participant) = value.get("participant") {
        if participant.is_null() {
            if value["tenant"] == "workspace" {
                out.push_str("\nThis workspace window has no joined participant.\n");
            } else {
                out.push_str("\nThis standalone terminal window has no participant.\n");
            }
        } else {
            out.push_str("\n| participant | value |\n| --- | --- |\n");
            for (row, key) in [
                ("window_id", "window_id"),
                ("name", "name"),
                ("origin", "role"),
                ("status", "status"),
                ("is_leader", "is_leader"),
                ("identity", "identity"),
            ] {
                if let Some(v) = participant.get(key) {
                    let text = v
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string());
                    // `role` is where the window connects from, not whether
                    // it leads (`is_leader`). A value this client does not
                    // know, from an older or newer server, prints as received.
                    let text = match (key, text.as_str()) {
                        ("role", "leader") => "local".to_owned(),
                        ("role", "follower") => "gateway".to_owned(),
                        _ => text,
                    };
                    out.push_str(&format!("| {row} | {} |\n", text.replace('|', "\\|")));
                }
            }
        }
    }
    Ok(out)
}

/// `cs export <path>`: render a workspace file to `format` in a live
/// renderer window (the SPA owns the format registry) and write the bytes
/// back into the workspace. The caller's live window takes precedence;
/// otherwise the server picks the latest live renderer. Blocks until it
/// replies, then prints the final workspace-relative output path.
async fn cmd_shell_export(path: String, format: String, out: Option<String>) -> Result<()> {
    let socket = control_socket_env()?;
    let session = send_control_request_streaming(
        &socket,
        ControlRequest::Export {
            session_id: std::env::var("CHAN_SESSION_ID")
                .ok()
                .filter(|id| !id.is_empty()),
            path,
            format,
            out,
            window_id: std::env::var("CHAN_WINDOW_ID")
                .ok()
                .filter(|id| !id.is_empty()),
            cancel_on_eof: true,
        },
    )
    .await?;
    if let Some(window_id) = &session.export_window_id {
        eprintln!("export rendered in window {window_id}");
    }
    println!("{}", session.ack);
    Ok(())
}

/// Run the shared retrieval/traversal contract on the live workspace tenant.
async fn cmd_shell_search(request: WorkspaceSearchRequest, json: bool, pretty: bool) -> Result<()> {
    let socket = control_socket_env()?;
    let raw = send_control_request(&socket, ControlRequest::WorkspaceSearch { request }).await?;
    let result: WorkspaceSearchResult =
        serde_json::from_str(&raw).context("parsing workspace search JSON")?;
    if json {
        print_json(&raw, "workspace search", pretty.then_some(&result))?;
    } else {
        print!("{}", render_workspace_search_markdown(&result));
    }
    anyhow::ensure!(
        result.errors.is_empty(),
        "workspace search completed with structured errors"
    );
    Ok(())
}

/// Render a workspace search result as Markdown: a recovery notice when the
/// workspace is recovering, then the content, entity, graph, warning and error
/// sections that have entries.
pub fn render_workspace_search_markdown(result: &WorkspaceSearchResult) -> String {
    let mut out = String::new();
    if matches!(result.readiness, WorkspaceReadiness::Recovering { .. }) {
        out.push_str("Workspace recovery is in progress; derived results are not ready.\n\n");
    }
    if !result.content_hits.is_empty() {
        out.push_str("## Content\n\n");
        for hit in &result.content_hits {
            if hit.heading.is_empty() {
                out.push_str(&format!("- {}:{}\n", hit.path, hit.start_line));
            } else {
                out.push_str(&format!(
                    "- {}:{} - {}\n",
                    hit.path, hit.start_line, hit.heading
                ));
            }
            if !hit.snippet.is_empty() {
                let flat = hit
                    .snippet
                    .replace('\n', " ")
                    .replace("<b>", "**")
                    .replace("</b>", "**");
                out.push_str(&format!("  {}\n", flat.trim()));
            }
        }
        out.push('\n');
    }
    if !result.entity_matches.is_empty() {
        out.push_str("## Entities\n\n");
        for entity in &result.entity_matches {
            out.push_str(&format!(
                "- {} `{}` ({})\n",
                selector_kind_name(entity.kind),
                entity.label,
                selector_text(&entity.selector)
            ));
        }
        out.push('\n');
    }
    if !result.nodes.is_empty() || !result.relationships.is_empty() {
        out.push_str("## Graph\n\n");
        for node in &result.nodes {
            out.push_str(&format!("- node `{}`\n", graph_node_id(node)));
        }
        for relationship in &result.relationships {
            out.push_str(&format!(
                "- `{}` -{}-> `{}`\n",
                relationship.source,
                relationship_kind_name(relationship.kind),
                relationship.target
            ));
        }
        out.push('\n');
    }
    if !result.warnings.is_empty() {
        out.push_str("## Warnings\n\n");
        for warning in &result.warnings {
            out.push_str(&format!("- {}\n", warning_message(warning)));
        }
        out.push('\n');
    }
    if !result.errors.is_empty() {
        out.push_str("## Errors\n\n");
        for error in &result.errors {
            out.push_str(&format!("- {}\n", error_message(error)));
        }
        out.push('\n');
    }
    if out.is_empty() {
        "No matches.\n".to_string()
    } else {
        out
    }
}

fn selector_kind_name(kind: WorkspaceSelectorKind) -> &'static str {
    match kind {
        WorkspaceSelectorKind::File => "file",
        WorkspaceSelectorKind::Directory => "directory",
        WorkspaceSelectorKind::Tag => "tag",
        WorkspaceSelectorKind::Mention => "mention",
        WorkspaceSelectorKind::Contact => "contact",
        WorkspaceSelectorKind::Language => "language",
    }
}

fn relationship_kind_name(kind: WorkspaceRelationshipKind) -> &'static str {
    match kind {
        WorkspaceRelationshipKind::Link => "link",
        WorkspaceRelationshipKind::Tag => "tag",
        WorkspaceRelationshipKind::Mention => "mention",
        WorkspaceRelationshipKind::Language => "language",
        WorkspaceRelationshipKind::Contains => "contains",
    }
}

fn selector_text(selector: &WorkspaceSelector) -> String {
    format!("{}:{}", selector_kind_name(selector.kind), selector.value)
}

fn graph_node_id(node: &chan_workspace::WorkspaceGraphNode) -> &str {
    match node {
        chan_workspace::WorkspaceGraphNode::File { id, .. }
        | chan_workspace::WorkspaceGraphNode::Directory { id, .. }
        | chan_workspace::WorkspaceGraphNode::Tag { id, .. }
        | chan_workspace::WorkspaceGraphNode::Mention { id, .. }
        | chan_workspace::WorkspaceGraphNode::Contact { id, .. }
        | chan_workspace::WorkspaceGraphNode::Language { id, .. } => id,
    }
}

fn warning_message(warning: &WorkspaceSearchWarning) -> &str {
    match warning {
        WorkspaceSearchWarning::LimitClamped { message, .. }
        | WorkspaceSearchWarning::ReportsDisabled { message }
        | WorkspaceSearchWarning::ReportsUnavailable { message }
        | WorkspaceSearchWarning::HybridUnavailable { message }
        | WorkspaceSearchWarning::MissingLinkTarget { message, .. } => message,
    }
}

fn error_message(error: &WorkspaceSearchError) -> &str {
    match error {
        WorkspaceSearchError::InvalidRequest { message }
        | WorkspaceSearchError::InvalidSelector { message, .. }
        | WorkspaceSearchError::SelectorNotFound { message, .. }
        | WorkspaceSearchError::AmbiguousSelector { message, .. }
        | WorkspaceSearchError::IndexNotReady { message }
        | WorkspaceSearchError::DomainUnavailable { message, .. } => message,
    }
}

/// The `(window_id, tab_name)` target a `cs pane` request carries. An
/// explicit `--tab-name` targets the window owning that tab (and needs no
/// $CHAN_WINDOW_ID); otherwise the caller's own window from $CHAN_WINDOW_ID.
/// Sending one or the other (never both) keeps the server's precedence
/// unambiguous; the server errors when neither resolves.
fn pane_target(
    window: Option<String>,
    tab_name: Option<String>,
) -> (Option<String>, Option<String>) {
    let trimmed = |s: String| {
        let s = s.trim().to_string();
        (!s.is_empty()).then_some(s)
    };
    match tab_name.and_then(trimmed) {
        Some(tab) => (None, Some(tab)),
        None => (
            window
                .and_then(trimmed)
                .or_else(|| std::env::var("CHAN_WINDOW_ID").ok().and_then(trimmed)),
            None,
        ),
    }
}

/// `cs pane`: inspect or drive the target window's tab/pane layout over the
/// control socket (the server pushes a `pane_query` / `pane_exec` to the SPA,
/// which replies). Bare = the layout report; a subcommand = a mutation. The
/// target is the caller's own window or `--tab-name`. Markdown by default;
/// `--json [--pretty]` for machine output. A close blocked by an unsaved or
/// only-copy file tab or a live terminal (without `--force`) exits non-zero.
async fn cmd_pane(
    window: Option<String>,
    tab_name: Option<String>,
    json: bool,
    pretty: bool,
    action: Option<PaneAction>,
) -> Result<()> {
    let socket = control_socket_env()?;
    let (window_id, tab_name) = pane_target(window, tab_name);
    let is_query = action
        .as_ref()
        .is_none_or(|action| matches!(action, PaneAction::List));
    let is_new = action
        .as_ref()
        .is_some_and(|action| matches!(action, PaneAction::New { .. } | PaneAction::Split { .. }));
    let request = match action {
        None | Some(PaneAction::List) => ControlRequest::PaneQuery {
            window_id,
            tab_name,
        },
        Some(action) => ControlRequest::PaneExec {
            window_id,
            tab_name,
            op: action.into_op(),
        },
    };
    let raw = send_control_request(&socket, request).await?;
    // With --json every action prints the reply (re-indented under --pretty);
    // without it a query renders the layout and a mutation is handled below.
    if json || is_query {
        print_reply(
            &raw,
            json,
            pretty,
            "pane reply",
            render_pane_layout_markdown,
        )?;
    } else if is_new {
        let value: serde_json::Value =
            serde_json::from_str(&raw).context("parsing pane new reply")?;
        if !value.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            print!("{}", render_pane_exec_markdown(&raw)?);
            anyhow::bail!("cs pane: the operation was blocked (see output above)");
        }
        let pane_id = value
            .get("paneId")
            .and_then(|value| value.as_str())
            .ok_or_else(|| anyhow::anyhow!("pane new reply missing `paneId`"))?;
        println!("{pane_id}");
    } else {
        print!("{}", render_pane_exec_markdown(&raw)?);
    }
    // An exec that was blocked (an unsaved or only-copy file tab, or a live
    // terminal, without --force) completed the round-trip but did not fully
    // apply; surface it as a non-zero exit so scripts can react. The detail
    // is already on stdout.
    if !is_query {
        let value: serde_json::Value =
            serde_json::from_str(&raw).context("parsing pane exec reply")?;
        if !value.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            anyhow::bail!("cs pane: the operation was blocked (see output above)");
        }
    }
    Ok(())
}

/// Render a `cs pane <exec>` result. Shape (the SPA builds it):
/// `{ ok, summary, blocked: [{ tab, reason }] }`. Prints the summary, then a
/// `blocked:` list when a close hit an unsaved or only-copy file tab or a
/// live terminal. Falls back to a bare `ok` / `blocked` line if the SPA
/// omitted a summary.
fn render_pane_exec_markdown(raw: &str) -> Result<String> {
    let value: serde_json::Value = serde_json::from_str(raw).context("parsing pane exec JSON")?;
    let ok = value.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut out = String::new();
    if let Some(summary) = value.get("summary").and_then(|v| v.as_str()) {
        if !summary.is_empty() {
            out.push_str(summary);
            out.push('\n');
        }
    }
    if let Some(blocked) = value.get("blocked").and_then(|v| v.as_array()) {
        if !blocked.is_empty() {
            out.push_str("blocked:\n");
            for b in blocked {
                let tab = b.get("tab").and_then(|v| v.as_str()).unwrap_or("?");
                let reason = b.get("reason").and_then(|v| v.as_str()).unwrap_or("?");
                out.push_str(&format!("  - {tab}: {reason}\n"));
            }
        }
    }
    if out.is_empty() {
        out.push_str(if ok { "ok\n" } else { "blocked\n" });
    }
    Ok(out)
}

/// Render the complete two-sided `cs pane list` snapshot as one markdown
/// table per pane. Each side is explicit, including an empty side.
fn render_pane_layout_markdown(raw: &str) -> Result<String> {
    let value: serde_json::Value = serde_json::from_str(raw).context("parsing pane layout JSON")?;
    let panes = value
        .get("panes")
        .and_then(|p| p.as_array())
        .ok_or_else(|| anyhow::anyhow!("pane layout JSON missing `panes`"))?;
    if panes.is_empty() {
        return Ok("No panes.\n".to_string());
    }
    let active_pane = value.get("activePaneId").and_then(|v| v.as_str());
    let str_field = |v: &serde_json::Value, key: &str| {
        v.get(key)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string()
    };
    let mut out = String::new();
    for pane in panes {
        let id = str_field(pane, "id");
        let is_active = pane
            .get("active")
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| active_pane == Some(id.as_str()));
        let active_side = pane
            .get("activeSide")
            .and_then(|value| value.as_str())
            .unwrap_or("a");
        let side_label = active_side.to_ascii_uppercase();
        match is_active {
            true => out.push_str(&format!("## pane {id} (active, side {side_label})\n\n")),
            false => out.push_str(&format!("## pane {id} (side {side_label})\n\n")),
        }
        let sides = pane
            .get("sides")
            .and_then(|value| value.as_object())
            .ok_or_else(|| anyhow::anyhow!("pane {id} layout JSON missing `sides`"))?;
        out.push_str("| side | tab | kind | title | flags |\n");
        out.push_str("| --- | --- | --- | --- | --- |\n");
        for side in ["a", "b"] {
            let side_value = sides
                .get(side)
                .ok_or_else(|| anyhow::anyhow!("pane {id} layout JSON missing side `{side}`"))?;
            let active_tab = side_value
                .get("activeTabId")
                .and_then(|value| value.as_str());
            let tabs = side_value
                .get("tabs")
                .and_then(|value| value.as_array())
                .ok_or_else(|| {
                    anyhow::anyhow!("pane {id} side {side} layout JSON missing `tabs`")
                })?;
            let side_label = side.to_ascii_uppercase();
            if tabs.is_empty() {
                out.push_str(&format!("| {side_label} | (empty) | | | |\n"));
                continue;
            }
            for tab in tabs {
                let tab_id = str_field(tab, "id");
                let kind = str_field(tab, "kind");
                let title = str_field(tab, "title");
                let is_active_tab = tab
                    .get("active")
                    .and_then(|value| value.as_bool())
                    .unwrap_or_else(|| active_tab == Some(tab_id.as_str()));
                let marker = if is_active_tab { "*" } else { "" };
                let mut flags: Vec<&str> = Vec::new();
                if tab
                    .get("dirty")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false)
                {
                    flags.push("dirty");
                }
                if tab
                    .get("live")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false)
                {
                    flags.push("live");
                }
                out.push_str(&format!(
                    "| {side_label} | {tab_id}{marker} | {kind} | {title} | {} |\n",
                    flags.join(", ")
                ));
            }
        }
        out.push('\n');
    }
    Ok(out)
}

/// `--proto` values for `cs tunnel`, parsed by hand because
/// [`chan_revtunnel::Proto`] is a wire type without a clap derive. The two
/// spellings match its serde rendering.
fn parse_tunnel_proto(value: &str) -> Result<Proto, String> {
    match value {
        "tcp" => Ok(Proto::Tcp),
        "udp" => Ok(Proto::Udp),
        other => Err(format!("unknown protocol {other:?}: expected tcp or udp")),
    }
}

/// One SPEC argument of `cs tunnel`, already expanded into the tunnels it
/// names: a range on either side reads as several, in port order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelSpecArg(Vec<TunnelSpec>);

/// The SPEC argument of `cs tunnel`, validated and expanded at parse time so
/// a typo fails locally with the spec parser's own message and no round-trip.
/// The proto stamped here is a placeholder: `--proto` is a separate flag,
/// applied by [`tunnel_request_specs`] in the dispatch arm.
fn parse_tunnel_spec_arg(value: &str) -> Result<TunnelSpecArg, String> {
    chan_revtunnel::parse_specs(value, Proto::Tcp)
        .map(TunnelSpecArg)
        .map_err(|err| err.to_string())
}

/// Combine the `--proto` flag with the parsed SPECs into the one list the
/// request carries, refusing what no end implements yet and a desktop
/// listener named twice. Runs before the environment lookup so `--proto udp`
/// and a repeated listener name the real blocker even outside a chan
/// terminal.
fn tunnel_request_specs(proto: Proto, specs: Vec<TunnelSpecArg>) -> Result<Vec<TunnelSpec>> {
    if proto == Proto::Udp {
        anyhow::bail!("udp tunnels are not implemented yet; only --proto tcp forwards");
    }
    let specs: Vec<TunnelSpec> = specs
        .into_iter()
        .flat_map(|TunnelSpecArg(specs)| specs)
        .map(|spec| TunnelSpec { proto, ..spec })
        .collect();
    if let Some(repeated) = chan_revtunnel::spec::duplicate_listener(&specs) {
        anyhow::bail!(
            "desktop listener {} is named twice; give each spec its own desktop port, \
             or 0 to let the OS pick one",
            chan_revtunnel::spec::render_authority(repeated.bind_addr, repeated.desktop_port)
        );
    }
    Ok(specs)
}

/// Warn, once per address, when specs bind a non-loopback interface on the
/// machine viewing the window: everything that can reach that interface
/// reaches the forwarded devserver ports, and there is no gate on the
/// listeners. A phone app refuses such a bind outright.
fn warn_non_loopback_tunnel_binds(specs: &[TunnelSpec]) {
    let mut warned = Vec::new();
    for spec in specs.iter().filter(|spec| !spec.is_loopback_bind()) {
        if warned.contains(&spec.bind_addr) {
            continue;
        }
        warned.push(spec.bind_addr);
        let same_address = specs
            .iter()
            .filter(|other| other.bind_addr == spec.bind_addr);
        let ports = |ports: Vec<String>| ports.join(", ");
        eprintln!(
            "WARNING: binding {} on port{} {} exposes the tunnel on a non-loopback \
             interface of the machine viewing this window; anything that reaches \
             it reaches port{} {} on this host. Omit the bind address to keep the \
             listener on loopback; a phone app refuses any address but 127.0.0.1.",
            spec.bind_addr,
            if specs.len() > 1 { "s" } else { "" },
            ports(
                same_address
                    .clone()
                    .map(|other| other.desktop_port.to_string())
                    .collect()
            ),
            if specs.len() > 1 { "s" } else { "" },
            ports(
                same_address
                    .map(|other| other.devserver_port.to_string())
                    .collect()
            ),
        );
    }
}

/// `cs tunnel`: ask the desktop viewing this window to listen on ports of its
/// machine and forward each connection back to a port on this host (the
/// `ssh -R` shape), every spec of the command as one group. Unlike every
/// other command, the control connection IS the group's lifetime: the
/// request line goes out without a half-close, the ack comes back when the
/// desktop reports every listener, and the function then blocks until the
/// tunnels die (a second response line) or this process does (Ctrl-C closes
/// the socket, which is the teardown signal -- no handler needed).
async fn cmd_shell_tunnel(proto: Proto, specs: Vec<TunnelSpecArg>) -> Result<()> {
    let specs = tunnel_request_specs(proto, specs)?;
    let env = open_env()?;
    warn_non_loopback_tunnel_binds(&specs);
    let request = ControlRequest::Tunnel {
        session_id: std::env::var("CHAN_SESSION_ID")
            .ok()
            .filter(|id| !id.is_empty()),
        window_id: env.window_id,
        proto,
        specs: specs
            .iter()
            .map(|spec| crate::wire::TunnelSpecRequest {
                bind_addr: spec.bind_addr.to_string(),
                desktop_port: spec.desktop_port,
                devserver_port: spec.devserver_port,
            })
            .collect(),
    };
    let session = match send_control_request_streaming(&env.control_socket, request).await {
        Ok(session) => session,
        // Nothing acknowledged the tunnels within the server's ready window:
        // the elapsed notice goes to stderr and the CLI exits 124, like the
        // other bounded blocking commands. stderr is unbuffered, so the
        // line lands before the hard exit skips the runtime shutdown.
        Err(err) => match err.downcast::<crate::exit_code::ControlTimeout>() {
            Ok(timeout) => {
                eprintln!("{}", timeout.message);
                std::process::exit(crate::exit_code::CONTROL_TIMEOUT);
            }
            Err(other) => return Err(other),
        },
    };
    // One ack line per tunnel, the last followed by the hint.
    eprintln!("{} (Ctrl-C to stop)", session.ack);
    session.wait().await
}

/// How long a clipboard round-trip stays silent before `cs` prints the
/// waiting notice. The window may be showing a Paste request card that nobody
/// has clicked yet; without a notice the CLI looks wedged for the whole 30s
/// server-side reply bound.
const CLIPBOARD_WAIT_NOTICE_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

/// Round-trip a clipboard control request, printing ONE stderr notice if no
/// reply arrived within [`CLIPBOARD_WAIT_NOTICE_DELAY`], then keep waiting
/// (the server bounds the whole trip at 30s). The notice points at the window,
/// which is where the answer comes from on every path (a Paste request card,
/// a browser permission prompt, or the native clipboard backend), so a
/// blocking `cs paste` / `cs copy` is self-explaining instead of silent.
async fn send_clipboard_request(
    socket: &crate::control::EnvControlSocket,
    request: ControlRequest,
) -> Result<String> {
    let round_trip = send_control_request(socket, request);
    tokio::pin!(round_trip);
    match tokio::time::timeout(CLIPBOARD_WAIT_NOTICE_DELAY, &mut round_trip).await {
        Ok(result) => result,
        Err(_still_waiting) => {
            eprintln!(
                "waiting for the window's clipboard (check the Chan window for a Paste \
                 request; Ctrl-C to cancel)"
            );
            round_trip.await
        }
    }
}

/// Unwrap a clipboard round-trip result: a reply passes through; an elapsed
/// reply window prints the server's hint to stderr and exits
/// [`crate::exit_code::CONTROL_TIMEOUT`] (124), so a script can tell an
/// unanswered permission prompt from a real clipboard failure (exit 1).
/// stderr is unbuffered, so the line lands before the hard exit skips the
/// runtime shutdown.
fn clipboard_reply_or_timeout_exit(result: Result<String>) -> Result<String> {
    match classify_control_result(result)? {
        ControlOutcome::Replied(message) => Ok(message),
        ControlOutcome::TimedOut(message) => {
            eprintln!("{message}");
            std::process::exit(crate::exit_code::CONTROL_TIMEOUT);
        }
    }
}

/// `cs copy`: read all of stdin and push it onto the window's clipboard. The
/// bytes ride a base64 string on the control socket (a JSON envelope), so an
/// image and text share one path. `--html` maps to `--mime text/html`;
/// otherwise the server sniffs the content type from the bytes.
async fn cmd_shell_copy(mime: Option<String>, html: bool) -> Result<()> {
    let env = open_env()?;
    let mut buf = Vec::new();
    {
        use std::io::Read;
        // Bound the read: the clipboard is for modest content, so cap it (and
        // read one byte past the cap to detect an oversized input) instead of
        // buffering an unbounded stdin -- `cs copy < /dev/zero` never EOFs.
        std::io::stdin()
            .take(MAX_CLIPBOARD_BYTES as u64 + 1)
            .read_to_end(&mut buf)
            .context("reading stdin for cs copy")?;
    }
    if buf.is_empty() {
        anyhow::bail!("nothing on stdin to copy");
    }
    if buf.len() > MAX_CLIPBOARD_BYTES {
        anyhow::bail!(
            "clipboard payload too large (max {} MB)",
            MAX_CLIPBOARD_BYTES / (1024 * 1024)
        );
    }
    let mime = if html {
        Some("text/html".to_string())
    } else {
        mime
    };
    let data_b64 = base64::engine::general_purpose::STANDARD.encode(&buf);
    let result = send_clipboard_request(
        &env.control_socket,
        ControlRequest::ClipboardCopy {
            window_id: env.window_id,
            data_b64,
            mime,
        },
    )
    .await;
    let message = clipboard_reply_or_timeout_exit(result)?;
    eprintln!("{message}");
    Ok(())
}

/// The `{ mime, data_b64 }` reply the SPA sends back for `cs paste`, delivered
/// as JSON in the control response `message`. `data_b64` is base64 of the raw
/// clipboard bytes, which the CLI writes verbatim to stdout.
#[derive(serde::Deserialize)]
struct ClipboardPasteReply {
    mime: String,
    data_b64: String,
}

/// `cs paste`: read the window's clipboard to stdout. The server replies with
/// a `{ mime, data_b64 }` JSON line; decode the base64 and write the RAW bytes
/// to stdout (so `cs paste > file.png` yields the real asset), reporting the
/// emitted MIME on stderr.
async fn cmd_shell_paste(text: bool, html: bool, image: bool) -> Result<()> {
    let env = open_env()?;
    // clap marks the three flags mutually exclusive, so at most one is set.
    let prefer = if text {
        PastePrefer::Text
    } else if html {
        PastePrefer::Html
    } else if image {
        PastePrefer::Image
    } else {
        PastePrefer::Auto
    };
    let result = send_clipboard_request(
        &env.control_socket,
        ControlRequest::ClipboardPaste {
            window_id: env.window_id,
            prefer,
        },
    )
    .await;
    let message = clipboard_reply_or_timeout_exit(result)?;
    let reply: ClipboardPasteReply =
        serde_json::from_str(&message).context("decoding clipboard paste reply")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(reply.data_b64.as_bytes())
        .context("decoding clipboard base64")?;
    {
        use std::io::Write;
        std::io::stdout()
            .write_all(&bytes)
            .context("writing clipboard bytes to stdout")?;
    }
    // The MIME goes to stderr so it never pollutes a `> file` redirect.
    eprintln!("{}", reply.mime);
    Ok(())
}

fn validate_terminal_write_data(data: String) -> Result<String> {
    if data.len() > MAX_TERMINAL_WRITE_BYTES {
        anyhow::bail!(
            "terminal write payload too large (max {MAX_TERMINAL_WRITE_BYTES} bytes); \
             write the content to a file and send its path"
        );
    }
    Ok(data)
}

fn read_terminal_write_stdin(reader: impl std::io::Read) -> Result<String> {
    use std::io::Read;

    let mut buf = Vec::new();
    reader
        .take(MAX_TERMINAL_WRITE_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .context("reading stdin for cs terminal write")?;
    if buf.len() > MAX_TERMINAL_WRITE_BYTES {
        anyhow::bail!(
            "terminal write payload too large (max {MAX_TERMINAL_WRITE_BYTES} bytes); \
             write the content to a file and send its path"
        );
    }
    String::from_utf8(buf).context("stdin must be UTF-8 for cs terminal write")
}

async fn cmd_shell_terminal(action: TerminalAction) -> Result<()> {
    match action {
        TerminalAction::Status {
            state,
            kind,
            progress,
            app,
            id,
            title,
            msg,
            sleep,
        } => {
            crate::program_status::emit(&crate::program_status::Fields {
                state: &state,
                kind: kind.as_deref(),
                progress: progress.as_deref(),
                app: app.as_deref(),
                id: id.as_deref(),
                title: title.as_deref(),
                msg: msg.as_deref(),
            })
            .await?;
            if sleep != 0 {
                tokio::time::sleep(std::time::Duration::from_secs(sleep)).await;
            }
            Ok(())
        }
        TerminalAction::New {
            path,
            focus,
            tab_name,
            tab_group,
            command,
            env: spawn_env,
            destination,
        } => {
            let env = destination.target_env()?;
            let abs = path.map(absolutize).transpose()?;
            let message = send_control_request(
                &env.control_socket,
                ControlRequest::OpenTermNew {
                    window_id: env.window_id,
                    path: abs,
                    focus,
                    tab_name,
                    tab_group,
                    command,
                    env: spawn_env.into_iter().collect::<BTreeMap<_, _>>(),
                    destination: destination.destination(),
                },
            )
            .await?;
            eprintln!("{message}");
            Ok(())
        }
        TerminalAction::Write {
            cmd,
            stdin,
            submit,
            tab_name,
            tab_group,
        } => {
            if tab_name.is_none() && tab_group.is_none() {
                anyhow::bail!("cs terminal write needs --tab-name and/or --tab-group");
            }
            // Raw bytes, no implicit newline. --stdin reads at most one byte
            // beyond the logical-message cap so it can refuse, never truncate,
            // oversized input. Terminal input is UTF-8 text.
            let data = if stdin {
                read_terminal_write_stdin(std::io::stdin())?
            } else {
                validate_terminal_write_data(cmd.ok_or_else(|| {
                    anyhow::anyhow!("cs terminal write needs a command or --stdin")
                })?)?
            };
            // The wire carries only the request: whether to submit, plus the
            // agent this sender named (for the server's divergence note). The
            // server derives each matched session's real agent and resolves
            // the chord template in ITS environment, so a CHAN_SUBMIT_<AGENT>
            // override must live server-side, not in this process.
            let socket = control_socket_env()?;
            let result = send_control_request(
                &socket,
                ControlRequest::TermWrite {
                    tab_name,
                    tab_group,
                    data,
                    submit: submit.map(TermWriteSubmit::Agent),
                },
            )
            .await;
            let outcome = classify_term_write_result(result)?;
            eprintln!("{}", outcome.message());
            let exit_code = outcome.exit_code();
            if exit_code != 0 {
                std::process::exit(exit_code);
            }
            Ok(())
        }
        TerminalAction::List { json, pretty } => {
            let socket = control_socket_env()?;
            let raw = send_control_request(&socket, ControlRequest::TermList).await?;
            print_reply(
                &raw,
                json,
                pretty,
                "terminal list",
                render_terminal_list_markdown,
            )
        }
        TerminalAction::Restart {
            tab_name,
            tab_group,
            command,
            env,
        } => {
            if tab_name.is_none() && tab_group.is_none() {
                anyhow::bail!("cs terminal restart needs --tab-name and/or --tab-group");
            }
            let socket = control_socket_env()?;
            let message = send_control_request(
                &socket,
                ControlRequest::TermRestart {
                    tab_name,
                    tab_group,
                    command,
                    env: env.into_iter().collect(),
                },
            )
            .await?;
            eprintln!("{message}");
            Ok(())
        }
        TerminalAction::Close {
            tab_name,
            tab_group,
        } => {
            if tab_name.is_none() && tab_group.is_none() {
                anyhow::bail!("cs terminal close needs --tab-name and/or --tab-group");
            }
            let socket = control_socket_env()?;
            let message = send_control_request(
                &socket,
                ControlRequest::TermClose {
                    tab_name,
                    tab_group,
                },
            )
            .await?;
            eprintln!("{message}");
            Ok(())
        }
        TerminalAction::Scrollback { tab_name } => {
            let socket = control_socket_env()?;
            let raw =
                send_control_request(&socket, ControlRequest::TermScrollback { tab_name }).await?;
            // The scrollback is the captured artifact, so it goes to stdout
            // (pipes cleanly into a file or a pager). No trailing newline is
            // added: the ring already carries the session's own line breaks.
            print!("{raw}");
            Ok(())
        }
        TerminalAction::Survey {
            tab_name,
            tab_group,
            title,
            option,
            timeout,
            stdin,
            body,
        } => {
            cmd_shell_survey(SurveyArgs {
                tab_name,
                tab_group,
                title,
                option,
                timeout_secs: timeout,
                stdin,
                body,
            })
            .await
        }
        TerminalAction::Team { action } => cmd_shell_team(action).await,
    }
}

/// `cs terminal team new|load`: round-trip a [`ControlRequest::TerminalTeam`]
/// so the server owns the parse / validate / write / bootstrap generation
/// (the same path the `/api/team-config` route uses). `new` reads the input
/// config.toml from `--config <file>` or `--stdin`; `load` carries no
/// config. With `--script` the server returns the paste-and-run bootstrap
/// script, which prints to STDOUT (the captured artifact); otherwise the
/// one-line ack/summary goes to stderr like the other queueing commands.
async fn cmd_shell_team(action: TeamAction) -> Result<()> {
    let socket = control_socket_env()?;
    // The caller's window, when run from a chan terminal that owns one, so
    // the server binds each spawned agent session to it ($CHAN_WINDOW_ID
    // flows to the agents, like a regular SPA terminal). A windowless caller
    // (a native terminal) omits it and the agents spawn unbound.
    let window_id = std::env::var("CHAN_WINDOW_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let (request, script) = match action {
        TeamAction::New {
            dir,
            focus,
            config,
            stdin,
            brief,
            mcp_env,
            tabs,
            script,
            destination,
        } => {
            let target_window = destination.window.clone().or_else(|| window_id.clone());
            anyhow::ensure!(
                destination.destination().is_none() || target_window.is_some(),
                "--pane/--side needs --window or $CHAN_WINDOW_ID"
            );
            let mut config_toml = read_team_config_input(config, stdin)?;
            // --mcp-env overrides the input config's `mcp_env` (or adds it).
            // Omitted -> leave the config as-is (server's serde default is OFF).
            if let Some(toggle) = mcp_env {
                config_toml = set_team_mcp_env(&config_toml, toggle.as_bool())?;
            }
            // Read the brief file CLIENT-side into text; the server has no
            // access to the caller's filesystem (same reason config travels as
            // text). Absent -> None, the generic bootstrap.
            let brief_content = read_brief_input(brief)?;
            (
                ControlRequest::TerminalTeam {
                    focus,
                    dir: resolve_team_dir(&dir)?,
                    op: TeamOp::New,
                    config_toml: Some(config_toml),
                    brief_content,
                    script,
                    window_id: target_window,
                    destination: destination.destination(),
                    tabs,
                },
                script,
            )
        }
        TeamAction::Load {
            dir,
            focus,
            tabs,
            script,
            destination,
        } => {
            let target_window = destination.window.clone().or(window_id);
            anyhow::ensure!(
                destination.destination().is_none() || target_window.is_some(),
                "--pane/--side needs --window or $CHAN_WINDOW_ID"
            );
            (
                ControlRequest::TerminalTeam {
                    focus,
                    dir: resolve_team_dir(&dir)?,
                    op: TeamOp::Load,
                    config_toml: None,
                    // Load never regenerates the bootstrap, so a brief is moot.
                    brief_content: None,
                    script,
                    window_id: target_window,
                    destination: destination.destination(),
                    tabs,
                },
                script,
            )
        }
    };
    let message = send_control_request(&socket, request).await?;
    if script {
        // The script is the result the caller captures, so it goes to
        // stdout (pipes cleanly into a file), matching `cs terminal survey`.
        println!("{message}");
    } else {
        eprintln!("{message}");
    }
    Ok(())
}

/// Read the optional `cs terminal team new --brief <file>` into text. The
/// server has no access to the caller's filesystem, so the CLI reads the file
/// and sends its CONTENT (the same reason the config travels as text). `None`
/// when `--brief` was omitted -> the generic bootstrap.
fn read_brief_input(brief: Option<PathBuf>) -> Result<Option<String>> {
    match brief {
        None => Ok(None),
        Some(path) => {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading team brief {}", path.display()))?;
            Ok(Some(text))
        }
    }
}

/// Resolve the `cs terminal team new` config.toml input from `--config
/// <file>` XOR `--stdin`. Bails with a clear message if both or neither is
/// given, mirroring the `cs terminal write` / `survey` body precedence.
fn read_team_config_input(config: Option<PathBuf>, stdin: bool) -> Result<String> {
    match (config, stdin) {
        (Some(_), true) => {
            anyhow::bail!("pass either --config <file> or --stdin, not both")
        }
        (Some(path), false) => std::fs::read_to_string(&path)
            .with_context(|| format!("reading team config {}", path.display())),
        (None, true) => {
            use std::io::Read;
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("reading team config from stdin")?;
            Ok(buf)
        }
        (None, false) => {
            anyhow::bail!("cs terminal team new needs a config: --config <file> or --stdin")
        }
    }
}

/// Set the top-level `mcp_env` key in a team config TOML string, so
/// `cs terminal team new --mcp-env on|off` overrides whatever the input config
/// had (or adds it when absent). The server re-parses + regenerates
/// config.toml from this, so the only requirement is a valid TOML document
/// with `mcp_env` at the root (before the `[[members]]` tables). Parsing +
/// re-serializing via `toml` keeps the key at the document root regardless of
/// where the input put its tables, which a naive string append cannot.
fn set_team_mcp_env(config_toml: &str, value: bool) -> Result<String> {
    let mut doc: toml::Table = config_toml
        .parse()
        .context("parsing team config TOML to apply --mcp-env")?;
    doc.insert("mcp_env".to_string(), toml::Value::Boolean(value));
    toml::to_string(&doc).context("re-serializing team config after --mcp-env")
}

/// Resolve a user-typed `cs terminal team` dir to a WORKSPACE-relative dir,
/// against the caller's current directory. `cs` runs inside a chan terminal,
/// so `$CHAN_WORKSPACE_PATH` names the served workspace root and the process
/// cwd locates the caller within it. This gives `team new` / `team load` the
/// same cwd-awareness as `cs open` (a bare name, `.`, a relative path, or an
/// absolute path under the workspace all resolve) while keeping the wire
/// `dir` workspace-relative, so the server, the `--script` generator, and the
/// `/api/team-config` route stay unchanged. The env lookups live here; the
/// pure resolution is [`resolve_team_dir_in`] (the `open_env_from` split).
fn resolve_team_dir(dir: &str) -> Result<String> {
    let workspace = std::env::var("CHAN_WORKSPACE_PATH").ok();
    let cwd = std::env::current_dir().context("resolving current directory")?;
    resolve_team_dir_in(dir, workspace.as_deref(), &cwd)
}

/// The pure dir resolution: anchor `dir` to `workspace` (the served root)
/// via `cwd`. Resolution is LEXICAL (the target is never canonicalized) so a
/// `team new` dir that does not exist yet still resolves; `cwd` and the
/// workspace root, which do exist, ARE canonicalized so a symlinked prefix
/// (macOS `/tmp` -> `/private/tmp`) does not break the prefix match. With no
/// `workspace` (running outside a chan terminal, where the control socket is
/// missing too), the dir passes through unchanged, preserving the prior
/// workspace-relative contract.
fn resolve_team_dir_in(dir: &str, workspace: Option<&str>, cwd: &Path) -> Result<String> {
    let trimmed = dir.trim();
    if trimmed.is_empty() {
        anyhow::bail!("team directory is required");
    }
    let Some(workspace) = workspace.map(str::trim).filter(|w| !w.is_empty()) else {
        return Ok(trimmed.to_string());
    };
    let ws_root = canonical_or(Path::new(workspace));
    let input = Path::new(trimmed);
    // An absolute input stands on its own; a relative one (including ".")
    // joins the caller's cwd.
    let abs = if input.is_absolute() {
        input.to_path_buf()
    } else {
        canonical_or(cwd).join(input)
    };
    let normalized = chan_workspace::paths::lexical_normalize(&abs);
    let rel = normalized.strip_prefix(&ws_root).map_err(|_| {
        anyhow::anyhow!(
            "team directory {trimmed:?} is outside the workspace ({})",
            ws_root.display()
        )
    })?;
    let rel = path_to_posix(rel);
    if rel.is_empty() {
        anyhow::bail!("team directory resolves to the workspace root; name a subdirectory");
    }
    Ok(rel)
}

/// Canonicalize `path`, falling back to the path verbatim when it cannot be
/// resolved (e.g. it does not exist). Used on the cwd + workspace root, which
/// normally exist, so the fallback is just defensive. Strips the Windows
/// `\\?\` prefix so the outside-the-workspace refusal prints a plain path.
fn canonical_or(path: &Path) -> PathBuf {
    chan_workspace::paths::canonicalize_normalized(path)
}

/// Join a relative path's `Normal` components with `/` for the workspace-
/// relative wire string. Mirrors the server's `path_to_posix`; defined here
/// so the CLI does not depend on a server-private helper.
fn path_to_posix(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The parsed `cs terminal survey` arguments, grouped so the dispatch does
/// not pass a long positional parameter list around.
struct SurveyArgs {
    tab_name: Option<String>,
    tab_group: Option<String>,
    title: Option<String>,
    option: Vec<String>,
    timeout_secs: u64,
    stdin: bool,
    body: Vec<String>,
}

/// `cs terminal survey`: build a [`SurveySpec`] and round-trip a BLOCKING
/// [`ControlRequest::TermSurvey`]. The server holds the connection open
/// until the user answers, so this call blocks; the reply (the chosen
/// option label, or the follow-up / dismiss line) goes to stdout so it
/// pipes cleanly, matching the "the tool returns that option" contract.
async fn cmd_shell_survey(args: SurveyArgs) -> Result<()> {
    let SurveyArgs {
        tab_name,
        tab_group,
        title,
        option,
        timeout_secs,
        stdin,
        body,
    } = args;

    if tab_name.is_none() && tab_group.is_none() {
        anyhow::bail!("cs terminal survey needs --tab-name and/or --tab-group");
    }
    // The contract caps options at 1..=4 (the UI numbers them [1]..[4]).
    if option.is_empty() || option.len() > 4 {
        anyhow::bail!(
            "cs terminal survey needs 1..=4 --option values (got {})",
            option.len()
        );
    }
    // Body comes from stdin (multi-line bodies) or the positional words.
    let body_markdown = if stdin {
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("reading survey body from stdin")?;
        buf
    } else {
        body.join(" ")
    };
    if body_markdown.trim().is_empty() {
        anyhow::bail!("cs terminal survey needs a markdown body (positional words or --stdin)");
    }
    let spec = SurveySpec {
        // Server-minted; left empty here (see SurveySpec docs).
        survey_id: String::new(),
        title,
        body_markdown,
        options: option,
    };
    let socket = control_socket_env()?;
    let result = send_control_request_held(
        &socket,
        ControlRequest::TermSurvey {
            session_id: std::env::var("CHAN_SESSION_ID")
                .ok()
                .filter(|id| !id.is_empty()),
            tab_name,
            tab_group,
            spec,
            timeout_secs,
            cancel_on_eof: true,
        },
    )
    .await;
    match classify_control_result(result)? {
        // The reply is the result the caller wants captured, so it goes to
        // stdout (unlike the queued-request acks the other commands eprintln).
        ControlOutcome::Replied(message) => {
            println!("{message}");
            Ok(())
        }
        // No answer within `--timeout`: the notice goes to STDERR so stdout
        // stays empty for a `$(cs terminal survey ...)` capture, and exit 124
        // lets a script branch on the timeout. stderr is unbuffered, so the
        // line lands before the hard exit skips the runtime shutdown.
        ControlOutcome::TimedOut(message) => {
            eprintln!("{message}");
            std::process::exit(crate::exit_code::CONTROL_TIMEOUT);
        }
    }
}

/// The typed result of `cs terminal write`. Both outcomes carry the server's
/// acknowledgement because enqueue already succeeded; only
/// [`TermWriteControlOutcome::SubmitRefused`] maps to a failure exit.
#[derive(Debug)]
enum TermWriteControlOutcome {
    Queued(String),
    SubmitRefused(String),
}

impl TermWriteControlOutcome {
    fn message(&self) -> &str {
        match self {
            Self::Queued(message) | Self::SubmitRefused(message) => message,
        }
    }

    fn exit_code(&self) -> i32 {
        match self {
            Self::Queued(_) => 0,
            Self::SubmitRefused(_) => crate::exit_code::SUBMIT_REFUSED,
        }
    }
}

/// Classify a terminal-write control result without parsing its
/// human-readable acknowledgement. Other control errors retain the generic
/// exit-1 path.
fn classify_term_write_result(result: Result<String>) -> Result<TermWriteControlOutcome> {
    match result {
        Ok(message) => Ok(TermWriteControlOutcome::Queued(message)),
        Err(err) => match err.downcast::<crate::exit_code::ControlSubmitRefused>() {
            Ok(refusal) => Ok(TermWriteControlOutcome::SubmitRefused(refusal.message)),
            Err(other) => Err(other),
        },
    }
}

/// The terminal outcome of a bounded blocking control round-trip
/// (`cs terminal survey`, `cs copy`, `cs paste`, `cs window new`). Split from
/// the commands so the print-stream + exit-code decision is unit-testable
/// without a live server or a `process::exit`.
#[derive(Debug)]
enum ControlOutcome {
    /// The server replied: the message is the command's normal payload
    /// (a survey answer line, a clipboard reply, a window id) and the process
    /// exits 0.
    Replied(String),
    /// The reply window elapsed: the message is printed to stderr and the
    /// process exits [`crate::exit_code::CONTROL_TIMEOUT`] (124).
    TimedOut(String),
}

/// Classify a [`send_control_request`] result for a bounded blocking command:
/// a plain reply is [`ControlOutcome::Replied`]; the typed timeout error
/// ([`crate::exit_code::ControlTimeout`], from a `ControlResponse::Timeout`)
/// becomes [`ControlOutcome::TimedOut`]; any other error propagates (exit 1).
fn classify_control_result(result: Result<String>) -> Result<ControlOutcome> {
    match result {
        Ok(message) => Ok(ControlOutcome::Replied(message)),
        Err(err) => match err.downcast::<crate::exit_code::ControlTimeout>() {
            Ok(timeout) => Ok(ControlOutcome::TimedOut(timeout.message)),
            Err(other) => Err(other),
        },
    }
}

fn terminal_program_cell(session: &serde_json::Value) -> String {
    let Some(records) = session["program_status"]["records"].as_array() else {
        return "-".into();
    };
    // Only the protocol's fixed words and bounded numbers belong in a table.
    // Free text remains in JSON, where another program's text is identified.
    let winner = records
        .iter()
        .filter_map(|record| {
            let state = record["state"].as_str()?;
            let rank = match state {
                "blocked" => 5,
                "error" => 4,
                "done" => 3,
                "working" => 2,
                "idle" => 1,
                _ => return None,
            };
            Some((
                rank,
                record["update_order"].as_u64().unwrap_or(0),
                state,
                record,
            ))
        })
        .max_by_key(|(rank, order, _, _)| (*rank, *order));
    let Some((_, _, state, record)) = winner else {
        return "-".into();
    };
    let mut cell = state.to_string();
    if let ("blocked", Some(kind @ ("permission" | "question" | "auth"))) =
        (state, record["kind"].as_str())
    {
        cell.push('/');
        cell.push_str(kind);
    }
    if let ("working" | "blocked", Some(progress)) = (
        state,
        record["progress"].as_u64().filter(|value| *value <= 100),
    ) {
        cell.push_str(&format!(" {progress}%"));
    }
    cell
}

/// Render the registry JSON as a table grouped by terminal group. Free text
/// from a program stays in the raw JSON view.
fn render_terminal_list_markdown(raw: &str) -> Result<String> {
    let value: serde_json::Value =
        serde_json::from_str(raw).context("parsing terminal list JSON")?;
    let groups = value
        .get("groups")
        .and_then(|g| g.as_object())
        .ok_or_else(|| anyhow::anyhow!("terminal list JSON missing `groups`"))?;
    if groups.is_empty() {
        return Ok("No live terminal sessions.\n".to_string());
    }
    let str_field = |s: &serde_json::Value, key: &str| {
        s.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("-")
            .to_string()
    };
    // Numeric counterpart to `str_field`. A server that predates the field
    // renders `-`, distinguishing "not reported" from a reported empty queue,
    // which is `0`.
    let num_field = |s: &serde_json::Value, key: &str| {
        s.get(key)
            .and_then(|v| v.as_u64())
            .map_or_else(|| "-".to_string(), |n| n.to_string())
    };
    let mut out = String::new();
    for (group, sessions) in groups {
        out.push_str(&format!("## {group}\n\n"));
        out.push_str(
            "| name | spawn | agent | session | window | pane | side | tab | kind | status | program | queue | cwd |\n",
        );
        out.push_str(
            "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
        );
        if let Some(arr) = sessions.as_array() {
            for s in arr {
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                    str_field(s, "name"),
                    // Immutable PTY-incarnation provenance. Always keep the
                    // column; a null `spawn_name` renders as `-`.
                    str_field(s, "spawn_name"),
                    // The server-derived submit agent ("-" for a shell
                    // session), so a poker never has to guess the target.
                    str_field(s, "agent"),
                    str_field(s, "session_id"),
                    str_field(s, "window"),
                    str_field(s, "pane"),
                    str_field(s, "side"),
                    str_field(s, "tab"),
                    str_field(s, "window_kind"),
                    str_field(s, "window_status"),
                    terminal_program_cell(s),
                    // Logical messages still queued for this session, so a
                    // coordinator can see an undelivered backlog without
                    // reaching for --json. Deep queue means the session has
                    // not seen the latest write yet.
                    num_field(s, "queue_depth"),
                    str_field(s, "cwd"),
                ));
            }
        }
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creators_and_openers_accept_focus_flag() {
        let commands: &[&[&str]] = &[
            &["cs", "pane", "new", "right", "--focus"],
            &["cs", "pane", "split", "right", "--focus"],
            &["cs", "terminal", "new", "--focus"],
            &["cs", "open", "notes.md", "--focus"],
            &["cs", "graph", "--focus"],
            &["cs", "dashboard", "--focus"],
            &[
                "cs", "terminal", "team", "new", "agents", "--stdin", "--focus",
            ],
            &["cs", "terminal", "team", "load", "agents", "--focus"],
            &["cs", "window", "new", "--focus"],
        ];
        let rejected: Vec<_> = commands
            .iter()
            .filter_map(|args| {
                CsCli::try_parse_from(*args)
                    .err()
                    .map(|error| format!("{args:?}: {error}"))
            })
            .collect();
        assert!(
            rejected.is_empty(),
            "--focus rejected:\n{}",
            rejected.join("\n")
        );
        for args in commands {
            let action = CsCli::try_parse_from(*args).expect("focus command").action;
            assert!(
                format!("{action:?}").contains("focus: true"),
                "{args:?}: {action:?}"
            );
        }
    }

    /// The title cell is the library's title with the record's caption, as
    /// the window's own title ends: a caption in brackets when there is one,
    /// with a `|` in it escaped so the row keeps its cells.
    #[test]
    fn window_list_prints_the_title_with_its_caption() {
        let raw = serde_json::json!([
            {"window_id": "w-1", "library_id": "local", "kind": "workspace",
             "title": "chan Window 1", "ordinal": 1, "label": "my own title",
             "connected": true},
            {"window_id": "w-2", "library_id": "local", "kind": "terminal",
             "title": "Terminal Window 2", "ordinal": 2, "connected": false},
            {"window_id": "w-3", "library_id": "local", "kind": "terminal",
             "title": "Terminal Window 3", "ordinal": 3, "label": "a|b",
             "connected": false},
        ])
        .to_string();
        let out = render_window_list_markdown(&raw).expect("render");
        assert!(
            out.contains(
                "| w-1 | local | workspace | chan Window 1 [my own title] | 1 | connected |"
            ),
            "{out}"
        );
        assert!(
            out.contains("| w-2 | local | terminal | Terminal Window 2 | 2 | offline |"),
            "{out}"
        );
        assert!(
            out.contains("| w-3 | local | terminal | Terminal Window 3 [a\\|b] | 3 | offline |"),
            "{out}"
        );
    }

    #[test]
    fn terminal_status_help_examples_parse() {
        let mut states = Vec::new();
        for line in help::CS_TERMINAL_STATUS_AFTER
            .lines()
            .take_while(|line| *line != "SIDE EFFECTS:")
        {
            let line = line.trim();
            if !line.starts_with("cs ") {
                continue;
            }
            let cli = CsCli::try_parse_from(line.split_whitespace())
                .unwrap_or_else(|error| panic!("{line}: {error}"));
            let ShellAction::Terminal {
                action: TerminalAction::Status { state, sleep, .. },
            } = cli.action
            else {
                panic!("not a status example: {line}");
            };
            assert_eq!(sleep, 10, "{line}");
            states.push(state);
        }
        states.sort();
        assert_eq!(
            states,
            ["blocked", "clear", "done", "error", "idle", "working"]
        );
    }

    #[test]
    fn terminal_status_sleep_defaults_to_zero_and_accepts_its_boundaries() {
        for (args, expected) in [
            (vec![], 0),
            (vec!["--sleep", "0"], 0),
            (vec!["--sleep", "86400"], 86400),
        ] {
            let cli = CsCli::try_parse_from(
                ["cs", "terminal", "status", "working"]
                    .into_iter()
                    .chain(args),
            )
            .unwrap();
            let ShellAction::Terminal {
                action: TerminalAction::Status { sleep, .. },
            } = cli.action
            else {
                panic!("not status");
            };
            assert_eq!(sleep, expected);
        }
    }

    #[test]
    fn terminal_status_keeps_existing_prefixes() {
        for (args, expected) in [
            (vec!["cs", "terminal", "st", "done"], "status"),
            (
                vec!["cs", "terminal", "sc", "--tab-name", "test"],
                "scrollback",
            ),
            (
                vec!["cs", "terminal", "su", "--tab-name", "test", "Question?"],
                "survey",
            ),
            (vec!["cs", "terminal", "r", "--tab-name", "test"], "restart"),
        ] {
            let ShellAction::Terminal { action } = CsCli::try_parse_from(args).unwrap().action
            else {
                panic!("terminal family")
            };
            let actual = match action {
                TerminalAction::Status { .. } => "status",
                TerminalAction::Scrollback { .. } => "scrollback",
                TerminalAction::Survey { .. } => "survey",
                TerminalAction::Restart { .. } => "restart",
                _ => panic!("unexpected prefix target"),
            };
            assert_eq!(actual, expected);
        }
        assert!(
            CsCli::try_parse_from(["cs", "terminal", "s"]).is_err(),
            "ambiguous s must refuse"
        );
    }

    #[test]
    fn terminal_write_stdin_accepts_4096_bytes_and_refuses_one_more() {
        let exact = vec![b'x'; MAX_TERMINAL_WRITE_BYTES];
        assert_eq!(
            read_terminal_write_stdin(std::io::Cursor::new(exact.clone()))
                .unwrap()
                .into_bytes(),
            exact
        );

        let error = read_terminal_write_stdin(std::io::Cursor::new(vec![
            b'x';
            MAX_TERMINAL_WRITE_BYTES
                + 1
        ]))
        .unwrap_err()
        .to_string();
        assert!(error.contains("max 4096 bytes"), "{error}");
        assert!(error.contains("file"), "{error}");
    }

    #[test]
    fn terminal_write_literal_cap_counts_utf8_bytes() {
        let exact = "é".repeat(MAX_TERMINAL_WRITE_BYTES / 2);
        assert!(validate_terminal_write_data(exact).is_ok());

        let error =
            validate_terminal_write_data(format!("{}x", "é".repeat(MAX_TERMINAL_WRITE_BYTES / 2)))
                .unwrap_err()
                .to_string();
        assert!(error.contains("max 4096 bytes"), "{error}");
    }

    // A contradictory pair is refused at parse time instead of one side being
    // silently dropped: accept wins over reject, and stdin over a body given
    // on the command line.
    #[test]
    fn contradictory_flags_are_refused() {
        for argv in [
            &["cs", "session", "handover", "--accept", "--reject"][..],
            &[
                "cs",
                "terminal",
                "write",
                "--tab-name",
                "@@A",
                "--stdin",
                "hello",
            ][..],
            &[
                "cs",
                "terminal",
                "survey",
                "--tab-name",
                "@@A",
                "--stdin",
                "body",
            ][..],
        ] {
            assert!(CsCli::try_parse_from(argv).is_err(), "{argv:?} parsed");
        }
        // Each flag alone still parses.
        for argv in [
            &["cs", "session", "handover", "--reject"][..],
            &["cs", "terminal", "write", "--tab-name", "@@A", "--stdin"][..],
            &["cs", "terminal", "survey", "--tab-name", "@@A", "body"][..],
        ] {
            assert!(CsCli::try_parse_from(argv).is_ok(), "{argv:?} refused");
        }
    }

    #[test]
    fn terminal_new_help_uses_positional_path() {
        use clap::CommandFactory;

        assert!(CsCli::try_parse_from(["cs", "terminal", "new", "--path", "x"]).is_err());
        let mut cmd = CsCli::command();
        cmd.build();
        let terminal = cmd.find_subcommand_mut("terminal").unwrap();
        let help = terminal.render_long_help().to_string();
        let new_help = terminal
            .find_subcommand_mut("new")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(new_help.contains("[PATH]"), "{new_help}");
        assert!(
            !help.contains("--path") && !new_help.contains("--path"),
            "terminal help:\n{help}\nterminal new help:\n{new_help}"
        );
    }

    #[test]
    fn dashboard_help_names_one_preference_scope_and_one_slot_vocabulary() {
        use clap::CommandFactory;
        let mut cmd = CsCli::command();
        cmd.build();
        // The hand-wrapping collapsed, so a phrase reads across a line end.
        let page = cmd
            .find_subcommand_mut("dashboard")
            .unwrap()
            .render_long_help()
            .to_string()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        // The carousel preference is one setting for the whole library.
        assert!(
            page.contains("global carousel preference") && !page.contains("workspace-wide"),
            "{page}"
        );
        // --carousel-index takes a slot id, in the flag's help as in the head.
        let flag = page
            .split("--carousel-index <CAROUSEL_INDEX>")
            .nth(1)
            .and_then(|rest| rest.split("--carousel-off").next())
            .expect("the --carousel-index option");
        assert!(
            flag.contains("Slot id") && !flag.contains("0-based"),
            "{flag}"
        );
        // One fallback, named the same way in both places.
        assert_eq!(
            page.matches("opens on Metrics, the default slide").count(),
            2
        );
    }

    #[test]
    fn cs_help_renders_cs_usage_without_a_shell_level() {
        // This parser IS the `cs` help surface for every front end (the
        // chan binary's symlink alias and chan-desktop's direct entry), so
        // its usage lines must read `cs <cmd>` with no `shell` level.
        use clap::CommandFactory;
        let mut cmd = CsCli::command();
        cmd.build(); // propagate bin names so subcommand usage says `cs terminal`
        let help = cmd.render_long_help().to_string();
        assert!(
            help.contains("Usage: cs [OPTIONS] <COMMAND>"),
            "usage must be `cs`: {help}"
        );
        assert!(!help.contains("cs shell"), "no `cs shell` path: {help}");

        let help = cmd
            .find_subcommand_mut("terminal")
            .expect("terminal subcommand")
            .render_long_help()
            .to_string();
        assert!(
            help.contains("Usage: cs terminal [OPTIONS] <COMMAND>"),
            "terminal usage must be `cs terminal`: {help}"
        );
        assert!(!help.contains("cs shell"), "no `cs shell` path: {help}");
    }

    #[test]
    fn search_args_build_the_shared_request() {
        let cli = CsCli::try_parse_from([
            "cs",
            "search",
            "two",
            "words",
            "--from",
            "tag:#design",
            "--domain",
            "file",
            "--depth",
            "2",
            "--direction",
            "both",
            "--edge-kind",
            "link",
            "--node-limit",
            "50",
        ])
        .unwrap();
        let ShellAction::Search { search, .. } = cli.action else {
            panic!("expected search action");
        };
        let request = search.to_request().unwrap();
        assert_eq!(request.query.as_deref(), Some("two words"));
        assert_eq!(request.from[0].kind, WorkspaceSelectorKind::Tag);
        assert_eq!(request.from[0].value, "#design");
        assert_eq!(request.domains, vec![WorkspaceSearchDomain::File]);
        assert_eq!(request.depth, Some(2));
        assert_eq!(request.direction, WorkspaceTraversalDirection::Both);
        assert_eq!(
            request.relationship_kinds,
            vec![WorkspaceRelationshipKind::Link]
        );
        assert_eq!(request.node_limit, Some(50));
    }

    #[test]
    fn bare_search_has_one_precise_usage_error() {
        let cli = CsCli::try_parse_from(["cs", "search"]).unwrap();
        let ShellAction::Search { search, .. } = cli.action else {
            panic!("expected search action");
        };
        assert_eq!(
            search.to_request().unwrap_err().to_string(),
            "workspace search requires QUERY, --from, or a non-content --domain"
        );
    }

    #[test]
    fn search_args_require_the_documented_enum_vocabulary() {
        let cli = CsCli::try_parse_from(["cs", "search", "--from", "dir:notes"]).unwrap();
        let ShellAction::Search { search, .. } = cli.action else {
            panic!("expected search action");
        };
        assert!(search.to_request().is_err());

        let cli = CsCli::try_parse_from(["cs", "search", "--domain", "dir"]).unwrap();
        let ShellAction::Search { search, .. } = cli.action else {
            panic!("expected search action");
        };
        assert!(search.to_request().is_err());
    }

    #[test]
    fn search_markdown_converts_bold_highlight_and_locator() {
        let result = WorkspaceSearchResult {
            workspace: chan_workspace::WorkspaceSearchIdentity {
                root: "/tmp/work".into(),
                metadata_key: "work-00112233".into(),
                display_name: "work".into(),
            },
            readiness: chan_workspace::WorkspaceReadiness::default(),
            search: chan_workspace::WorkspaceSearchStatus {
                requested: true,
                ready: true,
                mode: chan_workspace::EffectiveSearchMode::Bm25,
            },
            content_hits: vec![chan_workspace::WorkspaceContentHit {
                path: "a.md".into(),
                chunk_id: "a.md:H".into(),
                heading: "H".into(),
                start_line: 3,
                snippet: "the <b>fox</b> ran".into(),
                score: 1.0,
            }],
            entity_matches: Vec::new(),
            nodes: Vec::new(),
            relationships: Vec::new(),
            traversal: chan_workspace::EffectiveWorkspaceTraversal {
                depth: 0,
                direction: WorkspaceTraversalDirection::Auto,
                relationship_kinds: Vec::new(),
                spine_forced: false,
                profiles: Vec::new(),
            },
            truncation: chan_workspace::WorkspaceSearchTruncation::default(),
            warnings: Vec::new(),
            errors: Vec::new(),
        };
        let out = render_workspace_search_markdown(&result);
        assert!(out.contains("- a.md:3 - H"), "locator: {out}");
        // <b>...</b> highlight -> markdown **bold**.
        assert!(out.contains("the **fox** ran"), "bold: {out}");
        assert!(!out.contains("<b>"), "no raw html: {out}");
    }

    #[test]
    fn search_markdown_reports_recovery_from_state_only() {
        let recovering = chan_workspace::WorkspaceReadiness::Recovering {
            generation: chan_workspace::WorkspaceGeneration::INITIAL,
            completed_generation: chan_workspace::WorkspaceGeneration::INITIAL,
            required_action: None,
            active_generation: None,
            pending_generation: None,
        };
        let result = WorkspaceSearchResult {
            workspace: chan_workspace::WorkspaceSearchIdentity {
                root: "/tmp/work".into(),
                metadata_key: "work-00112233".into(),
                display_name: "work".into(),
            },
            readiness: recovering,
            search: chan_workspace::WorkspaceSearchStatus {
                requested: true,
                ready: true,
                mode: chan_workspace::EffectiveSearchMode::NotRun,
            },
            content_hits: Vec::new(),
            entity_matches: Vec::new(),
            nodes: Vec::new(),
            relationships: Vec::new(),
            traversal: chan_workspace::EffectiveWorkspaceTraversal {
                depth: 0,
                direction: WorkspaceTraversalDirection::Auto,
                relationship_kinds: Vec::new(),
                spine_forced: false,
                profiles: Vec::new(),
            },
            truncation: chan_workspace::WorkspaceSearchTruncation::default(),
            warnings: Vec::new(),
            errors: vec![chan_workspace::WorkspaceSearchError::IndexNotReady {
                message: "workspace recovery is in progress".into(),
            }],
        };

        let out = render_workspace_search_markdown(&result);

        assert!(
            out.starts_with("Workspace recovery is in progress; derived results are not ready.\n"),
            "{out}"
        );
        assert!(out.contains("## Errors"), "{out}");
    }

    #[test]
    fn terminal_list_markdown_empty_is_short_line() {
        let out = render_terminal_list_markdown(r#"{"groups":{}}"#).expect("render");
        assert_eq!(out, "No live terminal sessions.\n");
    }

    #[test]
    fn terminal_list_program_priority_ties_sources_and_safe_text() {
        use serde_json::json;
        let states = ["idle", "working", "done", "error", "blocked"];
        for (rank, state) in states.iter().enumerate() {
            for source in ["program", "chan"] {
                let mut records: Vec<_> = states[..=rank].iter().enumerate().map(|(i, state)| json!({
                    "source": "program", "state":state,"update_order":if i == rank { 1 } else { 10_000 + i },"seen":false
                })).collect();
                records.push(
                    json!({"source":source,"state":state,"update_order":1000,"seen":true,
                    "kind":"permission","progress":0,"id":"bad|id","app":"bad|app",
                    "title":"bad|title","msg":"bad|msg\n<script>"}),
                );
                records.reverse();
                let raw = json!({"groups":{"g":[{"name":"n","window_status":"alive","queue_depth":7,"cwd":"/tmp",
                    "program_status":{"revision":20,"records":records}}]}});
                let out = render_terminal_list_markdown(&raw.to_string()).expect("render");
                let expected = match *state {
                    "blocked" => "blocked/permission 0%",
                    "working" => "working 0%",
                    state => state,
                };
                assert!(
                    out.contains(&format!("| alive | {expected} | 7 | /tmp |")),
                    "program reduction: {out}"
                );
                assert!(
                    !out.contains("bad|") && !out.contains("<script>"),
                    "free text escaped into table: {out}"
                );
            }
        }
    }

    #[test]
    fn terminal_list_program_keeps_both_kind_and_progress_and_refuses_unknown_text() {
        for (record, expected) in [
            (
                serde_json::json!({"state":"blocked","kind":"permission","progress":40}),
                "blocked/permission 40%",
            ),
            (
                serde_json::json!({"state":"blocked","kind":"question"}),
                "blocked/question",
            ),
            (
                serde_json::json!({"state":"blocked","kind":"auth"}),
                "blocked/auth",
            ),
            (
                serde_json::json!({"state":"blocked","kind":"evil|kind","progress":101}),
                "blocked",
            ),
            (serde_json::json!({"state":"evil|state","progress":40}), "-"),
            (serde_json::json!({"state":"done","seen":true}), "done"),
            (serde_json::json!({"state":"error","seen":true}), "error"),
        ] {
            let raw = serde_json::json!({"groups":{"g":[{"window_status":"offline","queue_depth":0,"cwd":"/tmp",
                "program_status":{"records":[record]}}]}});
            let out = render_terminal_list_markdown(&raw.to_string()).expect("render");
            assert!(
                out.contains(&format!("| offline | {expected} | 0 | /tmp |")),
                "typed program cell: {out}"
            );
        }
    }

    #[test]
    fn terminal_list_markdown_renders_window_columns() {
        let raw = r#"{"groups":{"default":[{"name":"probe-live","spawn_name":"probe-spawn","agent":"codex","session_id":"s1","window":"w-abc","pane":"p-1","side":"b","tab":"t-1","window_kind":"standalone-terminal","window_status":"alive","queue_depth":0,"cwd":"/tmp"}]}}"#;
        let out = render_terminal_list_markdown(raw).expect("render");
        assert!(
            out.contains(
                "| name | spawn | agent | session | window | pane | side | tab | kind | status | program | queue | cwd |"
            ),
            "header: {out}"
        );
        assert!(
            out.contains(
                "| probe-live | probe-spawn | codex | s1 | w-abc | p-1 | b | t-1 | standalone-terminal | alive | - | 0 | /tmp |"
            ),
            "row: {out}"
        );
    }

    #[test]
    fn terminal_list_markdown_reports_queue_depth_per_session() {
        // The table is the default output, so a coordinator watching a drain
        // should not have to reach for --json. An empty queue reports 0, not
        // a blank or a dash: zero pending is an answer, and rendering it the
        // same as "this server does not report depth" would erase the
        // difference.
        let raw = r#"{"groups":{"crew":[
            {"name":"idle","spawn_name":"sp","agent":"claude","session_id":"s1","window":"w","pane":"p","side":"a","tab":"t","window_kind":"workspace","window_status":"alive","queue_depth":0,"cwd":"/tmp"},
            {"name":"backed-up","spawn_name":"sp","agent":"claude","session_id":"s2","window":"w","pane":"p","side":"b","tab":"t","window_kind":"workspace","window_status":"alive","queue_depth":7,"cwd":"/tmp"}
        ]}}"#;
        let out = render_terminal_list_markdown(raw).expect("render");
        assert!(
            out.contains(
                "| idle | sp | claude | s1 | w | p | a | t | workspace | alive | - | 0 | /tmp |"
            ),
            "empty queue: {out}"
        );
        assert!(
            out.contains(
                "| backed-up | sp | claude | s2 | w | p | b | t | workspace | alive | - | 7 | /tmp |"
            ),
            "pending queue: {out}"
        );
    }

    #[test]
    fn terminal_list_markdown_tolerates_a_pre_identity_server() {
        // A server that omits the spawn/agent/window/pane/tab/kind/status
        // fields (or reports a null spawn/agent) renders `-` in those columns
        // rather than erroring. The spawn column itself never disappears.
        // An absent queue_depth renders `-` for the same reason, which is not
        // the `0` a server reporting an empty queue produces.
        let raw = r#"{"groups":{"default":[{"name":"probe","spawn_name":null,"session_id":"s1","cwd":"/tmp"}]}}"#;
        let out = render_terminal_list_markdown(raw).expect("render");
        assert!(
            out.contains("| probe | - | - | s1 | - | - | - | - | - | - | - | - | /tmp |"),
            "row: {out}"
        );
    }

    #[test]
    fn session_list_counts_distinct_windows_and_terminals() {
        let raw = r#"[{"id":"c-home","name":"home|laptop","status":"live","connections":[{"window_id":"w-a"},{"window_id":"w-a","terminal_id":"pty-a"},{"window_id":"w-a","terminal_id":"pty-a"},{"window_id":"w-b","terminal_id":"pty-b"}]},{"id":"c-work","name":"work","status":"detached","connections":[]}]"#;
        let out = render_session_list_markdown(raw).unwrap();
        assert!(
            out.contains("| c-home | home\\|laptop | live | 2 | 2 |"),
            "{out}"
        );
        assert!(
            out.contains("| c-work | work | detached | 0 | 0 |"),
            "{out}"
        );
        assert_eq!(
            render_session_list_markdown("[]").unwrap(),
            "No client sessions.\n"
        );
    }

    #[test]
    fn session_info_shows_connections_and_requested_terminal_dimensions() {
        let raw = r#"{"id":"c-home","holder":"h-home","name":"home","status":"live","connected_at":10,"last_seen":20,"connections":[{"window_id":"w-a","kind":"terminal","tenant":"/api/terminal","transport":"terminal","terminal_id":"pty-a","cols":120,"rows":40}]}"#;
        let out = render_session_self_markdown(raw).unwrap();
        assert!(out.contains("| id | c-home |"), "{out}");
        assert!(out.contains("| last_seen | 20 |"), "{out}");
        assert!(
            out.contains("| w-a | terminal | /api/terminal | terminal | pty-a | 120x40 |"),
            "{out}"
        );
        assert_eq!(
            out,
            "| field | value |\n| --- | --- |\n| id | c-home |\n| holder | h-home |\n| name | home |\n| status | live |\n| connected_at | 10 |\n| last_seen | 20 |\n\n| window | kind | tenant | transport | terminal | grid |\n| --- | --- | --- | --- | --- | --- |\n| w-a | terminal | /api/terminal | terminal | pty-a | 120x40 |\n"
        );
    }

    #[test]
    fn session_self_renders_the_participant_and_explicit_standalone_absence() {
        let mut client = serde_json::json!({"id":"c-home","holder":"h-home","name":"Alice","status":"live","connected_at":10,"last_seen":20,"connections":[],"participant":null,"tenant":"terminal"});
        let standalone = render_session_self_markdown(&client.to_string()).unwrap();
        assert!(
            standalone.ends_with("This standalone terminal window has no participant.\n"),
            "{standalone}"
        );
        client["tenant"] = serde_json::json!("workspace");
        client["participant"] = serde_json::json!({"window_id":"w-a","name":"Alice","role":"follower","status":"live","is_leader":true,"identity":"Ada <ada@example.test>"});
        let workspace = render_session_self_markdown(&client.to_string()).unwrap();
        assert!(workspace.ends_with("\n| participant | value |\n| --- | --- |\n| window_id | w-a |\n| name | Alice |\n| origin | gateway |\n| status | live |\n| is_leader | true |\n| identity | Ada <ada@example.test> |\n"), "{workspace}");
    }

    #[test]
    fn session_self_prints_the_participant_origin_under_its_own_name() {
        let origin = |role: serde_json::Value| {
            let client = serde_json::json!({"id":"c-home","holder":"h-home","name":"Alice","status":"live","connected_at":10,"last_seen":20,"connections":[],"tenant":"workspace","participant":{"window_id":"w-a","name":"Alice","role":role,"status":"live","is_leader":false}});
            let out = render_session_self_markdown(&client.to_string()).unwrap();
            assert!(!out.contains("| role |"), "{out}");
            out.lines()
                .find_map(|line| line.strip_prefix("| origin | "))
                .and_then(|rest| rest.strip_suffix(" |"))
                .map(str::to_owned)
        };
        assert_eq!(origin("leader".into()).as_deref(), Some("local"));
        assert_eq!(origin("follower".into()).as_deref(), Some("gateway"));
        assert_eq!(origin("observer".into()).as_deref(), Some("observer"));
        assert_eq!(origin("a|b".into()).as_deref(), Some("a\\|b"));
        assert_eq!(origin(serde_json::Value::Null).as_deref(), Some("null"));
    }

    #[test]
    fn naming_repair_workspace_without_participant_has_its_own_sentence() {
        let client = serde_json::json!({"id":"c-home","holder":"h-home","name":"Alice","status":"live","connected_at":10,"last_seen":20,"connections":[],"participant":null,"tenant":"workspace"});
        let output = render_session_self_markdown(&client.to_string()).unwrap();
        assert_eq!(
            output.lines().last(),
            Some("This workspace window has no joined participant.")
        );
    }

    #[test]
    fn session_client_commands_parse() {
        for args in [
            vec!["cs", "session", "info", "c-home", "--json"],
            vec!["cs", "session", "detach", "c-work"],
            vec!["cs", "session", "self", "--id", "c-home", "--name", "home"],
        ] {
            assert!(CsCli::try_parse_from(args).is_ok());
        }
    }

    #[test]
    fn survey_timeout_flag_parses_and_defaults_to_600() {
        // Omitted: the baked-in default carries the window so the agent never
        // blocks forever, and default-vs-custom stays visible in the message.
        let cli = CsCli::parse_from(["cs", "terminal", "survey", "--tab-name", "@@Alex", "q"]);
        match cli.action {
            ShellAction::Terminal {
                action: TerminalAction::Survey { timeout, .. },
            } => assert_eq!(timeout, crate::wire::DEFAULT_SURVEY_TIMEOUT_SECS),
            other => panic!("expected survey, got {other:?}"),
        }
        // Explicit override is taken verbatim.
        let cli = CsCli::parse_from([
            "cs",
            "terminal",
            "survey",
            "--tab-name",
            "@@Alex",
            "--timeout",
            "30",
            "q",
        ]);
        match cli.action {
            ShellAction::Terminal {
                action: TerminalAction::Survey { timeout, .. },
            } => assert_eq!(timeout, 30),
            other => panic!("expected survey, got {other:?}"),
        }
    }

    #[test]
    fn classify_control_result_maps_reply_timeout_and_error() {
        // A plain reply is the replied outcome (stdout, exit 0).
        match classify_control_result(Ok("Ship it".into())).unwrap() {
            ControlOutcome::Replied(m) => assert_eq!(m, "Ship it"),
            ControlOutcome::TimedOut(m) => panic!("unexpected timeout: {m}"),
        }
        // The typed timeout error becomes the timed-out outcome (stderr, 124),
        // carrying the server's elapsed-window line verbatim. This is the
        // shared path for `cs terminal survey --timeout` AND the `cs copy` /
        // `cs paste` clipboard round-trips.
        let timed_out = classify_control_result(Err(crate::exit_code::ControlTimeout {
            message: "no reply within 30s".into(),
        }
        .into()))
        .unwrap();
        match timed_out {
            ControlOutcome::TimedOut(m) => assert_eq!(m, "no reply within 30s"),
            ControlOutcome::Replied(m) => panic!("expected timeout, got answer: {m}"),
        }
        // Any other error propagates unchanged (the generic exit-1 path).
        let err = classify_control_result(Err(anyhow::anyhow!("connection refused"))).unwrap_err();
        assert!(err.to_string().contains("connection refused"));
    }

    #[test]
    fn classify_term_write_result_maps_submit_refusal_to_exit_69() {
        let queued = classify_term_write_result(Ok("queued at position 1".into())).unwrap();
        assert_eq!(queued.exit_code(), 0);
        match queued {
            TermWriteControlOutcome::Queued(message) => {
                assert_eq!(message, "queued at position 1")
            }
            TermWriteControlOutcome::SubmitRefused(message) => {
                panic!("unexpected refusal: {message}")
            }
        }

        let refused = classify_term_write_result(Err(crate::exit_code::ControlSubmitRefused {
            message: "queued, but no chord".into(),
        }
        .into()))
        .unwrap();
        assert_eq!(refused.exit_code(), crate::exit_code::SUBMIT_REFUSED);
        match refused {
            TermWriteControlOutcome::SubmitRefused(message) => {
                assert_eq!(message, "queued, but no chord")
            }
            TermWriteControlOutcome::Queued(message) => {
                panic!("expected refusal, got success: {message}")
            }
        }

        let err =
            classify_term_write_result(Err(anyhow::anyhow!("connection refused"))).unwrap_err();
        assert!(err.to_string().contains("connection refused"));
    }

    #[test]
    fn parses_pane_query_json_pretty() {
        let cli = CsCli::parse_from(["cs", "pane", "--json", "--pretty"]);
        match cli.action {
            ShellAction::Pane {
                tab_name,
                json,
                pretty,
                action,
                ..
            } => {
                assert!(json);
                assert!(pretty);
                assert!(tab_name.is_none());
                assert!(action.is_none(), "bare cs pane is the query");
            }
            other => panic!("unexpected parse: {other:?}"),
        }
    }

    #[test]
    fn parses_pane_exec_subcommands_and_global_tab_name() {
        // --tab-name is global, so it works on a subcommand; focus carries
        // the pane id.
        let cli = CsCli::parse_from(["cs", "pane", "--tab-name", "@@Alice", "focus", "pane-1"]);
        match cli.action {
            ShellAction::Pane {
                tab_name,
                action: Some(PaneAction::Focus { pane_id, .. }),
                ..
            } => {
                assert_eq!(tab_name.as_deref(), Some("@@Alice"));
                assert_eq!(pane_id, "pane-1");
            }
            other => panic!("unexpected parse: {other:?}"),
        }

        // split bottom --pane.
        let cli = CsCli::parse_from(["cs", "pane", "split", "bottom", "--pane", "pane-2"]);
        match cli.action {
            ShellAction::Pane {
                action: Some(PaneAction::Split { dir, pane, .. }),
                ..
            } => {
                assert!(matches!(dir, SplitDirArg::Bottom));
                assert_eq!(pane.as_deref(), Some("pane-2"));
            }
            other => panic!("unexpected parse: {other:?}"),
        }

        // close-tab --force.
        let cli = CsCli::parse_from(["cs", "pane", "close-tab", "--force"]);
        match cli.action {
            ShellAction::Pane {
                action: Some(PaneAction::CloseTab { force, tab, pane }),
                ..
            } => {
                assert!(force);
                assert!(tab.is_none() && pane.is_none());
            }
            other => panic!("unexpected parse: {other:?}"),
        }

        // resize delta.
        let cli = CsCli::parse_from(["cs", "pane", "resize", "-0.1"]);
        match cli.action {
            ShellAction::Pane {
                action: Some(PaneAction::Resize { delta, .. }),
                ..
            } => assert!((delta - (-0.1)).abs() < 1e-9),
            other => panic!("unexpected parse: {other:?}"),
        }

        let cli = CsCli::parse_from(["cs", "pane", "--window", "win-2", "new", "right"]);
        assert!(matches!(
            cli.action,
            ShellAction::Pane {
                window: Some(ref window),
                action: Some(PaneAction::New {
                    dir: SplitDirArg::Right,
                    ..
                }),
                ..
            } if window == "win-2"
        ));

        let cli = CsCli::parse_from(["cs", "pane", "equalize", "--pane", "pane-2"]);
        assert!(matches!(
            cli.action,
            ShellAction::Pane {
                action: Some(PaneAction::Equalize {
                    pane: Some(ref pane)
                }),
                ..
            } if pane == "pane-2"
        ));

        let cli = CsCli::parse_from(["cs", "pane", "swap", "pane-7", "--pane", "pane-2"]);
        assert!(matches!(
            cli.action,
            ShellAction::Pane {
                action: Some(PaneAction::Swap {
                    ref other_pane_id,
                    pane: Some(ref pane),
                }),
                ..
            } if other_pane_id == "pane-7" && pane == "pane-2"
        ));

        let cli = CsCli::parse_from(["cs", "pane", "close", "pane-2", "--force"]);
        assert!(matches!(
            cli.action,
            ShellAction::Pane {
                action: Some(PaneAction::Close {
                    pane_id: Some(ref pane),
                    force: true,
                }),
                ..
            } if pane == "pane-2"
        ));

        assert!(
            CsCli::try_parse_from([
                "cs",
                "pane",
                "--window",
                "win-2",
                "--tab-name",
                "@@Alice",
                "list",
            ])
            .is_err(),
            "direct and tab-derived window targets must conflict"
        );
    }

    #[test]
    fn every_tab_opener_accepts_one_shared_destination_shape() {
        let assert_destination = |destination: TabDestinationArgs| {
            assert_eq!(destination.window.as_deref(), Some("win-2"));
            assert_eq!(destination.pane.as_deref(), Some("pane-4"));
            assert_eq!(destination.side, Some(PaneSide::B));
        };
        let tail = ["--window", "win-2", "--pane", "pane-4", "--side", "b"];

        match CsCli::parse_from(["cs", "open", "notes.md"].into_iter().chain(tail)).action {
            ShellAction::Open { destination, .. } => assert_destination(destination),
            other => panic!("unexpected open parse: {other:?}"),
        }
        match CsCli::parse_from(["cs", "graph"].into_iter().chain(tail)).action {
            ShellAction::Graph { destination, .. } => assert_destination(destination),
            other => panic!("unexpected graph parse: {other:?}"),
        }
        match CsCli::parse_from(["cs", "dashboard"].into_iter().chain(tail)).action {
            ShellAction::Dashboard { destination, .. } => assert_destination(destination),
            other => panic!("unexpected dashboard parse: {other:?}"),
        }
        match CsCli::parse_from(["cs", "terminal", "new"].into_iter().chain(tail)).action {
            ShellAction::Terminal {
                action: TerminalAction::New { destination, .. },
            } => assert_destination(destination),
            other => panic!("unexpected terminal new parse: {other:?}"),
        }
        match CsCli::parse_from(
            ["cs", "terminal", "team", "load", "alpha"]
                .into_iter()
                .chain(tail),
        )
        .action
        {
            ShellAction::Terminal {
                action:
                    TerminalAction::Team {
                        action: TeamAction::Load { destination, .. },
                    },
            } => assert_destination(destination),
            other => panic!("unexpected team load parse: {other:?}"),
        }

        assert!(CsCli::try_parse_from(["cs", "open", "--side", "c"]).is_err());
        assert!(CsCli::try_parse_from([
            "cs", "terminal", "team", "load", "alpha", "--script", "--pane", "pane-4",
        ])
        .is_err());
        for args in [
            &[
                "cs", "terminal", "team", "new", "alpha", "--script", "--focus",
            ][..],
            &[
                "cs", "terminal", "team", "load", "alpha", "--script", "--focus",
            ][..],
        ] {
            assert!(CsCli::try_parse_from(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn terminal_new_and_restart_parse_spawn_overrides() {
        let expected_env = std::collections::BTreeMap::from([
            ("CHAN_AGENT".to_string(), "codex".to_string()),
            ("TOKEN".to_string(), "a=b".to_string()),
        ]);

        let cli = CsCli::parse_from([
            "cs",
            "terminal",
            "new",
            "--command",
            "./run-my-agent.sh",
            "--env",
            "CHAN_AGENT=codex",
            "--env",
            "TOKEN=a=b",
        ]);
        match cli.action {
            ShellAction::Terminal {
                action: TerminalAction::New { command, env, .. },
            } => {
                assert_eq!(command.as_deref(), Some("./run-my-agent.sh"));
                assert_eq!(
                    env.into_iter()
                        .collect::<std::collections::BTreeMap<_, _>>(),
                    expected_env
                );
            }
            other => panic!("unexpected terminal new parse: {other:?}"),
        }

        let cli = CsCli::parse_from([
            "cs",
            "terminal",
            "restart",
            "--tab-name",
            "@@Lead",
            "--command",
            "codex",
            "--env",
            "CHAN_AGENT=codex",
        ]);
        match cli.action {
            ShellAction::Terminal {
                action:
                    TerminalAction::Restart {
                        command,
                        env,
                        tab_name,
                        ..
                    },
            } => {
                assert_eq!(tab_name.as_deref(), Some("@@Lead"));
                assert_eq!(command.as_deref(), Some("codex"));
                assert_eq!(
                    env.into_iter()
                        .collect::<std::collections::BTreeMap<_, _>>()
                        .get("CHAN_AGENT")
                        .map(String::as_str),
                    Some("codex")
                );
            }
            other => panic!("unexpected terminal restart parse: {other:?}"),
        }

        assert!(
            CsCli::try_parse_from(["cs", "terminal", "new", "--env", "MISSING_EQUALS",]).is_err()
        );
        assert!(CsCli::try_parse_from(["cs", "terminal", "restart", "--env", "=value"]).is_err());
    }

    #[test]
    fn parses_window_lifecycle_subcommands() {
        // Full names.
        let cli = CsCli::parse_from(["cs", "window", "new"]);
        assert!(matches!(
            cli.action,
            ShellAction::Window {
                action: WindowAction::New { .. }
            }
        ));
        // `new` takes no application selector: there is one standalone window
        // family, and the calling tenant decides between it and a workspace.
        assert!(CsCli::try_parse_from(["cs", "window", "new", "--app", "files"]).is_err());

        let cli = CsCli::parse_from(["cs", "window", "open", "terminal-win-2"]);
        match cli.action {
            ShellAction::Window {
                action: WindowAction::Open { id },
            } => assert_eq!(id, "terminal-win-2"),
            other => panic!("unexpected parse: {other:?}"),
        }

        // rm with and without --force.
        let cli = CsCli::parse_from(["cs", "window", "rm", "workspace-aa-0"]);
        match cli.action {
            ShellAction::Window {
                action: WindowAction::Rm { id, force },
            } => {
                assert_eq!(id, "workspace-aa-0");
                assert!(!force);
            }
            other => panic!("unexpected parse: {other:?}"),
        }
        let cli = CsCli::parse_from(["cs", "window", "rm", "--force", "terminal-win-1"]);
        match cli.action {
            ShellAction::Window {
                action: WindowAction::Rm { id, force },
            } => {
                assert_eq!(id, "terminal-win-1");
                assert!(force);
            }
            other => panic!("unexpected parse: {other:?}"),
        }

        let cli = CsCli::parse_from(["cs", "window", "hide", "terminal-win-3"]);
        assert!(matches!(
            cli.action,
            ShellAction::Window {
                action: WindowAction::Hide { .. }
            }
        ));
    }

    #[test]
    fn window_subcommand_prefixes_are_unambiguous() {
        // `infer_subcommands` resolves each verb from a unique prefix -- a
        // regression here is a runtime break clap won't flag at compile
        // time. Note `hide` needs "hi": a bare "h" is ambiguous with the
        // auto-generated `help` subcommand, so it (correctly) does NOT
        // resolve to `hide`.
        type Case = (&'static str, fn(&WindowAction) -> bool);
        let cases: [Case; 5] = [
            ("l", |a| matches!(a, WindowAction::List { .. })),
            ("n", |a| matches!(a, WindowAction::New { .. })),
            ("o", |a| matches!(a, WindowAction::Open { .. })),
            ("hi", |a| matches!(a, WindowAction::Hide { .. })),
            ("r", |a| matches!(a, WindowAction::Rm { .. })),
        ];
        for (prefix, check) in cases {
            // Each verb that needs args gets dummy ones; extras are ignored
            // by the variants that don't take them.
            let args = match prefix {
                "o" | "hi" | "r" => vec!["cs", "window", prefix, "id-0"],
                _ => vec!["cs", "window", prefix],
            };
            let cli = CsCli::try_parse_from(args)
                .unwrap_or_else(|e| panic!("`cs window {prefix}` failed to parse: {e}"));
            match cli.action {
                ShellAction::Window { action } => assert!(
                    check(&action),
                    "`cs window {prefix}` resolved wrong: {action:?}"
                ),
                other => panic!("unexpected parse for `cs window {prefix}`: {other:?}"),
            }
        }

        // A bare "h" is ambiguous (help vs hide); confirm it's rejected so
        // the comment above stays honest.
        assert!(CsCli::try_parse_from(["cs", "window", "h", "id-0"]).is_err());
    }

    #[test]
    fn session_self_bare_is_the_query_and_flags_stay_exclusive() {
        // Bare `cs session self` is the whoami query; `--name`/`--reset` are
        // mutually exclusive mutations, and `--json` is query-form only.
        match CsCli::parse_from(["cs", "session", "self"]).action {
            ShellAction::Session {
                action:
                    SessionAction::SelfCmd {
                        name: None,
                        reset: false,
                        json: false,
                        pretty: false,
                        ..
                    },
            } => {}
            other => panic!("unexpected parse for bare `cs session self`: {other:?}"),
        }
        assert!(CsCli::try_parse_from(["cs", "session", "self", "--name", "x"]).is_ok());
        assert!(CsCli::try_parse_from(["cs", "session", "self", "--reset"]).is_ok());
        assert!(CsCli::try_parse_from(["cs", "session", "self", "--json", "--pretty"]).is_ok());
        assert!(
            CsCli::try_parse_from(["cs", "session", "self", "--name", "x", "--reset"]).is_err()
        );
        assert!(CsCli::try_parse_from(["cs", "session", "self", "--name", "x", "--json"]).is_err());
        assert!(CsCli::try_parse_from(["cs", "session", "self", "--reset", "--json"]).is_err());
    }

    #[test]
    fn upload_download_require_a_path_argument() {
        // PATH is required on both (no default form); a bare verb is a usage error.
        assert!(CsCli::try_parse_from(["cs", "upload"]).is_err());
        assert!(CsCli::try_parse_from(["cs", "download"]).is_err());
        // `.` (and any relative path) parses to the given path.
        match CsCli::try_parse_from(["cs", "upload", "."]).unwrap().action {
            ShellAction::Upload { path } => assert_eq!(path.to_str(), Some(".")),
            other => panic!("unexpected parse for `cs upload .`: {other:?}"),
        }
        match CsCli::try_parse_from(["cs", "download", "notes/a.md"])
            .unwrap()
            .action
        {
            ShellAction::Download { path } => assert_eq!(path.to_str(), Some("notes/a.md")),
            other => panic!("unexpected parse for `cs download notes/a.md`: {other:?}"),
        }
    }

    /// Every tunnel a parsed `cs tunnel` names, in order.
    fn parsed_tunnels(args: &[&str]) -> (Proto, Vec<TunnelSpec>) {
        match CsCli::try_parse_from(args).unwrap().action {
            ShellAction::Tunnel { proto, specs } => (
                proto,
                specs
                    .into_iter()
                    .flat_map(|TunnelSpecArg(specs)| specs)
                    .collect(),
            ),
            other => panic!("unexpected parse for {args:?}: {other:?}"),
        }
    }

    fn ends(specs: &[TunnelSpec]) -> Vec<(u16, u16)> {
        specs
            .iter()
            .map(|spec| (spec.desktop_port, spec.devserver_port))
            .collect()
    }

    #[test]
    fn tunnel_parses_spec_and_proto() {
        // A bare port pair: tcp default, loopback bind. The SPEC is parsed
        // (not carried as a string), so a typo fails at the clap edge with
        // no round-trip.
        let (proto, specs) = parsed_tunnels(&["cs", "tunnel", "8080:3000"]);
        assert_eq!(proto, Proto::Tcp);
        assert_eq!(ends(&specs), vec![(8080, 3000)]);
        assert!(specs[0].is_loopback_bind());
        // An explicit bind address and `--proto udp` both PARSE; udp is
        // refused later, at dispatch, not by clap.
        let (proto, specs) = parsed_tunnels(&["cs", "tunnel", "--proto", "udp", "0.0.0.0:53:5353"]);
        assert_eq!(proto, Proto::Udp);
        assert!(!specs[0].is_loopback_bind());
    }

    #[test]
    fn tunnel_takes_several_specs_and_expands_ranges_in_order() {
        let (_, specs) = parsed_tunnels(&["cs", "tunnel", "8080:3000", "8081:3001"]);
        assert_eq!(ends(&specs), vec![(8080, 3000), (8081, 3001)]);
        let (_, specs) = parsed_tunnels(&["cs", "tunnel", "8000-8002"]);
        assert_eq!(ends(&specs), vec![(8000, 8000), (8001, 8001), (8002, 8002)]);
        let (_, specs) = parsed_tunnels(&["cs", "tunnel", "8000-8001:3000-3001", "0:4000-4001"]);
        assert_eq!(
            ends(&specs),
            vec![(8000, 3000), (8001, 3001), (0, 4000), (0, 4001)]
        );
        // The bind address applies to every tunnel of its spec, and a later
        // spec keeps its own.
        let (_, specs) = parsed_tunnels(&["cs", "tunnel", "[::1]:8000-8001", "9000"]);
        assert!(specs[..2]
            .iter()
            .all(|spec| spec.bind_addr == std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)));
        assert!(specs[2].is_loopback_bind());
        assert_eq!(ends(&specs), vec![(8000, 8000), (8001, 8001), (9000, 9000)]);
    }

    #[test]
    fn tunnel_rejects_bad_specs_and_protocols_at_parse_time() {
        // SPEC is required, and each spec error surfaces at the clap edge.
        assert!(CsCli::try_parse_from(["cs", "tunnel"]).is_err());
        // Missing devserver port.
        assert!(CsCli::try_parse_from(["cs", "tunnel", "8080:"]).is_err());
        // Out-of-range port.
        assert!(CsCli::try_parse_from(["cs", "tunnel", "70000:3000"]).is_err());
        // Devserver port 0 has nothing to dial.
        assert!(CsCli::try_parse_from(["cs", "tunnel", "8080:0"]).is_err());
        // Unknown protocol.
        assert!(CsCli::try_parse_from(["cs", "tunnel", "--proto", "icmp", "8080:3000"]).is_err());
        // The range rules fail at the edge too, naming the side.
        let err = CsCli::try_parse_from(["cs", "tunnel", "8000-8005:3000-3010"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("6 ports") && err.contains("11"), "{err}");
        let err = CsCli::try_parse_from(["cs", "tunnel", "8010-8000"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("reversed port range"), "{err}");
        let err = CsCli::try_parse_from(["cs", "tunnel", "8000:3000-3010"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("desktop port 8000 cannot listen"), "{err}");
        let err = CsCli::try_parse_from(["cs", "tunnel", "0-10"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("nothing to dial"), "{err}");
        // A bad spec anywhere in the list fails the whole command line.
        assert!(CsCli::try_parse_from(["cs", "tunnel", "8080:3000", "8081:"]).is_err());
    }

    #[test]
    fn tunnel_lone_port_expands_to_both_ends_at_the_clap_edge() {
        let (_, specs) = parsed_tunnels(&["cs", "tunnel", "3000"]);
        assert_eq!(ends(&specs), vec![(3000, 3000)]);
    }

    #[test]
    fn tunnel_request_specs_stamp_proto_and_refuse_udp_and_a_repeated_listener() {
        let arg = |s: &str| parse_tunnel_spec_arg(s).unwrap();
        let specs =
            tunnel_request_specs(Proto::Tcp, vec![arg("8080:3000"), arg("0:3001-3002")]).unwrap();
        assert!(specs.iter().all(|spec| spec.proto == Proto::Tcp));
        assert_eq!(ends(&specs), vec![(8080, 3000), (0, 3001), (0, 3002)]);

        let err = tunnel_request_specs(Proto::Udp, vec![arg("8080:3000")]).unwrap_err();
        assert!(err.to_string().contains("not implemented"), "{err}");

        // The same desktop listener twice is refused before any round-trip;
        // the same devserver port twice and port 0 twice are not repeats.
        let err =
            tunnel_request_specs(Proto::Tcp, vec![arg("8080:3000"), arg("8080:3001")]).unwrap_err();
        assert!(
            err.to_string()
                .contains("desktop listener 127.0.0.1:8080 is named twice"),
            "{err}"
        );
        let err =
            tunnel_request_specs(Proto::Tcp, vec![arg("8080-8081"), arg("8081:9000")]).unwrap_err();
        assert!(err.to_string().contains("127.0.0.1:8081"), "{err}");
        assert!(tunnel_request_specs(Proto::Tcp, vec![arg("8080:3000"), arg("8081:3000")]).is_ok());
        assert!(tunnel_request_specs(Proto::Tcp, vec![arg("0:3000"), arg("0:3000")]).is_ok());
    }

    #[test]
    fn copy_parses_bare_and_with_mime_flags() {
        // A bare `cs copy` reads stdin and sniffs the type (no path arg).
        match CsCli::try_parse_from(["cs", "copy"]).unwrap().action {
            ShellAction::Copy { mime, html } => {
                assert_eq!(mime, None);
                assert!(!html);
            }
            other => panic!("unexpected parse for `cs copy`: {other:?}"),
        }
        match CsCli::try_parse_from(["cs", "copy", "--mime", "image/png"])
            .unwrap()
            .action
        {
            ShellAction::Copy { mime, html } => {
                assert_eq!(mime.as_deref(), Some("image/png"));
                assert!(!html);
            }
            other => panic!("unexpected parse for `cs copy --mime`: {other:?}"),
        }
        match CsCli::try_parse_from(["cs", "copy", "--html"])
            .unwrap()
            .action
        {
            ShellAction::Copy { html, .. } => assert!(html),
            other => panic!("unexpected parse for `cs copy --html`: {other:?}"),
        }
        // `--html` and `--mime` are mutually exclusive.
        assert!(CsCli::try_parse_from(["cs", "copy", "--html", "--mime", "text/html"]).is_err());
    }

    #[test]
    fn paste_parses_and_rejects_conflicting_prefer_flags() {
        match CsCli::try_parse_from(["cs", "paste"]).unwrap().action {
            ShellAction::Paste { text, html, image } => {
                assert!(!text && !html && !image);
            }
            other => panic!("unexpected parse for `cs paste`: {other:?}"),
        }
        match CsCli::try_parse_from(["cs", "paste", "--image"])
            .unwrap()
            .action
        {
            ShellAction::Paste { image, .. } => assert!(image),
            other => panic!("unexpected parse for `cs paste --image`: {other:?}"),
        }
        // The three representation flags are mutually exclusive.
        assert!(CsCli::try_parse_from(["cs", "paste", "--text", "--image"]).is_err());
        assert!(CsCli::try_parse_from(["cs", "paste", "--html", "--text"]).is_err());
    }

    #[test]
    fn pane_action_into_op_maps_each_variant() {
        assert!(matches!(
            PaneAction::Focus {
                pane_id: "p".into(),
                side: Some(PaneSide::B),
            }
            .into_op(),
            PaneOp::Focus { .. }
        ));
        assert!(matches!(
            PaneAction::CloseAll { force: true }.into_op(),
            PaneOp::CloseAll { force: true }
        ));
        // SplitDirArg maps to the wire SplitDir.
        match (PaneAction::Split {
            dir: SplitDirArg::Right,
            pane: None,
            focus: false,
        })
        .into_op()
        {
            PaneOp::Split { dir, .. } => assert!(matches!(dir, SplitDir::Right)),
            other => panic!("unexpected op: {other:?}"),
        }
        assert!(matches!(
            PaneAction::Equalize {
                pane: Some("p".into())
            }
            .into_op(),
            PaneOp::Equalize {
                pane_id: Some(ref pane)
            } if pane == "p"
        ));
        assert!(matches!(
            PaneAction::Swap {
                other_pane_id: "q".into(),
                pane: Some("p".into()),
            }
            .into_op(),
            PaneOp::Swap {
                pane_id: Some(ref pane),
                ref other_pane_id,
            } if pane == "p" && other_pane_id == "q"
        ));
    }

    #[test]
    fn pane_exec_markdown_lists_blocked() {
        let raw = r#"{"ok":false,"summary":"closed 1, blocked 1","blocked":[
            {"tab":"notes.md","reason":"unsaved changes"}]}"#;
        let out = render_pane_exec_markdown(raw).expect("render");
        assert!(out.contains("closed 1, blocked 1"), "{out}");
        assert!(out.contains("- notes.md: unsaved changes"), "{out}");
    }

    #[test]
    fn pane_layout_markdown_renders_panes_tabs_and_flags() {
        let raw = r#"{
            "activePaneId": "p1",
            "panes": [
                {
                    "id": "p1",
                    "active": true,
                    "activeSide": "b",
                    "sides": {
                        "a": {
                            "activeTabId": "t3",
                            "tabs": [
                                { "id": "t3", "kind": "file", "title": "notes.md", "dirty": true }
                            ]
                        },
                        "b": {
                            "activeTabId": "t4",
                            "tabs": [
                                { "id": "t4", "kind": "terminal", "title": "@@Alice", "live": true }
                            ]
                        }
                    }
                },
                {
                    "id": "p2",
                    "active": false,
                    "activeSide": "a",
                    "sides": {
                        "a": { "activeTabId": null, "tabs": [] },
                        "b": { "activeTabId": null, "tabs": [] }
                    }
                }
            ]
        }"#;
        let out = render_pane_layout_markdown(raw).expect("render");
        // Active pane is flagged; the inactive one is not.
        assert!(
            out.contains("## pane p1 (active, side B)"),
            "active heading: {out}"
        );
        assert!(
            out.contains("## pane p2 (side A)") && !out.contains("## pane p2 (active"),
            "inactive heading: {out}"
        );
        // Each side is explicit; active tabs and state flags survive.
        assert!(
            out.contains("| A | t3* | file | notes.md | dirty |"),
            "{out}"
        );
        assert!(
            out.contains("| B | t4* | terminal | @@Alice | live |"),
            "{out}"
        );
        assert_eq!(
            out.matches("| A | (empty) | | | |").count(),
            1,
            "empty A side: {out}"
        );
        assert_eq!(
            out.matches("| B | (empty) | | | |").count(),
            1,
            "empty B side: {out}"
        );
    }

    #[test]
    fn pane_layout_markdown_empty_is_short_line() {
        let out = render_pane_layout_markdown(r#"{"activePaneId":"","panes":[]}"#).expect("render");
        assert_eq!(out, "No panes.\n");
    }

    #[test]
    fn parses_terminal_close_by_name_or_group() {
        let cli = CsCli::parse_from(["cs", "terminal", "close", "--tab-name", "@@Alice"]);
        match cli.action {
            ShellAction::Terminal {
                action:
                    TerminalAction::Close {
                        tab_name,
                        tab_group,
                    },
            } => {
                assert_eq!(tab_name.as_deref(), Some("@@Alice"));
                assert_eq!(tab_group, None);
            }
            other => panic!("unexpected parse: {other:?}"),
        }
        // --tab-group is accepted too (whole-group teardown). The
        // "needs a selector" guard is a dispatch-time bail (like restart),
        // not a parse error.
        let cli = CsCli::parse_from(["cs", "terminal", "close", "--tab-group", "chan-team"]);
        match cli.action {
            ShellAction::Terminal {
                action: TerminalAction::Close { tab_group, .. },
            } => assert_eq!(tab_group.as_deref(), Some("chan-team")),
            other => panic!("unexpected parse: {other:?}"),
        }
    }

    #[test]
    fn terminal_write_accepts_named_submit_agents_and_rejects_unknown_agents() {
        let cli = CsCli::parse_from([
            "cs",
            "terminal",
            "write",
            "hello",
            "--submit=opencode",
            "--tab-name=@@Lead",
        ]);
        match cli.action {
            ShellAction::Terminal {
                action: TerminalAction::Write { submit, .. },
            } => assert_eq!(submit, Some(SubmitAgent::OpenCode)),
            other => panic!("unexpected parse: {other:?}"),
        }
        let cli = CsCli::parse_from([
            "cs",
            "terminal",
            "write",
            "hello",
            "--submit=kimi",
            "--tab-name=@@Lead",
        ]);
        match cli.action {
            ShellAction::Terminal {
                action: TerminalAction::Write { submit, .. },
            } => assert_eq!(submit.map(SubmitAgent::name), Some("kimi")),
            other => panic!("unexpected parse: {other:?}"),
        }
        let cli = CsCli::parse_from([
            "cs",
            "terminal",
            "write",
            "hello",
            "--submit=agy",
            "--tab-name=@@Lead",
        ]);
        match cli.action {
            ShellAction::Terminal {
                action: TerminalAction::Write { submit, .. },
            } => assert_eq!(submit.map(SubmitAgent::name), Some("agy")),
            other => panic!("unexpected parse: {other:?}"),
        }
        assert!(CsCli::try_parse_from([
            "cs",
            "terminal",
            "write",
            "hello",
            "--submit=unknown",
            "--tab-name=@@Lead",
        ])
        .is_err());
    }

    #[test]
    fn terminal_write_accepts_muse_as_a_submit_agent() {
        let submit = CsCli::try_parse_from([
            "cs",
            "terminal",
            "write",
            "hello",
            "--submit=muse",
            "--tab-name=@@Lead",
        ])
        .map(|cli| match cli.action {
            ShellAction::Terminal {
                action: TerminalAction::Write { submit, .. },
            } => submit.map(SubmitAgent::name),
            other => panic!("unexpected parse: {other:?}"),
        })
        .map_err(|err| err.kind());
        assert_eq!(submit, Ok(Some("muse")));
    }

    #[test]
    fn parses_terminal_team_new_with_config_and_script() {
        let cli = CsCli::parse_from([
            "cs",
            "terminal",
            "team",
            "new",
            "alpha",
            "--config",
            "spec.toml",
            "--script",
        ]);
        match cli.action {
            ShellAction::Terminal {
                action:
                    TerminalAction::Team {
                        action:
                            TeamAction::New {
                                dir,
                                config,
                                stdin,
                                brief,
                                mcp_env,
                                script,
                                ..
                            },
                    },
            } => {
                assert_eq!(dir, "alpha");
                assert_eq!(config.as_deref(), Some(std::path::Path::new("spec.toml")));
                assert!(!stdin);
                // Omitting --brief leaves it unset (the generic bootstrap).
                assert_eq!(brief, None);
                // Omitting --mcp-env leaves the field unset (server default OFF).
                assert_eq!(mcp_env, None);
                assert!(script);
            }
            other => panic!("unexpected parse: {other:?}"),
        }
    }

    #[test]
    fn parses_terminal_team_new_mcp_env_on_off() {
        let on = CsCli::parse_from([
            "cs",
            "terminal",
            "team",
            "new",
            "alpha",
            "--stdin",
            "--mcp-env",
            "on",
        ]);
        match on.action {
            ShellAction::Terminal {
                action:
                    TerminalAction::Team {
                        action: TeamAction::New { mcp_env, .. },
                    },
            } => assert_eq!(mcp_env, Some(McpEnvToggle::On)),
            other => panic!("unexpected parse: {other:?}"),
        }
        let off = CsCli::parse_from([
            "cs",
            "terminal",
            "team",
            "new",
            "alpha",
            "--stdin",
            "--mcp-env",
            "off",
        ]);
        match off.action {
            ShellAction::Terminal {
                action:
                    TerminalAction::Team {
                        action: TeamAction::New { mcp_env, .. },
                    },
            } => assert_eq!(mcp_env, Some(McpEnvToggle::Off)),
            other => panic!("unexpected parse: {other:?}"),
        }
        // Only on|off parse; a bogus value is a clap error, not a silent miss.
        assert!(CsCli::try_parse_from([
            "cs",
            "terminal",
            "team",
            "new",
            "alpha",
            "--stdin",
            "--mcp-env",
            "maybe",
        ])
        .is_err());
    }

    #[test]
    fn set_team_mcp_env_sets_root_key_before_members() {
        let input = "team_name = \"alpha\"\nhost_handle = \"@@Neo\"\n\n\
                     [[members]]\nhandle = \"@@Lead\"\ncommand = \"claude\"\nis_lead = true\n";
        // ON injects mcp_env = true at the root; the member table is preserved
        // and (per TOML) still serializes after the root scalar keys, so the
        // server parses it back into TeamConfig.mcp_env.
        let on: toml::Table = set_team_mcp_env(input, true).unwrap().parse().unwrap();
        assert_eq!(on.get("mcp_env"), Some(&toml::Value::Boolean(true)));
        assert!(on.get("members").and_then(|m| m.as_array()).is_some());
        // OFF writes it explicitly.
        let off: toml::Table = set_team_mcp_env(input, false).unwrap().parse().unwrap();
        assert_eq!(off.get("mcp_env"), Some(&toml::Value::Boolean(false)));
    }

    #[test]
    fn set_team_mcp_env_overrides_existing_value() {
        // An input that already turned it on is overridden by --mcp-env off.
        let input = "team_name = \"a\"\nmcp_env = true\n\n[[members]]\n\
                     handle = \"@@L\"\ncommand = \"claude\"\nis_lead = true\n";
        let out: toml::Table = set_team_mcp_env(input, false).unwrap().parse().unwrap();
        assert_eq!(out.get("mcp_env"), Some(&toml::Value::Boolean(false)));
    }

    #[test]
    fn parses_terminal_scrollback_tab_name() {
        let cli = CsCli::parse_from(["cs", "terminal", "scrollback", "--tab-name", "@@Alice"]);
        match cli.action {
            ShellAction::Terminal {
                action: TerminalAction::Scrollback { tab_name },
            } => assert_eq!(tab_name, "@@Alice"),
            other => panic!("unexpected parse: {other:?}"),
        }
    }

    #[test]
    fn terminal_scrollback_requires_tab_name() {
        // `--tab-name` is a required clap arg (the field is a plain String),
        // so omitting it is a parse error, not a runtime one.
        assert!(CsCli::try_parse_from(["cs", "terminal", "scrollback"]).is_err());
    }

    #[test]
    fn parses_terminal_team_load_script() {
        let cli = CsCli::parse_from(["cs", "terminal", "team", "load", "alpha", "--script"]);
        match cli.action {
            ShellAction::Terminal {
                action:
                    TerminalAction::Team {
                        action: TeamAction::Load { dir, script, .. },
                    },
            } => {
                assert_eq!(dir, "alpha");
                assert!(script);
            }
            other => panic!("unexpected parse: {other:?}"),
        }
    }

    #[test]
    fn resolve_team_dir_joins_relative_against_cwd_under_workspace() {
        // A bare name resolves cwd-relative within the workspace; "." is the
        // cwd's own workspace-relative path; a "../" normalizes lexically.
        // Synthetic non-existent paths exercise the canonicalize fallback, so
        // the test is filesystem-free and deterministic.
        assert_eq!(
            resolve_team_dir_in("alpha", Some("/ws"), Path::new("/ws/a/b")).unwrap(),
            "a/b/alpha"
        );
        assert_eq!(
            resolve_team_dir_in(".", Some("/ws"), Path::new("/ws/teams/x")).unwrap(),
            "teams/x"
        );
        assert_eq!(
            resolve_team_dir_in("../y", Some("/ws"), Path::new("/ws/teams/x")).unwrap(),
            "teams/y"
        );
    }

    #[test]
    fn resolve_team_dir_accepts_absolute_under_workspace_and_keeps_root_name() {
        assert_eq!(
            resolve_team_dir_in("/ws/teams/alpha", Some("/ws"), Path::new("/ws/elsewhere"))
                .unwrap(),
            "teams/alpha"
        );
        // A bare name at the workspace root stays that name.
        assert_eq!(
            resolve_team_dir_in("alpha", Some("/ws"), Path::new("/ws")).unwrap(),
            "alpha"
        );
    }

    #[test]
    fn resolve_team_dir_rejects_outside_workspace_and_bare_root() {
        // Escapes the workspace -> error.
        assert!(resolve_team_dir_in("/etc", Some("/ws"), Path::new("/ws")).is_err());
        assert!(resolve_team_dir_in("../../etc", Some("/ws"), Path::new("/ws")).is_err());
        // "." at the root resolves to the workspace root itself -> error (a
        // team needs a subdirectory; the server rejects an empty dir too).
        assert!(resolve_team_dir_in(".", Some("/ws"), Path::new("/ws")).is_err());
        assert!(resolve_team_dir_in("   ", Some("/ws"), Path::new("/ws")).is_err());
    }

    #[test]
    fn resolve_team_dir_passes_through_without_a_workspace_env() {
        // Outside a chan terminal ($CHAN_WORKSPACE_PATH unset) the dir is sent
        // verbatim, preserving the prior workspace-relative contract.
        assert_eq!(
            resolve_team_dir_in("teams/alpha", None, Path::new("/anywhere")).unwrap(),
            "teams/alpha"
        );
    }

    #[test]
    fn team_config_input_requires_exactly_one_source() {
        // Both sources -> error; neither -> error. (The single-source happy
        // paths read a file / stdin, exercised end-to-end by the handler.)
        assert!(read_team_config_input(Some("a.toml".into()), true).is_err());
        assert!(read_team_config_input(None, false).is_err());
    }
}
