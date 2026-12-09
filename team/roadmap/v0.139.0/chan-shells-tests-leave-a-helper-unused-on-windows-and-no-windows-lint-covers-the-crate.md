# chan-shell's tests leave a helper unused on Windows, and no Windows lint covers the crate

Status: accepted for v0.139.0 by the owner on 2026-12-09 ("do add this one more possible cheap cleanup with no row"), from the v0.138.0 release report's follow-ups ("The Windows-GNU clippy dead function in chan-shell, not recorded as fixed"); not started.

## What is there now

Read on `main` at `e56144933`; nothing was run on this tree.

- The test helper `resolved` (`crates/chan-shell/src/lib.rs:241`) is called only from tests gated `#[cfg(not(windows))]` or `#[cfg(unix)]`, so a Windows build of the crate's tests leaves it unused, and clippy with warnings denied stops on it. The v0.138.0 documents lane met that failure in a Windows GNU clippy of chan-shell's lib tests on two candidate tips (`fa822dac1`, `d9cd88329`) and recorded it as pre-existing.
- CI's Windows lint does not reach the crate. `make check-windows-test-target` runs `cargo clippy --tests --target x86_64-pc-windows-gnu` over `CHAN_WINDOWS_TEST_CRATES` (`Makefile:40`: chan-workspace, chan-server, chan-library, chan-winpipe, chan-desktop), which leaves chan-shell out; so no CI run has gone red on it.
- The same list drives the native Windows `cargo test` arm (`Makefile:831`), so adding chan-shell to it also runs the crate's tests on the Windows runner.

## Desired contract

- `resolved` carries the same gate as its callers, and chan-shell's tests build clean for Windows with warnings denied.
- chan-shell is in `CHAN_WINDOWS_TEST_CRATES`, linted for Windows and tested on the Windows runner as the other crates are; a test that cannot run there is gated with the reason in a comment.

## Acceptance

1. `cargo clippy -p chan-shell --tests --target x86_64-pc-windows-gnu --no-deps -- -D warnings` fails before the change and passes after it.
2. A CI run on the change shows chan-shell in the Windows lint and in the Windows test arm, green.

Next: build.
