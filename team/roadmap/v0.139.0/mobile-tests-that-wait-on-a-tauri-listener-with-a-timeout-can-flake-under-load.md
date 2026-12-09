# Mobile tests that wait on a Tauri listener with a timeout can flake under load

Status: accepted for v0.138.0 by the owner on 2026-12-04 as a follow-up row from the phone lane ("Add the seven rows"); not started, and not built in this round's phone lane. Moved to v0.139.0 at the v0.138.0 GA on 2026-12-09, not started in v0.138.0.

## What is asked

The chan-mobile tests that wait for a Tauri event through a Rust listener with a bounded wait, and those one emitter thread away from that shape, are converted to a witness that cannot be parked, before they flake.

## What exists today, by reading

- This round's phone lane fixed a test that flaked because Tauri parks an emit that meets another thread's emit until a later emit finds a Rust handler; a listener plus timeout then times out.
- The review listed the same shape elsewhere in `mobile/common/src`: `mobile_auth.rs` `assert_ready_without_refresh` (a Tauri worker and the test thread both emit, against a 2 s wait), and single-emitter listener-plus-timeout waits in `mobile_auth.rs` and `lib.rs`. Others emit on the test thread and read with `recv` or `try_recv` and are deterministic today.
- Related, fixed in this round: the embedded listener probe's impostor test closed with unread request bytes and reset the connection under load.

## Acceptance

- Each listed test observes the event through a witness that does not depend on Tauri's emit parking, and passes repeated runs under parallel load.

Next: build.
