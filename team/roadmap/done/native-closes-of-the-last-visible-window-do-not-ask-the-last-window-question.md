# Native closes of the last visible window do not ask the last-window question

Status: shipped in v0.138.0: closing the last shown window asks before quitting, a devserver window still connecting asks with a system dialog, and a last terminal window whose shell exits stays and asks (from `665392373`, with the Linux dialog at `6bf0696df` and the pending hides at `0173bc355`), on `main` at `48380cf07`; read on Linux (21 of 21 native and AppImage cases at `88058bee9`) and on the Windows test VM (installed session 54); the macOS reading is the owner's and not recorded; closed at [v0.138.0](../../release/release-v0.138.0.md). Record before the close: built and independently reviewed, including the final native-close corrections. Deterministic concurrency and frontend regressions, guest desktop/web checks, and the accepted Linux and Windows native/package readings are recorded with exact source/artifact identity and cleanup. The owner's macOS reading remains pending; no source check substitutes for it.

## What is there now

At `5ed478da13c794f2b062025e2e953a272cce823a`, the title-bar close button prevents an immediate close and normally opens a Hide / Close / Cancel overlay, but that overlay's Close choice can only receive a refusal sentence from the last-window guard; it does not present a dedicated choice about quitting and ending other sessions (`desktop/src-tauri/src/serve.rs:on_close_requested:1321-1470`, `web/packages/workspace-app/src/components/CloseConfirmOverlay.svelte:close:75-99`, `desktop/src-tauri/src/main.rs:close_window_refusal:4923-4932`). A still-connecting control terminal must real-close without an SPA prompt so its connection attempt aborts; the page also bypasses the overlay when it has no tab or its watcher is unavailable (`desktop/src-tauri/src/serve.rs:on_close_requested:1403-1455`, `web/packages/workspace-app/src/App.svelte:runCommand:1802-1821`).

Closing the last tab of an otherwise empty standalone window runs an empty-window effect that discards and requests native close. The explicit last-pane and empty-pane commands ask the last-window guard first, but the effect does not (`web/packages/workspace-app/src/App.svelte:killActivePaneAsync:1447-1488`, `closeEmptyPaneWindow:1493-1509`, `empty-window effect:1563-1575`, `web/packages/workspace-app/src/state/store.svelte.ts:closeEmptiedWindow:4774-4795`). The desktop guard reads shown windows and running terminal sessions; destroying the last native window can end hidden sessions when the application exits (`desktop/src-tauri/src/last_window.rs:refusal:41-69`, `check:102-135`).

## Desired contract

A native close of the last shown workspace or terminal window states its actual consequence before discarding its row, session blob, or terminals. The title-bar Close choice and the automatic close after the last tab use the same current visibility and session reading as explicit close commands. A refusal or Cancel keeps the window and its sessions; closing when another shown window remains continues normally.

## Implementation boundaries

- Cover the title-bar close button on any managed window and an empty workspace window whose last tab closes. Reuse the native guard and close overlay state, but evaluate the consequence before any irreversible discard or destroy; a still-connecting control terminal needs a native answer that preserves its abort behavior because it has no SPA handler.
- Re-read visibility, ownership and live-session counts when answering; do not let a stale prompt close a window that acquired new work. Keep browser windows and the separate one-process terminal application outside this native decision.
- Two close gestures in different native windows can still pass their independent guards at nearly the same instant; serializing those gestures is outside this item.

## Acceptance

1. The title-bar close button on a live or empty managed window states when closing the last shown window would quit the application and end other sessions; Cancel leaves its row, blob, and sessions intact. A still-connecting control terminal can abort without leaving a hidden, polling connection behind.
2. An empty workspace window whose last tab closes asks before discard when it is last shown. Explicit last-pane and empty-pane closes retain their guard, and a second shown window permits ordinary close.
3. Native desktop tests and a manual reading cover hidden running terminals, a zero-session close, a prompt whose state changes before the answer, and both title-bar and empty-window paths.

## Standalone terminal shell exit

A shell exit is a separate native close path: the terminal tab keeps exited output, while session reaping removes the standalone terminal window's registry row and the desktop watcher destroys its native surface without asking the page (`web/packages/workspace-app/src/components/TerminalTab.svelte:exit frame:1845-1880`, `crates/chan-library/src/host.rs:WorkspaceHost::open_terminal_tenant:3031-3047`, `desktop/src-tauri/src/window_watcher.rs:reconcile:380-400`, `desktop/src-tauri/src/window_watcher_wiring.rs:NativeSurface::close:919-930`). This shell-exit behavior is also accepted for v0.138.0.

Defer the host's row removal for a shown standalone terminal window until a two-choice decision: Keep Window (default and Escape) or Close and Quit, with the current count of other running terminal sessions. Keep preserves exited output or an empty pane and starts no new shell. Recheck window identity, visibility, occupancy and session count on either answer; a new shell or changed identity cancels the old decision. A terminal moved out, a browser window, a control terminal, and the separate terminal application do not take this path.

The shell-exit section is estimated at 6 to 10 engineering hours plus review and a native reading; it requires a deferrable host removal rather than a page-only empty-window effect.

Acceptance for this section: natural shell exit, EOF and signal death, including host cleanup before the page can react; Keep preserves the row and output, Close and Quit removes them after the current consequence is shown, and a stale decision cannot close new work. A native desktop reading is required.

## Implementation and verification

The desktop prepares a per-incarnation decision before title-bar, explicit last-pane and automatic empty-window cleanup. It rechecks actual shown windows, process-owned live-session counts and the page's occupancy on both answers. Another shown managed window allows ordinary close; the last shown one asks Close and Quit even at zero. Connecting/control surfaces use a safe native dialog. Remote final-close awaits owner removal before normal shutdown.

The library persists an optional ordinary-native-terminal claim before navigation, with exact active/pending session generation and Keep state. Host-first exit, missed feed, disconnect and restart retain a pending row. Session admission and registry comparison share one narrow lock order; late publication into an accepted closed row is rejected. New work/rebinding invalidates old answers. No new wire field is required from older clients; absent claim means legacy, while an older viewer of a previously claimed row may retain exited output until explicit close.

Regression coverage includes claim eligibility and persistence, both admission orderings, old exit versus concurrent rebinding, stale identity/generation, exact once-only native answers, changed visibility/count/occupancy, safe modal defaults, outage cancellation, and retained-exit boot without respawn or overwrite. Releasing admission before the old-exit callback makes the deterministic concurrency test fail; restoring the lock makes it pass. The journal records actual guest HTTP/PTY results and source inheritance. Native macOS acceptance covers title-bar and empty closes, hidden/minimized windows, exit/EOF/signal, changed work, connecting-control abort and Cmd+H/Dock behavior. Raw/gateway owner and host-first ordering are read once by the accepted Linux fixtures; they are not a duplicate Mac matrix.

Further regression coverage includes macOS whole-app hiding, remote claim/Keep recovery without a watch frame and late HTTP responses beside newer work or a replaced connection, unnamed move markers beside remaining/new content, older-shell marker consumption, and retained empty layouts with a non-default focus color. Whole-app hiding keeps managed windows in the last-window guard; individually buried surfaces remain excluded.
