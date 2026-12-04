# chan design

chan is a supercharged terminal emulator. This is the whole-system reference: what the product is, what builds it, and the rules that hold across all of it. It reads from the outside in:

- [What chan is](#what-chan-is) - the product, as six layers and the workspaces around them.
- [Components](#components) - the crates, apps and services, and the direction they depend in.
- [Runtime shapes](#runtime-shapes) - the same system run locally, as a devserver over a TCP tunnel, and as a devserver through a gateway.
- [The terminal](#the-terminal), [The workspace](#the-workspace), [The web apps and the desktop shell](#the-web-apps-and-the-desktop-shell), [Process metrics](#process-metrics) - how each part works.
- [State and ownership](#state-and-ownership), [Invariants](#invariants) - what is stored where, and the rules every component keeps.

It stays above the level of routes, flags and timeouts; those live in the code and in each crate's own design document, indexed in the root [README.md](README.md#design-documents).

## What chan is

The product reads as layers. Each one builds on the previous, and the same binary carries all of them. The diagram names them; the list after it describes each.

```mermaid
flowchart TB
  L1["1. Terminal emulator: tabs, split panes, sessions that outlive the view"]
  L2["2. Scriptable: cs over the control socket, the command launcher, the mouse, OSC 7501, Rich Prompt"]
  L3["3. Multiplexer: windows, panes, sides, named sessions; tmux -CC"]
  L4["4. One server, local or remote: embedded in the desktop, or a headless devserver"]
  L5["5. Devserver over a TCP tunnel: ssh -L, a VM port, a LAN address"]
  L6["6. Devserver through a self-hosted gateway: sign-in, sharing, always on"]
  W["Workspaces: search, editor, files, graph, dashboard, agent teams"]
  L1 --> L2 --> L3 --> L4 --> L5 --> L6
  L4 --> W
```

1. **A terminal emulator.** Terminals open in tabs and split panes inside windows. The terminal widget is `@chan/ghostty-web-ng`, chan's widget derived from ghostty-web over Ghostty's libghostty-vt compiled to WebAssembly. The workspace package contains the renderer, input handler and selection machinery chan uses, the vendored core and chan's binding. The session behind a terminal, its program and its scrollback, lives in the server process rather than in the view, so a window can reload, close, or attach from another machine and the shell keeps running.
2. **Scriptable, from the shell, the keyboard and the mouse.** Every chan terminal carries a control socket and the `cs` command, so a shell can drive the window that spawned it: open a file, split a pane, start a named terminal, type into another tab and read its scrollback, raise a survey, put bytes on the viewer's clipboard, upload and download files, export a document to PDF. The same actions sit behind the command launcher and configurable shortcuts for the keyboard, and behind pane menus, tab drag and drop and context menus for the mouse. Programs report back through the terminal too: the Program Status Protocol (OSC 7501) marks a tab as working, done or blocked, and the Rich Prompt composes Markdown and images into a program's input.
3. **A multiplexer of its own, and tmux.** chan's multiplexer is windows, panes with two sides, tabs, and named sessions that outlive their views and are listed, grouped and addressed by name. It also speaks tmux control mode: a `tmux -CC` run in a chan terminal, locally or through ssh, turns that tmux server's windows and panes into chan windows and panes, with tmux keeping the geometry.
4. **Local and remote, the same.** The process that owns terminals and workspaces is a server with an HTTP and WebSocket API. The desktop app embeds it for local work; `chan devserver` runs it headless on another machine. Browsers and desktop windows attach to either, and several viewers can share one session.
5. **A devserver over a TCP tunnel.** A devserver binds loopback by default and is reached over whatever TCP path already exists: an `ssh -L` port forward, a VM's or container's published port, a LAN address. The desktop stores the address and a connect script, runs the script in a control terminal, and opens the devserver's terminals and workspaces as native windows. Disconnecting leaves everything running there.
6. **A devserver through a gateway.** For an always-on, team-wide setup, a devserver dials out to a chan gateway with a personal access token, and the gateway publishes it at an origin of its own behind sign-in, to the owner and to the accounts the owner shares it with, from any browser or desktop. The gateway is a set of services you deploy on your own infrastructure. Nothing about chan is an online service, and chan itself is free and open source under the Apache 2.0 license.

Around the terminal, chan turns any directory into a workspace: content search, a Markdown editor with diagrams, slide decks and PDF export, a file browser with transfers, a graph of the project's links, tags, mentions and code, a dashboard, and teams of coding agents provisioned into named tabs. A workspace is commonly a git repository. A terminal window with no workspace behind it still browses and edits the machine's own filesystem and has a Dashboard with Metrics and About.

## Components

One repository builds everything: a Cargo workspace for the binaries and libraries, a separate Cargo workspace for the gateway, and an npm workspace for the web apps.

| Component | Role |
|---|---|
| `chan-workspace` | The core: a sandboxed filesystem facade, the workspace registry, the search index, the link graph, the watcher, and the per-workspace state under the chan home. |
| `chan-report` | Per-file language and line counts with COCOMO roll-ups, maintained incrementally and fed into the core. |
| `chan-metrics` | Fixed-cardinality process counters and metered I/O shared by serving and transport code. |
| `chan-library` | The host: workspace tenants and the shared terminal tenant under one server, the window registry, terminal sessions and their scrollback, and tmux connections. |
| `chan-server` | The serving layer: per-tenant HTTP and WebSocket routes, the embedded web apps, the control socket `cs` speaks, the MCP bridge, the devserver and its supervision. |
| `chan-shell` | `cs`: the control-socket wire contract and the client, shared by `chan` and the desktop. |
| `chan-llm` | The MCP server that exposes a workspace's files and search to agent CLIs. |
| `chan-tmux` | The tmux control-mode protocol: framing, notifications, commands and layouts, with no I/O. |
| `chan-systemd` | The systemd boundary: readiness and watchdog notifications, the fd store, unit rendering. |
| `chan-winpipe` | The Win32 boundary of chan's named pipes: the account SID, pipes that grant one account alone, and the owner of a pipe a client reached. |
| `chan-tunnel-proto`, `chan-tunnel-client`, `chan-tunnel-server` | The gateway tunnel: the wire contract, the dial side the devserver embeds, and the terminating side the gateway embeds. |
| `chan-wireguard` | The in-process WireGuard peer and TCP/IP stack the devserver's tunnel dial runs through (from a wg-quick file or gateway enrollment) and the desktop/mobile WireGuard fabric, with no interface or privilege on the host. |
| `chan-revtunnel` | Reverse port forwarding from a devserver to the connected desktop or phone app (`cs tunnel`). |
| `chan-tls` | Shared TLS trust for the Rust clients `crates/chan-tls/design.md` lists as its callers: the platform verifier on iOS, macOS and Windows, WebPKI system roots beside bundled roots elsewhere. |
| `chan` | The CLI binary: argument parsing, `chan serve`, the devserver verbs, workspace management, self-upgrade. |
| `desktop` | chan-desktop, the Tauri shell: native windows, the launcher, devserver and gateway connections. The same binary is the CLI when invoked as `chan`, `cs`, `chan-files` or `chan-edit`, and a terminal window as `chan-term`. |
| `mobile/common` | chan-mobile, the shared single-webview runtime: embedded loopback launcher, gateway and WireGuard transport policy, IPC and callback settlement. |
| `mobile/ios` | chan-ios, the Tauri iOS adapter: native webview and authentication sheet, WebKit proxy and cookie installation, Keychain, and lifecycle gestures. |
| `mobile/android` | chan-android, the Tauri Android adapter: WebView, Custom Tabs, ProxyController, CookieManager, Android Keystore, and lifecycle and Back hooks. |
| `web/packages/workspace-app` | The workspace SPA: terminal, editor, file browser, graph, dashboard, search, settings. |
| `web/packages/launcher` | The launcher SPA: the Computers screen that lists machines, workspaces and windows. |
| `web/packages/marketing` | The chan.app site and the user manual. |
| `gateway` | The gateway services: identity, profile, devserver-control, devserver-proxy, and the admin CLI. |

The dependency direction is the point of the split. `chan-workspace` owns no HTTP serving; its optional embedding model downloader takes TLS trust from `chan-tls`. `chan-library` composes workspaces and terminals without a frontend; `chan-server` wraps a tenant in routes and the embedded bundle; `chan`, `chan-desktop`, and the `chan-ios` and `chan-android` adapters drive the stack. The mobile adapters depend on `chan-mobile`, which never depends on either adapter. The gateway consumes the core only through the tunnel protocol, so the single-binary build never links Postgres or OAuth.

```mermaid
flowchart LR
  Browser["any browser"]

  subgraph Machine["your machine"]
    Cli["chan CLI + cs"]
    Desktop["chan-desktop"]
    Host["WorkspaceHost (chan-library)"]
    Server["chan-server (per-tenant router)"]
    Core["chan-workspace"]
    Spa["workspace app + launcher"]
  end

  subgraph Box["a machine you reach over TCP"]
    Dev["chan devserver"]
    Agent["agent CLI in a terminal"]
    TunC["chan-tunnel-client"]
    Wg["chan-wireguard"]
  end

  subgraph Gw["a gateway you run"]
    Identity["identity + profile"]
    Pg[("Postgres")]
    Proxy["devserver-proxy + chan-tunnel-server"]
    Ctl["devserver-control"]
  end

  Desktop -->|"embeds"| Host
  Host -->|"per-tenant mount"| Server
  Host -->|"launcher at /"| Spa
  Server --> Core
  Server -->|"rust-embed"| Spa
  Cli -->|"chan serve: loopback bind"| Server
  Browser -->|"HTTP / WS"| Server

  Desktop -->|"ssh -L or a direct address"| Dev
  Agent -->|"in-process MCP socket"| Dev
  Dev -->|"hands its router to"| TunC
  TunC ==>|"outbound tunnel"| Proxy
  TunC -.->|"optional: the dial runs inside"| Wg
  Wg -.->|"UDP to the proxy node's kernel WireGuard"| Proxy
  Proxy -->|"substream per request"| Dev

  Browser -->|"{owner}--{disc}.{proxy}.proxy.{domain}"| Proxy
  Browser -->|"gw.{domain}: sign-in, sharing"| Identity
  Identity --- Pg
  Proxy -.->|"access check"| Identity
  Proxy -.->|"admission, fleet view"| Ctl
  Desktop -.->|"roster, entry"| Identity
```

## Runtime shapes

### Local

chan-desktop embeds a `WorkspaceHost` and serves every local workspace from one loopback listener, each tenant under a path prefix keyed to its directory, each window a native webview opened on a tokened URL. The launcher is a second webview toggled over the content of any window, not a window of its own. Without the desktop, `chan serve PATH` serves one workspace to a browser on loopback behind a per-workspace bearer token. When a desktop or a devserver of the same user is already running, `chan serve` hands the workspace to it and exits instead of binding a second server, so a workspace has exactly one serving process.

### A devserver over a TCP tunnel

`chan devserver start` installs the devserver as a user service, systemd on Linux, launchd on macOS, chan's own daemon elsewhere, listening on loopback with a persisted bearer token. It hosts a library of workspaces and standalone terminals and keeps them running whether or not anyone is connected. The desktop's Computers screen stores a devserver as an address plus a connect script. Connecting runs the script in a control terminal (`ssh -L`, `limactl shell`, `wsl`, or nothing for a LAN address), reads the token the supervisor prints, and from then on the devserver's windows appear beside the local ones. The systemd unit uses `NotifyAccess=main` for a plain binary and `NotifyAccess=all` for an AppImage, whose runtime may fork before starting the server; `all` admits readiness, watchdog and fd-store notifications from any process in this user service's cgroup. If the server's parent executable is that AppImage runtime, the server announces `MAINPID` in the same datagram as `READY=1` and accepts watchdog and inherited descriptors addressed to that verified parent (including its `LISTEN_PIDFDID` when supplied). The wrapper remains main during startup, so its exit exposes a startup failure promptly. A stop or start timeout during that window reaches the wrapper first. The child arms a Linux parent-death SIGTERM after verifying that parent, checks the PID again to close the arm race, and clears the signal after readiness. Parent loss during startup stops the child promptly; the readiness call also refuses an already reparented child. Before the server installs its signal watcher, that SIGTERM ends the child immediately; no terminal has been restored or parked yet. systemd signals the ready server but cannot wait for or directly track that non-child: the AppImage unit's `ExecStop` sends it `SIGTERM` and polls for exit for up to 30 seconds, below `TimeoutStopSec=40s`, so graceful shutdown can seal parked terminals before the final kill step. When parked terminals keep the cgroup populated, an unprompted server exit is detected by the watchdog within 30 seconds and even a clean exit becomes a failure/restart; if the cgroup empties instead, systemd may mark the unit successful without restarting it. Other launches keep the ordinary own-PID checks and direct-child supervision. Under systemd, a restart of the devserver keeps every terminal alive: PTYs and scrollback are parked in the fd store and picked up by the new process. Reverse port forwarding (`cs tunnel`) rides the same connection, so a port on the devserver can be reached from the desktop machine without a second ssh session.

```mermaid
sequenceDiagram
  participant D as chan-desktop
  participant C as control terminal
  participant J as chan devserver join (remote)
  participant S as devserver service (remote)
  D->>C: run the connect script (ssh -L 9901:localhost:8787 host chan devserver join)
  C->>J: ssh session, port forward up
  J->>S: ensure the service is running
  J-->>C: launch URL and CHAN_DEVSERVER_TOKEN line on stdout
  C-->>D: token scraped from the control terminal
  D->>S: HTTP and WS over the forwarded port, bearer token
  S-->>D: window feed: terminals and workspaces as native windows
```

*Connecting to a devserver: the connect script runs in a control terminal, the join supervisor prints the token, and the desktop attaches over the forwarded port.*

### A devserver through a gateway

With `--tunnel-url` or `--tunnel-gateway` and a personal access token, the devserver dials out to a gateway and holds one long-lived connection. The gateway validates the token, admits the registration, and publishes the devserver at an origin of its own, `{owner}--{disc}.{proxy}.proxy.{domain}`, where the launcher and every workspace tenant are served exactly as they are locally. Browsers sign in at the gateway's identity origin; the desktop signs in once per gateway and lists the account's own and shared devservers on the Computers screen. A share grants a whole devserver. The devserver machine needs no inbound port, no DNS and no TLS of its own; the gateway terminates TLS and fronts the tunnel. The devserver's tunnel dial, the desktop's HTTP clients, WebSocket feeds and updater, the mobile app's Rust gateway and devserver clients, and the gateway's WireGuard agent verify the gateway with one trust decision, built in `chan-tls` ([crates/chan-tls/design.md](crates/chan-tls/design.md)): the operating system's verifier on iOS, macOS and Windows, the system's CA bundle beside the bundled Mozilla roots on Linux, and Android's system CA directory beside those bundled roots, without user-added CAs. A gateway behind a private CA verifies once the selected verifier trusts that CA. The gateway is self-hosted: its services ship as Debian packages and container images, and the maintainer's deployment at chan.app is an experimental instance of the same code with sign-in off by default, not a hosted product. The system design is [gateway/design.md](gateway/design.md).

The desktop, mobile apps and devserver can reach a gateway through an in-process WireGuard tunnel. Endpoint resolution runs in the background and is refreshed before handshake attempts; neither starting the tunnel nor binding the desktop's proxy waits for DNS. The desktop stores enrolled gateway tunnel parameters separately from one owner-only private-key file, builds one tunnel per enrolled ingress in memory with the shared client key and address set, and retains the active tunnels and their connection state for the launcher. Each ingress routes its own host names. Connect discovery reconciles the public parameters and atomically updates the routes without a new sign-in or a private-key write, retaining unchanged tunnels. A headless devserver enrolls its own X25519 key through `chan devserver enroll --gateway URL` or automatically on first start with `--tunnel-gateway URL` (`--gateway`), authenticating with its `tunnel`-scoped PAT against `POST /devserver/v1/wireguard/enroll`. It keeps the private key in an owner-only `wireguard.key` file and the public parameters and ingress list in `gateway.json` under `<CHAN_HOME>/devserver/`. Its connector maps the tunnel URL's hostname onto the enrolled ingress tunnel IP while preserving TLS SNI and HTTP/2 `:authority`, fails over across proxy ingresses on connect failure, refreshes ingress metadata from discovery when dials fail, and falls back to persisted `gateway.json` if discovery is temporarily unreachable at restart. Hand-written WireGuard files retain their single-tunnel meaning. The tunnel's resolver and retry contract is in [crates/chan-wireguard/design.md](crates/chan-wireguard/design.md), and the desktop routing and startup contract is in [desktop/design.md](desktop/design.md#the-wireguard-fabric).

## The terminal

A terminal session is a PTY the library spawns, or a tmux pane it mirrors, registered under the tenant that owns it, named, grouped and listed. The session keeps its own scrollback ring in the server, so attaching a view replays what was missed, and several views can be attached at once with the visible ones deciding the size. `cs terminal` creates, lists, writes into, restarts, closes and reads sessions by name or group; writes are queued and delivered when the target is idle, with a submit chord chosen per agent so a message to a coding agent becomes one turn.

Each Ghostty view keeps its parsed screen and fractional viewport position in `@chan/ghostty-web-ng`. The widget owns output following and find (`term.search`), and publishes parsed writes and resizes before painting; it updates find's state on each of them before its change listeners run. The app's listener of those events is secret masking, and the terminal tab follows find through `term.search.onChange`. These are transient viewing-client state, separate from the server's session and scrollback ring. The adapter contracts are in the [workspace app's design](web/packages/workspace-app/src/design.md#the-terminal-surface).

The library paces its PTY readers by the output each attached WebSocket has finished sending; the server advances that sent cursor and keeps reading input while a send waits. A view that stops advancing releases its hold after a bound and recovers on the same socket from the retained ring, with an exact missed-byte count and current session state, once its client reports what it was sent; a client that keeps sending frames and still reports no progress for that bound is closed with 1013 and redials. A redial of the same life that echoes its parsed cursor resumes as that recovery does, with the raw delta from its cursor on either screen and the recovery's mode reconciliation when it missed bytes, so no mode its program changed while the socket was down stays on the view; after a loss, the session frame of either names the screen the replay starts on, for the client to switch to first. A redial across a session restart gets the restart's reset. A lossy fd-store restore resets a predecessor view before replaying a non-empty retained ring, including a zero-missed answer, so retained rows and kitty pushes are applied once. A skipped alternate-screen replay and an empty normal-screen ring get no pre-session reset. Exact restores and live-generation continuations gain no reset. Fresh views retain cached keyboard modes only with matching session and generation provenance. After a recovery that began on a kept alternate view, the tab clears its observer's alternate kitty flags and stack when `ready`, or a later non-reconciling session frame, finds the view on normal. tmux panes share the bounded recovery but do not pace their producer. The credit, lifecycle and replay ownership are in [chan-library's design](crates/chan-library/design.md#terminal-sessions), and the socket ordering and recovery frames are in [chan-server's design](crates/chan-server/design.md#terminals).

A non-empty lossy replacement erases rows outside the retained ring, even when no missed bytes are reported. A fresh alternate-screen view cannot recover unprovable cached keyboard modes because it replays no ring bytes; a tab closed across a lossy restore also drops the running program's cached modes on reload when the generation changes. Without renegotiation, Shift+Enter falls back to a plain newline (LF) and Ctrl/Cmd+Enter to a plain return (CR). The missed-byte notice appears above reconstructed rows even when the missing bytes were at the tail. Replacement cannot preserve pre-ring negotiation or a lost-tail disable after a retained enable. If the lost span holds a program's pop and exit, a next program that enters alternate without negotiating can still inherit its predecessor's observer flags and stack when recovery ends there.

The library also owns an ordinary PTY's transient program reading: an OSC 0/2 title and the local foreground command name, with the shell included and Windows limited to titles. A tenant-owned sampler covers quiet sessions; the title expires on observed foreground or command changes, subject to the attribution limits of a byte stream with no writer identity. The server sends the retained pair in the terminal socket's session snapshot and coalesces changed pairs into generation-tagged `program` frames, including a clear before exit. The reading is independent of terminal names, rename acknowledgements, tmux names and OSC 7501 records, and is neither persisted nor reconstructed from replay. The sources, cadence and attribution contract are in [chan-library's design](crates/chan-library/design.md#terminal-sessions).

The terminal session prelude describes the PTY on the server independently of the viewing platform. Native Windows sessions report ConPTY and the Windows build number when known; other platforms and tmux pane sessions omit that optional metadata. The wire fields and their absence semantics are specified in [chan-server's design](crates/chan-server/design.md#terminals).

Programs speak to the tab through the Program Status Protocol (OSC 7501): one record per reported id, with working, done, blocked and error states, shown as marks on the tab and readable from `cs terminal list`. The Rich Prompt is a Markdown editor over the terminal for prompts longer than a line, with pasted images carried as attachments and queued like any other write. `cs copy` and `cs paste` reach the clipboard of the machine viewing the window, and `cs upload` and `cs download` move files between the viewer's machine and the terminal's host, wherever each is.

tmux control mode is off by default. Once enabled, a `tmux -CC` marker from a tmux run directly in the terminal is accepted at once; one printed by another foreground program, such as ssh to a remote tmux, raises a banner the user answers. From then on the connection is a card on the Computers screen, each tmux window is a chan window labelled with its tmux name until the user labels it, each tmux pane a session of the same tenant named by its own foreground command, never by a title a shell or a program gave the pane, and tmux owns the layout: chan asks tmux for every split, resize and new window and draws what tmux reports. The protocol lives in `chan-tmux`; the gate and the connection in `chan-library`.

Teams put a configured set of agents into named tabs of one group from a single TOML config, with a generated bootstrap document and task and journal directories inside the workspace. Agents coordinate through `cs`: pokes into each other's tabs, scrollback reads, surveys to the host. The in-process MCP server exposes the workspace's files and search to agent CLIs through a socket, discovered from environment variables that are off by default. See [.agents/orchestration/README.md](.agents/orchestration/README.md).

Extensions are local programs declared under the chan home. chan spawns each when serving starts, reverse-proxies its loopback HTTP app into a sandboxed iframe tab, and lists it under Apps; the program never holds chan's API authority. See [docs/extensions.md](docs/extensions.md).

## The workspace

Any directory can be registered as a workspace; the registry lives in `~/.chan/config.toml`, or under `CHAN_HOME`. Everything chan derives from a workspace, the search index, the graph, the reports, window layouts and drafts, lives under the chan home keyed by the workspace, never inside the directory. One process holds a workspace's writer lock at a time, which is why `chan serve` hands off to a running host rather than racing it.

`chan-workspace` is the core. Every read and write of user content goes through its facade: paths are sandboxed under the registered root through a capability directory handle, writes are atomic, and symlinks, FIFOs, sockets and devices are refused. The same core backs the standalone terminal window's view of the whole machine (`MiniWorkspace`, rooted at `/` with the home directory protected, stricter on deletes and moves) and chan's own sidecar records. The index is tantivy BM25, with optional dense embeddings behind the `embeddings` feature; the graph is sqlite, built from Markdown links, wiki links, tags, mentions and contacts, plus directories and the code reports' languages. A recursive watcher keeps both current and publishes change frames to every window.

A workspace root has three states, and the distinction matters: healthy, gone (deleted or replaced, a terminal condition the user clears by turning the workspace off and on), and unreachable (a network filesystem answering transport errors). Nothing is torn down on an unreachable root: open documents keep their buffers, the launcher row reads `unavailable`, and a remount at the same path is adopted in place once the directory proves to be the same one.

The apps over a workspace are the editor (CodeMirror 6, Markdown rendered live with Mermaid and Excalidraw diagrams, slide decks, JSON and CSV views, PDF export), the file browser with drafts and transfers, the graph, the dashboard, search, and settings. The editor's design is [web/packages/workspace-app/src/editor/design.md](web/packages/workspace-app/src/editor/design.md); the core's is [crates/chan-workspace/design.md](crates/chan-workspace/design.md).

## The web apps and the desktop shell

chan-server embeds two Svelte SPAs through rust-embed: host debug builds read them from disk per request, while release builds and Android debug builds bake them into the binary. Android enables rust-embed's `debug-embed` only for its target because device processes cannot read the host's build paths. The workspace app is the per-tenant fallback; the launcher is served at the root of every host. Asset URLs are relative, and the served shell carries the tenant's path prefix in a meta tag, so the same bundle works on the desktop loopback, on a devserver under a tenant prefix, and through the gateway, which forwards paths unchanged. Misses on `/api/*` and `/ws` are real 404s, never the SPA shell. The desktop appends what it knows about the WebKit process's renderer and GPU to each window's URL; the empty-pane animations read the GPU answer to choose the right path on Linux.

chan-desktop is a Tauri shell. It owns windows, the launcher webview, the devserver and gateway registries, the control terminals, native clipboard and file dialogs, and the CLI handoff socket a terminal `chan serve` reaches, as do `chan-files` and `chan-edit` from a shell outside chan to open a path in a standalone window, whose endpoint also keeps one desktop per user through an account-owned file claim (on Windows, a checked owner-only lock under the local profile; the named claim pipe is only a boot marker): a second launch asks the running desktop to come forward, or to open the paths the launch was given in a standalone window, and exits. A desktop install is also the CLI: invoked as `chan`, `cs`, `chan-files` or `chan-edit` it dispatches the CLI before any GUI init, and invoked as `chan-term`, the command xdg-terminal-exec runs, it opens a shell in a window of the running desktop, starting the desktop when none runs, or a command in one terminal window of a process of its own. It owns the `~/.local/bin` shims of those names (the last three on Unix). Its design is [desktop/design.md](desktop/design.md); the frontend's is [web/packages/workspace-app/src/design.md](web/packages/workspace-app/src/design.md).

On Windows, a handoff client authenticates the connected pipe's owner and passes foreground permission before a request that can open or raise a window, including connecting a devserver. A refused grant does not cancel the request. Connect-only probes and administrative requests grant no permission.

The local desktop's `cs window new` mints a window through the desktop bridge, then chan-server waits up to ten seconds for its id to be live in the calling tenant's session registry before returning it to the shell. This makes the id immediately usable by `--window` commands; native focus remains the operating system's decision. A connection timeout exits 124 and names the id without deleting its record. A devserver has no desktop window-management bridge, even when a desktop views its windows.

The shared `chan-mobile` runtime in `mobile/common` runs the embedded loopback server and launcher in one WebView without CLI personalities, native multi-window management or local terminal seeding. The embedded server answers its own pages only: a request must name the listener's own `127.0.0.1:<port>` as `Host`, and one that carries `Origin` must carry the launcher's own origin, so a DNS-rebinding page, or a request that names any other origin, another loopback port's included, is refused before routing, WebSocket upgrades too, whatever bearer it holds; a request that names no origin (an image, a script, a frame or a navigation) is routed, and carries no bearer the server honours. The launcher's own events (its notices, sign-in results, the serve-set signal, Abandon's and the show-computers card) go out only while the page the WebView shows is a launcher that proved its listener on the current load (on the iPhone, a navigation away that fails before it loads leaves the launcher showing, and it proves its listener again), since Tauri cannot hold an event back from another page's listener; the recovery state, which names a gateway and its error, goes only to a page it affects, and the terminal opacity, which devserver pages use, goes to every page. It owns the gateway roster and window feed with link-health pings while foregrounded, IPC command vocabulary, exact-origin capability minting after validated entry (and for the launcher's own loopback origin at boot and at each move to a fresh port, since no static capability names a remote origin), callback settlement, PAT and WireGuard enrollment policy, and the userspace WireGuard tunnel plus stable loopback CONNECT proxy. Opening a rostered devserver installs confirmed gateway session cookies before navigating the WebView to its tenant URL; returning to Computers clears the selected remote page, while closing a remote window discards its library record and returns to the launcher. A devserver saved by address connects directly, with no connect script: the person pastes its https address with the token `chan devserver status --url` prints, such as `https://<machine>.<tailnet>.ts.net/?t=<token>` once `tailscale serve --bg 8787` fronts the devserver; the unauthenticated health probe checks the management protocol, and the window list rides the workspace poll since there is no gateway feed. A connect refuses plain http and an address that is the phone itself (a loopback, unspecified or `localhost` host, which is what the devserver's own status URL names) with that hint: anyone on the network can answer plain http, a tailnet address is carrier-grade NAT when the VPN is off, and Android loads plain http only from loopback. An accepted address's pages get the native commands. A devserver page's `cs tunnel` is answered as on the desktop, on the phone's loopback only, at most eight at once and in the foreground only (crates/chan-revtunnel/design.md, On a phone). An edit that moves a row to another origin clears its saved token unless a new one is pasted with it. A devserver that refuses the token, as it does once it rotates the token (at a start after 30 days, or on `chan devserver rotate-token`), is named as such at connect; when the poll meets the refusal the row disconnects with a notice that asks for the current token, shown at once on a launcher whose notice listener is up, or else, as when the phone shows a page or the launcher is still loading, once the next launcher page's listener is. On the first start without its marker, the app clears the WebView's HTTP caches and service workers before the launcher first loads (iOS shows a native starting page while WebKit clears; Android deletes the WebView cache directory before any WebView exists), keeping local storage and cookies, so no asset or service worker an older build or a past holder of the loopback port cached reaches the launcher; a clear that fails or times out lets the launcher load once over what is cached and runs again at the next start. Native HTTPS, WebSockets and WebView traffic use the proxy for protected ingresses, retaining host and address protection when routes stop or fail. Public non-ingress nodes remain direct unless an explicit full-route policy covers their addresses; retained full-route protection denies direct access after removal until restart or an admitted replacement route. Mobile enrollment requires the gateway's `wireguard.mobile_enrollment` capability; a generated unenrolled key requires interactive sign-in even with a cached PAT, and startup parks for that sign-in. Generated private keys stay in owner-only files, kept out of iPhone backups (the key directory is marked excluded at each start and after each key), while public enrollment parameters and the PAT are kept before routing activates. An exposed key with an uncertain enrollment outcome requires a fresh key before retry; failed activation retains the kept credential. Automatic enrollment refuses advertised IPv4 or IPv6 default routes so public identity stays reachable.

Foreground recovery challenges the loopback listeners with fresh nonces and process-private identity keys before it permits credential-bearing polls or reports ready. The native barrier does not itself hold bearer requests an already loaded launcher page sends before proof finishes. The embedded answer binds the nonce to both TCP endpoints, so a foreign listener that relays to the real router cannot prove ownership of the probed connection. A healthy listener stays bound, preserving its accepted streams and avoiding a port-theft gap. For the embedded listener, a wrong proof, any connection error except its own `WouldBlock`, or a timeout triggers a restart. For the proxy, a wrong proof or connection error triggers a restart; `WouldBlock` and `Other` are unknown, and three timeouts at least one second apart trigger a restart. If embedded ownership is unproved, the proxy refuses new loopback destinations and a launcher page leaves for a fixed native error page; a remote page leaves only when proxy ownership is unproved. The launcher's bearer rotates when listener ownership is unproved; the saved port is retired and the embedded listener binds a fresh port before navigation resumes. Retired ports are persisted in a bounded set so a later start avoids prior unproved origins, and the launcher never takes a port a `cs tunnel` listener held either (`crates/chan-revtunnel/design.md`, "On a phone"). The app draws a fresh port itself, at random from 49152 to 65535, rather than asking the OS, which hands out neighbouring ports on Darwin, and the bind fails rather than take an excluded port. A start that cannot read the settings excludes nothing; the next start that reads them passes over a saved port a tunnel held. Once a proof fails, a later positive probe of that same origin cannot reopen it; a fresh listener must pass proof first. A failed rebind leaves no accept listener, so native polls remain paused until a later positive proof; cancellation of the caller does not interrupt an embedded or proxy close/rebind already in progress. Boot proves both listeners before it opens the loopback launcher; on failure it starts at the native page and retries. Each gateway has its own cancelable retry worker. Once the foreground resumes, reconciliation can unpark a route before a fresh authenticated tunnel answer; protected traffic still traverses that tunnel and a native devserver request has a five-second HTTP bound while a new proxy CONNECT has a 30-second bound. A running tunnel is reused so a long offline period alone does not discard streams. The launcher may request recovery for all gateways, while an authenticated remote page may request it only for the gateway currently selected in the WebView; concurrent requests for the same scope share one run, a successful completed request answers `tooSoon` for 30 seconds while a failed request repeats its error, and an actual listener restart is throttled. Native `reload_window` reloads only the WebView's current page, proves the listeners before reloading the launcher, throttles repeats on that page, and ignores the page's `tokenStored` hint. A person reaches the reload on a phone from Reload window in the hamburger of a pane's strip or, in a tmux window, whose panes draw no strip, in the menu of the bar's tmux badge, rows only the phone apps show since they have no address bar and iOS no right-click, and from Reload in the launcher's command launcher. Where the page has the native commands these run its recovery (`mobile_recover_connection`) first, which a direct devserver's page scopes to the local listeners; a page without them reloads itself. Recovery state events carry a monotonically increasing sequence, phase, and optional gateway id or error, without a token or URL. A `listeners-ready` event reports listener proof and whether either listener was replaced. A gateway `ready` event follows the gateway's tunnel refresh, with no status read after it: every ingress answered through its new sockets, or an attempt's 12-second wait ended with at least one answered and none failed; a gateway without WireGuard is ready with no refresh. The event signals a library change without claiming a listener replacement. An ingress has one refresh at a time: an attempt that stops waiting leaves it running for the next attempt to join; an answer is kept until its gateway's refresh succeeds; after a wait that timed out, a retry's backoff ends once a refresh answers and none failed; a refresh still running at a ready serves only a recovery that joins it before it answers; and a background aborts every refresh and refuses new ones until the wake. Every recovery event carries `phase`, `sequence`, `affectsCurrentPage`, `gatewayId`, `error`, and `replaced`; sequence assignment and emission are serialized, and page impact is computed at emission. The foreground barrier releases after listener proof and global poll resumption; gateway workers continue and report through events.

The phone's embedded launcher manages remote gateways and devservers but has no local workspace or terminal tenant. Its local workspace and window-mint requests answer 403, and its tenant builder cannot construct file or program routes. The launcher fallback answers 404 for common unmounted tenant paths; that response shaping is not a tenant access boundary. Existing local workspace and window rows remain on disk but are not mounted or shown by the phone host; desktop and devserver hosts retain their own local tenant policy.

The `chan-ios` adapter in `mobile/ios` owns `ASWebAuthenticationSession` for the `chan://auth/callback` PKCE redirect, WebKit proxy and cookie APIs, Keychain PAT storage, and the left-edge Back gesture. The shared boot builds the iOS main webview with no keyboard accessory view (Tauri's `with_input_accessory_view_builder` returning none), so the keyboard carries no previous/next/Done bar; the terminal's key bar and the editor's keyboard bar each carry their own hide-keyboard key. Its WebView proxy requires iOS 17 or later for WireGuard; earlier systems retain plain HTTPS and refuse protected access. The system authentication session stays outside the app proxy. Backgrounding suspends roster polling and the window feed; foregrounding reconciles WireGuard.

The `chan-android` adapter in `mobile/android` installs Android `filesDir` as the app-data root before common boot, then gives the shared runtime its platform-generated Tauri context. Android owns the JVM global references and UI dispatcher, WebView `ProxyController` confirmation, `CookieManager` callback chain, Chrome Custom Tabs and `chan://auth/callback` delivery, Android Keystore PAT storage, and lifecycle and System Back hooks. Its manifest disables backup and allows cleartext only to loopback. Cookie origin locks remain held through a caller timeout until native completion; PAT work is serialized off the Java UI thread with bounded caller waits. Custom Tabs backgrounding suspends protected transport and polls, and foreground recovery finishes before callback settlement. Both platform adapters keep the browser proxy and callback boundary fail closed.

The terminal platform module in chan-library owns AppImage environment reconstruction for terminals, host commands and new AppImage launches. CLI personalities re-execute with a clean loader value before dispatch; extensions and host systemd tools use the terminal scrub. chan-server supplies that scrub to chan-systemd's command preparation hook, keeping package environment policy out of the low-level systemd crate.

On Windows, chan-library resolves discovered shells through the filesystem and owns the background-command constructor shared by shell discovery, server extensions and desktop registry helpers. Those helpers start without console windows; interactive shells start through ConPTY.

External links cross the desktop boundary through a limited URL command on the same window and origin grants as the page's other native actions. The editor, dashboard and About page, native menus, launcher and sign-in share the desktop's host opener; an AppImage starts the host handler with the same environment scrub as a terminal. Pages have no direct opener-plugin grant. The command and capability contract is in [desktop/design.md](desktop/design.md#exact-origin-trust-and-native-ipc).

Managed native windows ask before a last-shown close quits the application, including title-bar, empty-window and standalone shell-exit paths. The desktop owns actual native visibility and process-owned session counts; the page supplies current occupancy. Ordinary standalone native terminals persist an optional incarnation/session-generation claim in the owning library so exit cleanup can retain a pending decision across a missed feed or host restart. Keep retains exited output or an empty pane without a replacement shell; accepted Close revalidates identity and admission before ordinary discard. Browser windows, moved terminals, workspace pane exits, control/tmux surfaces and the separate terminal process keep their own lifecycle. Absent claim state and absent older commands preserve legacy behavior.

## Process metrics

The outer server router owns a metrics runtime shared by its launcher and all tenants. One worker samples process and subsystem counters every second into a bounded ten-minute memory history; a separate worker scans chan-home storage while someone reads it. Dashboard, `chan metrics`, and an optional socket-activated source for Linux `systemd-report` read the same cache. The source queries the running devserver and never owns collection or starts that devserver. Measurement scopes, the HTTP contract, and example user units are in [docs/metrics.md](docs/metrics.md).

## State and ownership

Library-managed pages name their library and window explicitly on event attach and layout writes. The serving tenant checks that identity against its host's local window registry and its own tenant prefix. A sleeping page that missed discard receives the existing discard notice on attach, and a later layout PUT is refused before persistence; both retire the page's layout-saving and event-watching lifecycle. Ordinary browser and older unmarked pages retain their behavior. Unreadable ownership state remains retryable. This membership read is bounded: it does not serialize a discard with a PUT already accepted for writing.

| State | Owner |
|---|---|
| Workspace registry, index, graph, reports, trash, drafts, window layouts | chan-workspace, under the chan home |
| Window records, terminal sessions, scrollback, tmux connections, client sessions | chan-library, in memory, with window records persisted |
| Workspace bearer tokens, server and editor preferences, extension declarations | chan-server, under the chan home, secrets at mode 0600 |
| Devserver token, its shared terminal tenant's token, enabled workspace set | the devserver's state under the chan home, tokens at mode 0600 |
| Desktop config: devservers, gateways, window placement, viewer privacy | chan-desktop, under the chan home |
| Mobile config: gateways, devservers, native trust, gateway PATs | chan-ios, config under the chan home (`.chan` in Application Support on iOS unless `CHAN_HOME` is set) and gateway PATs in the iOS Keychain |
| Browser viewer privacy | localStorage per origin; individual reveals in sessionStorage per tab |
| Launcher screen and badge positions | sessionStorage per browser tab or native launcher webview |
| Accounts, tokens, grants, policy, audit | the gateway's profile service, in Postgres |

Every app-level write uses the same atomic-write discipline as workspace content.

Privacy mode is a viewing-client policy, controlled in Settings > Global. Desktop windows share the desktop's persisted policy across local and remote origins; browser tabs share it only within one origin. It conceals connection details in the Computers UI and connection/retry screens, and the host name and chan home path on the Dashboard's Metrics slide and the workspace root path on its Workspace slide, with explicit per-field reveals; it names windows and workspaces generically in the workspace app's command launcher, and can opt into the existing terminal secret masker. It does not modify the serving tenant's preferences or detect recording automatically. The bridge and presentation contract are described in [desktop/design.md](desktop/design.md#privacy-mode).

## Invariants

- **The workspace is the boundary.** No code touches user content with `std::fs` directly; it goes through a `chan-workspace` facade, and the tenant decides which facade a window gets.
- **One binary, no runtime dependencies.** No Node.js, Python or daemons at runtime; the web apps embed at build time; the Linux CLI tarball is statically linked.
- **Local first, remote by opt-in.** Servers bind loopback by default behind bearer tokens stored at 0600, with no TLS at the local hop. A non-loopback bind and the gateway tunnel are explicit flags. Through the gateway, local bearer auth is bypassed only for requests the gateway authenticated and forwarded with a signed caller assertion.
- **One serving process per workspace.** The writer lock, the desktop handoff and the devserver's discovery socket exist so that `chan serve`, the desktop and the devserver never serve the same directory twice.
- **Agents connect over MCP, nothing else.** There is no in-app chat, no agent HTTP surface, and chan writes no agent CLI's config files.
- **Errors stay local to their crate.** Each request-handling crate has its own error enum mapped to precise HTTP statuses, with short public messages and the detail in logs; there is deliberately no error type shared between the core and the gateway.

## Further reading

The per-crate and per-surface design documents are indexed in the root [README.md](README.md). The user manual at [chan.app/manual](https://chan.app/manual/) describes the same product from the outside and links back here. Contributor standards start at [.agents/README.md](.agents/README.md).
