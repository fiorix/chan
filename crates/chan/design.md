# chan design

`chan` is the binary crate at the top of the Cargo workspace: the command line of the product. It parses arguments, sets up tracing, dispatches one subcommand and exits, except for the two subcommands that become a resident server, `chan serve` and `chan devserver`. It owns almost no domain logic of its own. Every registry mutation and workspace-content operation goes through `chan_workspace::Library` and `Workspace`; every HTTP, WebSocket and embedded-app concern goes through `chan-server`; MCP goes through `chan-llm`; the `cs` control client is `chan-shell`. This crate is the thin seam that wires those libraries to a command line and to a process lifecycle.

The help text in `src/help.rs` and the clap doc comments in `src/cli.rs` are the authoritative reference for every command, flag and example, and `chan dump-skill` renders the agent manual from the same text. This document stays at the level of the dispatch model, the handoff order, the supervision backends and the decisions behind them.

## Scope

In scope:

- The clap surface: `Cli`, `Command`, the per-noun sub-enums and the help text.
- One async entry point, `run(args, Personality)`, dispatched in-process by both the standalone `chan` binary and chan-desktop.
- The per-subcommand handlers, one module each: orchestration that resolves a workspace, calls a library and prints a result.
- Mounting `chan-server` for a standalone `chan serve PATH` and for the headless `chan devserver`.
- The devserver supervision backends (systemd, launchd, chan's own daemon) and the token they hand to a connecting client.
- Self-upgrade: the startup banner and probe, and `chan upgrade`.

Out of scope, owned by the libraries this crate drives: the filesystem sandbox, registry, search, graph and watcher ([chan-workspace](../chan-workspace/design.md)); routes, the embedded web apps, the in-process MCP host, the devserver builder and the handoff transports to the desktop and to a devserver ([chan-server](../chan-server/design.md)); MCP tool schemas and the stdio server ([chan-llm](../chan-llm/design.md)); the `cs` actions and the control-socket client ([chan-shell](../chan-shell/design.md)); the native window, the webview and the desktop updater ([chan-desktop](../../desktop/design.md)).

## Where it sits

Two binaries drive the same CLI. The standalone `chan` binary (`src/main.rs`) is a shim that builds the tokio runtime and calls `chan::run` with `Personality::Standalone`. chan-desktop links the `chan` library and calls `run_invoked_as` with `Personality::Desktop` when it is invoked through a `chan`, `chan-files` or `chan-edit` name, passing the name it read, because a Linux AppImage's `AppRun` drops `argv[0]` and leaves the name in `$ARGV0`; that is how a desktop install is also the CLI. A `chan-term` launch that only runs the shell goes the same way; one with a command, `--hold`, `--app-id` or `--title` opens a Tauri window of its own, so chan-desktop reads it with this crate's `term` grammar and opens that window itself. The whole command surface lives in the library so the two front ends cannot drift.

The standalone shim makes three choices at the process edge, each for a reason. It runs the CLI on a thread with an explicit 8 MiB stack, because the main thread's stack is the linker's choice and the debug-profile future of `run` does not fit the 1 MB Windows default. It builds one multi-threaded runtime with a small worker ceiling and a declared blocking-thread ceiling, because chan is a loopback single-user server whose heavy work (index walks, file transfers) runs on the blocking pool, and more async workers only make a thread dump unreadable. On exit it calls `shutdown_background()` so an uncancellable reindex in `chan-workspace` cannot hold the process after Ctrl-C. The runtime is built outside `run` because `run` is async and a runtime cannot be built from inside one.

## Dispatch

```mermaid
flowchart TB
  Standalone["chan binary: Personality::Standalone"] --> Run
  Desktop["chan-desktop in-process: Personality::Desktop"] --> Run
  Run["run(args, personality): parse_cli + tracing"] --> Opener{"invoked as chan-files / chan-edit?"}
  Opener -->|"yes"| Open["the name's own parser -> Command::OpenPaths"]
  Opener -->|"no"| Term{"invoked as chan-term?"}
  Term -->|"yes"| TermParse["the raw args -> Command::Term"]
  Term -->|"no"| Alias{"invoked as cs?"}
  Alias -->|"yes"| Cs["chan_shell::parse_cs -> Command::Shell"]
  Alias -->|"no"| Dispatch{"match Command"}
  Cs --> Dispatch
  Open --> Dispatch
  TermParse --> Dispatch
  Dispatch --> OpenCmd["open paths: cs open in a chan terminal, else the desktop's open_path"]
  Dispatch --> TermCmd["term: term::parse_or_exit, then a shell window of the running desktop, else start it (Desktop)"]
  Dispatch --> ServeCmd["serve (alias open) / close"]
  Dispatch --> Ws["workspace: add ls serve close forget index reports search graph status metadata contacts"]
  Dispatch --> Dev["devserver: run start stop restart status join rotate-token | register ls connect disconnect forget"]
  Dispatch --> Sh["shell (cs)"]
  Dispatch --> Other["ps / metrics / config / completions / dump-skill / upgrade"]
  Dispatch --> Hidden["__mcp / __mcp-proxy / __devserver-daemon"]
  ServeCmd --> Serve["cmd_serve: decide the route, hand off or bind"]
  Ws -->|"serve/close/forget --on TARGET"| Remote["desktop handoff to a registered remote devserver"]
  Serve --> CS["chan_server::serve: per-tenant HTTP/WS + embedded apps"]
  Dev -->|"server-side verbs"| RunDev["chan_server::run_devserver under a supervision backend"]
  Dev -->|"client-side verbs"| Remote
  Ws --> Lib["chan_workspace::Library / Workspace"]
  Sh --> ShDisp["chan_shell::dispatch"]
  Hidden --> Llm["chan_llm MCP on stdio / chan_server MCP proxy / the chan daemon child"]
```

*Every front end reaches one `run`; each subcommand is orchestration over a library.*

The top-level surface is deliberately narrow. The noun families `chan workspace` and `chan devserver` are the structural layer. Exactly two family verbs carry elevated top-level spellings, `serve` (with `open` as a visible alias) and `close`, each a flattened args struct shared with its family form so the two spellings cannot drift, and a test pins the elevation list so it does not grow by habit. `chan close --forget` dispatches to the same teardown-then-drop handler as `chan workspace forget`. Every noun family turns on `infer_subcommands`, so an unambiguous prefix resolves iproute2 style (`chan de status`, `chan w ls`), the same grammar `cs` speaks.

`cs` is the same binary under another name. `parse_cli` reads the invocation name (`argv[0]`, or the `$ARGV0` that names the process by chan-desktop's rule, `chan_shell::shim_argv0`: a Windows shim's, or an AppImage runtime's for a process on that image's own mount) and, when its stem is `cs`, parses the argv with chan-shell's own `cs` parser and dispatches it as `Command::Shell`; `chan shell <action>` and `cs <action>` are one command with one help rendering.

`chan-files` and `chan-edit` are two more names, and no `chan` subcommand spells them: `chan open` stays the alias of `chan serve`. Each name parses its own usage (`PATH...`, defaulting to the current directory, and `-v`) into `Command::OpenPaths`, a variant clap skips, and both run `opener::cmd_open_paths`, which follows `cs open`'s per-path rule for either name: the names choose only the usage and, on Linux, the desktop entry (`packaging/distros/shared/chan-files.desktop`, `chan-edit.desktop`) that runs them. Each argument becomes an absolute path by the handoff's `launch_arg_path`, which also reads a `file://` URI, as `chan-desktop PATH...` reads its own. In a chan terminal whose server answers an `Identify`, each path is a `cs open`, so a desktop terminal's path goes to the desktop and a devserver terminal's to that devserver. Anywhere else (a plain shell, a stale `$CHAN_CONTROL_SOCKET`, a desktop entry) each path is an `open_path` on the desktop's handoff endpoint, after `CHAN_NO_DESKTOP_HANDOFF` and the GUI-session check, each of which refuses with its own sentence. The CLI tells nothing listening from a listener that does not answer (`CliOpenPath::NotListening`, `Silent`). A running desktop has 5 s to answer each path, the bound a second chan-desktop launch gives the desktop it finds: one request waits that long, and a listener that closes without an answer is asked again within it. Silence is reported (`chan-desktop did not answer`) and the rest are not sent; no second desktop is started beside a running one. Nothing listening on the first path is no desktop: the desktop personality on unix starts chan-desktop with the paths, which its boot opens, and reads the process it started, because a launch that meets a desktop still booting (which on unix holds its claim before it listens, and binds before it answers) hands the paths over and exits 0 from its single-instance guard, or exits 1 when that desktop never answers it, which the CLI then reports; a served endpoint counts as the started desktop only once that process has outlived the guard's 5 s ask and a 2 s grace, and on macOS, where the started process is `open -n` and has nothing to read, that time rule alone decides; the standalone CLI says no desktop is running. A path that cannot be opened is reported in argument order, the rest still open, and the command exits 1; a refusal that stops every path (the opt-out, no display, no desktop to start) is reported after the arguments that failed before it.

`chan-term` is one more name, the command a desktop's default terminal runs, and its grammar is xdg-terminal-exec's rather than a clap command's: everything after `-e` or `--` is the command's argv verbatim, and a value is taken as given even when it looks like an option (`src/term.rs`). `parse_cli` keeps a `chan-term` name's arguments raw in `Command::Term`, a variant clap skips, and `term::parse_or_exit` reads them when the command runs: `[--dir=PATH] [--app-id=ID] [--title=TITLE] [--hold] [-e CMD ARGS... | -- CMD ARGS...]`, with `-h` and `-V`; a positional argument or an unknown option is a usage error that prints the usage line and exits 2. A launch that only runs the user's shell is `term::cmd_term`, which works as the openers do: after `CHAN_NO_DESKTOP_HANDOFF` and the GUI-session check it asks the desktop's handoff endpoint for a throwaway terminal window in the start directory (`handoff::try_open_terminal`, which tells nothing listening from silence as `try_open_path` does), within the openers' 5 s and asked again when a listener closes without an answer; a start directory that is not UTF-8, which the request cannot carry, falls back to the home directory with a warning, as a `--dir` that names no directory does; a refusal and silence exit 1 with their sentence. The handoff captures its optional `startup_id` once before retries and reuses it for every `OpenTerminal` request. Nothing listening is no desktop: the desktop personality starts chan-desktop with the directory in `CHAN_DESKTOP_OPEN_TERMINAL`, whose boot opens it as its first window, and reads the started process as the openers do (`opener::launch_desktop`); the standalone CLI says no desktop is running. A command, `--hold`, `--app-id` and `--title` each need a window of the process's own, which chan-desktop opens itself ([desktop/design.md](../../desktop/design.md), The `chan-term` launch) and the standalone CLI refuses.

The families:

- `serve PATH` registers a workspace and serves it, or hands it to a running desktop or devserver (next section). `--on TARGET` instead mounts the path on a registered remote devserver through the desktop handoff. A URL-shaped argument is refused with a pointer at `chan devserver register`, because reading it as a relative directory would serve nothing.
- `close PATH` stops serving; `--forget` and `chan workspace forget` also drop the registration and chan's metadata for it, never the files. Both take `--on TARGET` for a workspace mounted on a remote devserver. A forget refuses while chan's recovery copies of unsaved editor text or the workspace's drafts that hold text remain, naming where they are; `--discard-unsaved` (not with `--on`) forgets it anyway and deletes those copies and drafts. A close, and a forget's close, refuses while a mounted workspace's editors hold text that reached neither its file nor a recovery copy.
- `devserver` is one noun with two faces, told apart by argument shape. The server-side verbs manage this machine's devserver, a per-chan-home singleton, so they take no target. The client-side verbs manage chan-desktop's registry of remote devservers over the CLI-to-desktop handoff socket, so each needs a URL or label and a running desktop.
- `workspace` holds the registry and content operations, every one routed through `chan_workspace` so the sandbox, atomic writes, special-file refusal and the cross-process writer lock apply uniformly.
- `shell` is the `cs` surface, dispatched to `chan_shell::dispatch`. `ps`, `metrics`, `config`, `completions` and `dump-skill` are the served-workspace listing, the serving process's own readings (below), the preferences that live outside any workspace, shell completions, and the agent manual. `upgrade` is self-upgrade, forked by `Personality`.
- Three hidden commands exist only to be spawned by chan itself. `__mcp` runs chan-llm's MCP server on stdio against a registered workspace. `__mcp-proxy` bridges an agent's stdio to the MCP server a running `chan serve` hosts in-process, so an agent child reaches the live workspace without reopening it and deadlocking on the writer lock. `__devserver-daemon` is the child of the `chan` supervision backend.

Each handler opens a `Library`, resolves a `Workspace` when it needs one, calls into the owning library and prints text or `--json`. Handlers do not re-implement library invariants; they depend on them. `metrics` is the exception: it opens no `Library` and reads a running server over HTTP.

### Who serves a workspace

`chan ps`, `chan workspace status`, `chan close` and `chan workspace forget` all need to know which process holds a workspace, and they read the same two facts. The writer lock's record names the holder's pid, and a control socket of that pid, found in the validated runtime directory, answers an `Identify` with its serving kind: standalone, desktop or devserver. A window-spawned server's sockets carry the pid in their name; a devserver's are stable-named so that `$CHAN_CONTROL_SOCKET` survives its restarts, so each candidate is asked who it is with a bounded round trip. A lock whose state cannot be determined is reported as such rather than guessed free or held.

`chan close` sends the `Close` request over that socket and the server decides the scope: a standalone serve exits, a desktop or devserver unmounts just that tenant. A host that would end live terminals refuses, and the refusal carries the count. Under the desktop personality the close goes through the desktop's own handoff socket first, because the embedded host's control socket closes the window but never updates the desktop's runtime map. A desktop that does not serve the workspace answers so, distinctly from a close, and the CLI goes on to the writer lock's holder as it does with no desktop running, since a standalone serve may hold it. A close is reported done only once the writer lock is free: a lock still held at the bound after the desktop or the holder accepted the close is a failure that names the holder's pid. A host still releasing an earlier close answers so, and the CLI reports that as a temporary failure distinct from a refusal, leaving the registry as the host holds it. A forget whose holder has let go drops the registry row and the metadata directory; a held lock keeps everything intact. Every removal the forget asks for, the desktop's or a host's over the handoff or the control socket and its own unregister, refuses while the workspace's editor recovery store holds a record or its drafts directory a draft, unless `--discard-unsaved` was given, which the handoff and the control socket carry to the host; a host, and a standalone serve, also refuse a close or a forget, before closing anything, while a mounted workspace's editors hold text that reached neither its file nor its record, a forget that discards excepted. No close goes past such text: `chan close` has no force, the launcher's forced off closes over live terminals alone, and a standalone serve's close cannot be forced at all. The host's words say what keeps the text (fix what stops the writes, or save it elsewhere from a page that shows it) and name `chan workspace forget --discard-unsaved PATH`, the path quoted for a shell, as the way to let go of it; stopping the serving process is the shutdown's stated loss. A close ends the live editing of the workspace's open pages, which hear `closed`; a process that stops by a signal, an idle timeout or a restart leaves them to dial again once it is back. The control socket waits for a host's close or removal as long as the desktop handoff waits for a removal, so a close or a forget whose hops each answer in their bounds is answered with its own outcome. The CLI reads a host's refusal over unsaved text by its words (`chan_server::answers_unsaved_text`) and stops with it, naming the path once and then the host's words (`refusing to close PATH: ...`, `refusing to forget PATH: ...`), reporting no close and asking no other holder. A desktop that took the close and gave no answer within the handoff's budget, which covers the close's teardown and its bounded hops, is not taken for no desktop: the CLI stops and says the desktop did not answer; its own unregister refuses with the same words, naming the store, the drafts, what clears each and the flag. Before its own unregister's guard looks, under the writer lock, chan-server's `settle_recovery_records` removes the records an older release left that hold nothing a file lacks. The CLI removes the metadata directory after its unregister, when the writer lock is no longer held, so it never deletes a file under the recovery store: it removes every other entry whole and the store's directories bottom up, each only once empty, and keeps, and names on stderr, a record written since with the directories that hold it.

### Local devserver HTTP

The CLI's local devserver requests use `http_client::local_devserver`: workspace activity for `chan ps` and `chan workspace status`, terminal drain, token rotation, daemon readiness, the health watchdog and local metrics. Proxy lookup is disabled even when environment or system proxy settings include loopback; otherwise a local bearer would go to the proxy. Redirects are disabled so the request stays at the selected listener, and each caller supplies a timeout. `http_client::explicit_url` keeps proxy lookup for `chan metrics --url`, with the same redirect policy, and verifies a TLS server with [chan-tls](../chan-tls/design.md)'s trust decision, since the URL can name a remote devserver behind a gateway. Self-upgrade has its own remote client in `update.rs` and keeps the user's proxy settings. A source guard restricts raw reqwest client construction to those two modules.

Authenticated local calls share `local_listener::resolve`: the preferred address is the one the launchd plist pins on macOS or the systemd unit pins elsewhere, else the last recorded port on loopback; the terminal drain takes the address selected by its supervisor. Wildcard binds are dialed on loopback. On Linux the resolver reads `/proc/net/tcp` and `/proc/net/tcp6` and requires every socket that could accept the connection to belong to the caller's effective uid. When the preferred address has no listener of the caller's, it tries the recorded port when different, under the same check. Neither a foreign listener nor an unreadable table receives a bearer. With no eligible listener, metrics and drain report the refusal; activity prints one diagnostic and leaves its columns empty. Token rotation rewrites only the persisted file when no candidate has any listener, but leaves the file unchanged on foreign ownership or unreadable tables. macOS, FreeBSD and Windows send to the first candidate unverified. Tokenless readiness and join/watchdog probes watch the address selected by their own backend or live daemon record, without a global-address fallback.

### metrics

`chan metrics` is a reader, not a collector. It reads `GET /api/metrics` from a chan server and prints the view as text or JSON, and `--watch` repeats the read about once a second, with a complete first output and, in each later one, only the samples newer than the last one sent. Collection belongs to the serving process (see [chan-server](../chan-server/design.md)), and [docs/metrics.md](../../docs/metrics.md) is the reference for the readings and the flags. The command never starts a server.

With `--url` the target is whatever server the URL names, read with `--token`, else `CHAN_METRICS_TOKEN`, else the URL's own `?t=`, and through the user's proxy settings, which a remote server may need. Without it the read uses this chan home's devserver bearer and the shared local address resolver and HTTP policy above, including Linux listener ownership checks and the recorded-port fallback.

`chan metrics --varlink` is the same reader as a systemd-report source (`metrics/varlink.rs`, built on Unix): it serves systemd's metrics interface, `io.systemd.Metrics`, to the one connected client a socket unit hands it on stdin and stdout. systemd-report keeps a metric only when its name sits under the socket's file name, so the socket is `app.chan.Devserver` and every family is `app.chan.Devserver.<Name>`, from one static table that `Describe` sends and `List` reads the view through, so a family `List` sends is always one `Describe` names. Each `List` reads the devserver once, without history, resolving the address and the bearer afresh, and never starts it; a failed read, or a schema version this build does not know, answers `io.systemd.Metrics.NoSuchMetric`, which systemd-report reads as nothing to report and logs at debug level only, so the source writes the reason to stderr, the unit's journal. How a client leaves is not a failure of the source: a closed connection, sixty seconds with no call, and ten seconds without reading a reply each end the process with status 0, and only a frame that breaks the protocol, or an I/O error that is not the client leaving, ends it with an error. The plain command treats its own reader the same way: a closed pipe ends the output with status 0, while a failed read ends `--watch` with the error.

### dump-skill

`chan dump-skill` renders the agent-facing manual live from the two clap trees, so every byte it emits is reachable from some `--help` and the manual cannot drift from the commands. The default output is an installable topic index; a topic over the output budget is served as numbered parts that concatenate byte for byte to the whole page. The budget exists because an agent reads the manual through a tool call of bounded size; `--full` is the one unbounded export. `cs dump-skill` is the same renderer, passed into chan-shell as a function so the manual stays with the crate that owns the help text.

## chan serve: one writer per workspace

A workspace has exactly one writer-lock holder, and `chan serve` has to cooperate with whatever may already own that lock on the machine: chan-desktop, or a devserver. `cmd_serve` therefore does more than bind a socket. It decides one route first, and every handoff path returns early, so only the standalone tail ever takes the lock.

```mermaid
flowchart TB
  Start["cmd_serve(root, personality)"] --> Abs["absolutize the root"]
  Abs --> Vcs{"inside a VCS tree and no --here?"}
  Vcs -->|"yes"| Exit70["structured vcs-parent refusal"]
  Vcs -->|"no"| Probe["detect parentage; discover devservers; probe the desktop"]
  Probe --> Route["decide_open_route: Standalone | Desktop | Devserver"]
  Route --> Settings{"--no-settings and the route hands off?"}
  Settings -->|"yes"| Refuse1(["refuse before creating or sending anything"])
  Settings -->|"no"| Mkdir["create the root only now"]
  Mkdir --> Target{"target"}
  Target -->|"Desktop"| Hand["maybe_handoff_to_desktop"]
  Hand -->|"handed off or GUI launched: the desktop owns the lock"| Ret1(["exit"])
  Hand -->|"no desktop, skew, refused, no GUI session, opted out"| Serve
  Target -->|"Devserver"| Reg["try_register_devserver"]
  Reg -->|"mounted: the devserver owns the lock"| Ret2(["exit"])
  Reg -->|"reply timed out or lost; same-library lock refusal; mount overtaken; selected port gone"| Refuse2(["refuse"])
  Reg -->|"no devserver, version skew, other mount error"| Serve
  Target -->|"Standalone"| Serve
  Serve["register; take the writer lock once"] --> Run["chan_server::serve"]
```

*One route is settled before any side effect; the standalone tail is the only path that takes the lock.*

The order of operations:

1. **Absolutize and gate.** The root is made absolute against the CLI's cwd, because the desktop handoff runs with cwd `/` and the registry is keyed by canonical path. Unless `--here` is given, a root inside a Git, Mercurial or Subversion working tree is refused with a structured marker line on stderr that a wrapping shell parses to offer the repository root instead; the repository root is almost always the better workspace boundary for links, the graph and search.
2. **Decide the route.** `decide_open_route` is a pure function over the explicit target flags (`--standalone`, `--desktop`, `--devserver`), the parentage of the shell (which chan instance spawned it, read by an `Identify` on `$CHAN_CONTROL_SOCKET`), the binary's personality, and a snapshot of live instances. An explicit flag wins. A devserver parent registers with that devserver, which beats a forced-desktop variable leaked into the shell; a desktop parent hands off. With no parent, a sole live kind wins; with both live, the desktop personality keeps its desktop and the standalone personality prefers the devserver; with neither, the desktop personality launches the GUI and the standalone personality serves itself. `--devserver` from inside a devserver shell is refused, because a devserver nested in a devserver is not a shape the registry models. Every probe lives in the caller, so the decision table is unit-tested without a desktop or a devserver.
3. **Select the devserver.** With several devservers live, the shell's parent pid is a stronger signal than the CLI's library root, which is stronger than candidate order. A parent that is not among the candidates refuses rather than adopting the only one visible, and an explicit `--devserver=PORT` must name exactly one.
4. **Create the root only now.** A refused route leaves no empty directory behind.
5. **Desktop handoff.** A same-user chan-desktop in a GUI session is asked to open the workspace in a native window and the CLI exits; the desktop owns the lock. Only a forced-desktop invocation (the desktop personality, or the Windows console `chan.exe` carrying `CHAN_DESKTOP_HANDOFF=1`) launches the GUI when none is running, and only on Unix, because only its own executable is the desktop. No desktop, a desktop of another version, a refusal, no GUI session, or the `CHAN_NO_DESKTOP_HANDOFF` opt-out fall through to the standalone tail.
6. **Devserver registration.** The selected devserver is asked to mount the workspace; if it does, the CLI prints a note and exits, leaving one lock owner. This path runs for the standalone binary too and needs no GUI, because devservers are exactly where SSH-only machines live; `CHAN_NO_DEVSERVER_HANDOFF` opts out. Version skew, a definite mount error and no devserver fall back to standalone. Four outcomes refuse instead: a sent request whose reply timed out or never arrived, because the mount may still complete and a standalone open would race it; a lock refusal from a devserver of this same library, because a standalone open would meet the same lock; a mount that a later request in the devserver overtook, because the directory was just turned off or forgotten there; and an explicitly selected devserver that is no longer live.
7. **Standalone serve.** The CLI registers the workspace, takes the writer lock once and calls `chan_server::serve`. The update banner and probe fire here. A non-loopback bind prints a plaintext-exposure warning, because there is no TLS and only a bearer token. `--no-settings` is enforced only by a server this command binds, so a route that would hand the workspace to a desktop or a devserver is refused under it before anything is created or sent.

`chan serve` and `chan devserver` share one default port, single-sourced so the two cannot drift. A bind collision on it is recognized and turned into a hint that names the user's own devserver on that port, or says that none of theirs was found, instead of a bare "address in use".

## The Personality split

`Personality` exists because the same CLI runs from two binaries that must differ in exactly three places, and threading one enum is cheaper and clearer than two code paths or a build flag. `Standalone` is the `chan` binary from the install scripts, and its `cs` alias; `Desktop` is chan-desktop dispatching `chan` in-process through its shim.

- `chan serve`: `Standalone` serves itself or registers with a local devserver and never launches a desktop; `Desktop` hands the workspace to the running desktop or launches it.
- `chan-files`, `chan-edit` and a shell-only `chan-term` with no desktop running: `Desktop` starts chan-desktop with the paths or the terminal on Unix; `Standalone` says no desktop is running, since its own executable is not one.
- `chan upgrade`: `Standalone` replaces its own archive in place; `Desktop` drives the desktop's `tauri-plugin-updater`, since a desktop install is not a loose binary it may overwrite. The Windows NSIS install's console `chan.exe` is the standalone binary marked with `CHAN_DESKTOP_HANDOFF=1`, so it follows the desktop arm for both verbs; Windows publishes no CLI tarball for it to replace.

A `Desktop` command that starts the desktop starts the one its own executable resolves to: the `.app` that holds it, through `open`, on macOS, else that binary by its resolved path, because the command shims are links to it and macOS can name a program by the link it was started through (`desktop::desktop_start`). A binary whose own name is one of the command names (a copy or a hard link called `chan-term`) is refused with the reason, since started under that name it would run the command again rather than the desktop.

Everywhere else the two personalities run identical code. Keeping the fork down to one threaded value is why the desktop shares the entire subcommand surface without forking the dispatcher.

## The devserver verbs and supervision

`chan devserver` runs the headless multi-workspace server that `chan_server::run_devserver` builds. The server-side verbs take one `--service` backend, and a pure plan validates the `(backend, verb)` pair before any service manager is touched.

```mermaid
flowchart TB
  Verb["chan devserver VERB [--service=KIND]"] --> Auto["auto: run is the foreground server; a management verb picks the OS supervisor"]
  Auto --> Plan{"plan_devserver(KIND, VERB)"}
  Plan -->|"none + run"| Fg["foreground server in this terminal, Ctrl-C stops"]
  Plan -->|"systemd + verb, Linux"| Sd["systemd user unit: notify, fd store, unit at mode 0600"]
  Plan -->|"launchd + verb, macOS"| Ld["launchd LaunchAgent in the user's GUI domain"]
  Plan -->|"chan + verb, any OS"| Chan["chan daemon: detached __devserver-daemon child, pidfile + flock"]
  Sd --> Token["start and join print the launch URL, then the CHAN_DEVSERVER_TOKEN marker"]
  Ld --> Token
  Chan --> Token
  Token --> Join["join stays attached as a health watchdog; Ctrl-C detaches, the service keeps running"]
```

*`--service=auto` is the default: a bare `run` is the plain foreground server on every host, and a management verb resolves to the OS supervisor.*

- `none` is the foreground server; `run` is its only form and it takes no management verb.
- `systemd` installs a user unit on Linux and is what `auto` picks there. The unit is `Type=notify` with an fd store, so a plain `restart` keeps every live PTY: the masters and scrollback are parked in the store and picked up by the new process. `restart --force` is the destructive form; it drains every terminal through the management API first and falls back to stop-then-start, so a wedged devserver restarts without resurrecting its terminals. `stop` also disables the unit, and linger is enabled so the service outlives the login session. Tunnel mode is supported here because the unit is written at mode 0600 and carries the token in its environment; a flagless `restart` reads the token, the endpoint and the address pins back out of the installed unit, so the service comes back as the registration it went down as, and `--no-tunnel` is the deliberate way back to a local devserver.
- `launchd` installs a LaunchAgent in the user's GUI domain on macOS and is what `auto` picks there. Tunnel mode is refused under it, because the plist would persist the token world-readable.
- `chan` is chan's own daemon: the portable backend where no OS supervisor exists, chosen by `auto` on Windows and FreeBSD, and an explicit choice everywhere. It spawns a detached `__devserver-daemon` child with stdout and stderr redirected to the devserver log under the chan home, and guards it with a single-instance pidfile and flock (`chan-workspace`'s `daemon_lock`). `stop`, `restart` and `status` corroborate the recorded pid against the lock's owner before signalling, so a recycled pid is never signalled: on Linux the kernel's lock table is the witness, elsewhere lock contention plus process identity.

Under `auto`, an OS that resolves to no supervisor, or a Linux host without a running systemd, fails with a message pointing at `--service=chan`. Explicit `systemd` and `launchd` each require a management verb and refuse off their OS.

### The token contract

A devserver listens on loopback behind a persisted bearer token, and the point of supervision is to hand that token to whoever connects. Every backend's `start` and `join`, and `rotate-token`, print the same block on stdout: the launch URL when the bound address is known, then the `CHAN_DEVSERVER_TOKEN=` marker line last. The token is read from the persisted config under the chan home, stored at mode 0600 and polled briefly after a start, and never from the unit's journal, which a user may not be able to read. The desktop's control terminal scrapes the last marker to authenticate; the line above it is for a person to open in a browser. The foreground `run` prints the marker itself. An active service whose token cannot be surfaced is reported as a failure, because a devserver nobody can reach is worse than a loud one.

`join` is the form connect scripts use. It starts the service if it is down, prints the token, then stays attached as a health watchdog (the backend's own liveness probe plus the health endpoint) until Ctrl-C, or until a non-terminal stdin reaches EOF, and detaches without stopping the service. The watchdog tolerates a restart bounce and, for the `chan` backend, re-pins to a restarted daemon on the same address.

`rotate-token` reaches the running devserver's management API so the old token stops authorizing at once, or rewrites the persisted config when no server answers.

### Tunnel mode

`--tunnel-url` with a personal access token, preferably from the environment so the secret stays out of `ps`, puts the devserver in tunnel mode: it dials the gateway and publishes every mounted workspace behind one registration, named by `--tunnel-devserver-name` or the hostname. In tunnel mode the loopback listener is off by default, since the gateway is the surface, except under systemd notify, where it stays on so a restart can reach the local management API; `CHAN_DEVSERVER_LISTEN` overrides either way.

`--tunnel-wireguard` names a wg-quick file and the dial to the tunnel URL then runs through an in-process WireGuard tunnel (`chan-wireguard`), so the URL may be an `http://` address inside the tunnel and the ingress needs no public name or certificate. The CLI reads the file before anything starts and refuses one it cannot parse, naming the path and the line but never a value, or one the group or others can read, since it holds the tunnel's private key; a daemon child and a systemd unit carry only the path, which is not a secret, and read the file themselves. The flag needs a token and `--no-tunnel` drops it with the rest.

## Self-upgrade

The upgrade path keeps the running CLI current without a package manager. It has three pieces, all pointed at the maintainer's release metadata in production builds. The native Windows installer smoke can compile a loopback HTTP metadata base into a separate debug binary; release builds ignore that setting. Its debug-only HTTP client confines every redirect to the same loopback origin and retains reqwest's redirect limit. It cannot accept an HTTPS-to-HTTP redirect into that origin.

- **Banner.** `chan serve` prints a one-line stderr notice from a cached state file when a newer release is known. No network access, so an air-gapped host pays nothing.
- **Probe.** A detached task on `chan serve` fetches the latest release metadata with short timeouts, refreshes the cache and prints the banner inline when the fetched version is newer. It runs at most once a day across restarts, and failures are swallowed at debug level. `CHAN_UPDATE_CHECK=0` disables it.
- **`chan upgrade`.** Resolves the running binary through `current_exe`, reads the metadata (latest, or a pinned `--version`), downloads the archive for the current target into a sibling temp file while hashing it, verifies the SHA-256 against the metadata, extracts only the `chan` binary beside the executable, and installs it. Unix renames the staged binary over the running one atomically. Windows cannot rename over a mapped executable, so it renames the old image aside, installs the staged one, rolls back if that fails, and schedules the old image for deletion after exit. The download is size-capped and honours the standard proxy variables, and a binary directory that is not writable is refused before anything is downloaded.

The probe, metadata fetch and archive download share one reqwest builder using `chan_tls::client_config()` and HTTP/1.1 ALPN. Certificate verification follows the platform's system-store policy, with the bundled public roots as a floor on Linux and the other Unixes. Production clients require HTTPS for the initial URL and every redirect, retain reqwest's default redirect limit, and preserve their connect/total timeouts and proxy settings. An upgrade's error chain retains the certificate refusal. The probe suppresses logging during synchronous client construction so trust-store warnings do not print from the background task; later request failures remain debug-only. The system-store diagnostics belong to the first client that builds the process's shared verifier: interactive construction emits them only when it builds first, and later clients do not replay diagnostics suppressed by the probe.

A build a package manager owns (the distro packages export a build-time marker) refuses `chan upgrade` and names the package manager's own command, and its banner and probe stay silent, because the check cannot name an update that build could install. The refusal is decided before the personality, so neither install path can skip it.

On the desktop route, `chan upgrade` asks the running desktop over the handoff socket to check for or start its updater, and launches the desktop first when none is running. `--check` does not launch one, since opening a window to answer a question is not what a check means.
