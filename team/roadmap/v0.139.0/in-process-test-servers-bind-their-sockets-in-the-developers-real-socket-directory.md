# In-process test servers bind their sockets in the developer's real socket directory

Status: accepted for v0.138.0 by the owner on 2026-12-04 as a follow-up row from the phone lane (decision 19, "Add it as an eighth follow-up row"); not started, and not built in this round's phone lane. Moved to v0.139.0 at the v0.138.0 GA on 2026-12-09, not started in v0.138.0 beyond a private runtime directory for re-run test children (`83a8fce24`).

## What is asked

Every test process binds and looks for control and MCP sockets only in a private directory, so a test run on a developer's machine never binds those beside, or probes, the developer's running Chan, on macOS or Linux. The desktop handoff socket (`handoff.rs`) and the devserver discovery sockets (`devserver_handoff.rs`) are also placed from the environment; whether any in-process test reaches them at the default path is not yet read.

## What exists today, by reading

- `mcp_bridge::unix_socket_dir()` (`crates/chan-server/src/mcp_bridge.rs`) reads the test process's own environment. On Linux a test inherits the session's `XDG_RUNTIME_DIR`, the real `/run/user/<uid>`, and a validated one is used as is; with none set, the macOS default and possible on Linux too, it is `/tmp/chan-control-<uid>`. Either is the directory the developer's running Chan uses. Each tenant a test builds binds a control socket there, and each workspace tenant an MCP socket, for the length of the test. That covers dozens of chan-server tests and the desktop and mobile tests that embed chan-server.
- While such a test runs, an MCP proxy whose own socket is missing or refuses tries, when it starts, the newest `chan-mcp-*` socket in each directory in turn (its own, the XDG one, the fallback), so it could attach to a test server over a temporary workspace.
- chan-server's `cfg(test)` is off when the desktop and mobile crates build it as a dependency, so a fix inside chan-server's own tests does not reach theirs.
- `crates/chan/src/control.rs` adds `/tmp/chan-control-<uid>` to the directories the CLI searches whenever it exists and validates, so a `chan` child that a test gives its own runtime directory, and that finds no match there first, still probes the developer's running devserver's sockets in it (read-only and pid-checked), as `chan`'s `serve_close` and `devserver_resilience` tests do.
- Fixed in this round, on `v0138/phone-test-socket-dir` (not yet in `main`): the re-run children of chan-server's `host_release_test_support::isolated` get a 0700 runtime directory and assert, before the case runs, that `unix_socket_dir()` is that directory. The phone lane runs every command with a private `XDG_RUNTIME_DIR`.

## To decide

- The mechanism every test process shares, for example a test-support call that sets a private 0700 runtime directory before any server is built, which the desktop and mobile tests make too.
- Whether a CLI child given its own runtime directory still searches the real fallback.

## Acceptance

- Whatever `XDG_RUNTIME_DIR` the test process inherits, unset or the session's own, a full test run binds no socket in `/tmp/chan-control-<uid>` or the real runtime directory, and a test pins that.
- A `chan` child in a test searches only the directories its test gave it.

Next: decide the shared mechanism.
