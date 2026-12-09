# The desktop lacks the phone's capability-string check and its forwarded events can be parked

Status: accepted for v0.138.0 by the owner on 2026-12-04 as a follow-up row from the phone lane ("Add the seven rows"); not started, and not built in this round's phone lane. Moved to v0.139.0 at the v0.138.0 GA on 2026-12-09, not started in v0.138.0.

## What is asked

Three desktop follow-ups from the phone lane's reviews, each small:

- The desktop rejects a gateway tenant host that would make an invalid capability string before it reaches Tauri, as the phones now do.
- Events the desktop forwards to launcher panels are delivered when emitted, not parked behind another thread's emit.
- The stale comment about `devserver-abandon` is corrected or the dead event removed.

## What exists today, by reading

- `desktop/src-tauri/src/runtime_capability.rs` rejects only `*` in a capability origin, and the devserver label check reads structure, not characters; a gateway entry whose tenant host carried `(`, `{` or `+` would reach `add_capability` and a Tauri panic. The phones gained a character check this round. Inferred: the trigger needs a gateway the person signed in to, and nothing was run.
- The desktop forwards seven events to launcher panels through Rust `listen_any` handlers (`launcher_panel.rs`, `main.rs`): `auth-changed`, `auth-error`, the launcher notice and the two `devserver-control-*` events among them. Tauri parks an emit that meets another thread's emit until a later emit finds a Rust handler, so a panel can miss an event until the next one arrives. This is the behaviour behind the phone lane's flaky abandon test; mobile has no production Rust listener, the desktop does.
- `devserver-abandon` is not in the forwarded list, so the desktop comment saying it "still fires so the launcher refreshes its row" is stale; the event has no consumer on either host.

## Acceptance

- A test with a tenant host carrying each refused character is rejected before `add_capability`. A forwarded event emitted while another thread emits reaches the panel without a later emit. The comment matches the code.

Next: build.
