# `cs tunnel` does not reach the phone apps

Status: accepted for v0.138.0 by the owner on 2026-12-02 ("we can add new roadmap item for mobile: support the page refresh and support `cs tunnel` in case it does not yet"); not started.

## What is asked

`cs tunnel [bind:]desktop:devserver ...`, run in a devserver terminal whose window is open on a phone, forwards the devserver's port to the phone, so the phone can open that service, as it does today for a desktop.

## What exists today, by reading

- `cs tunnel` is reverse port forwarding from a devserver to the chan-desktop that owns the terminal's window (`crates/chan-revtunnel/design.md`): the devserver sends `tunnel_open` to the workspace app in that window, the app asks the desktop over native IPC to listen on a desktop port, and each accepted connection is spliced to the devserver's port over WebSockets. A standalone `chan serve` and the desktop's embedded host refuse it.
- The native side lives in `desktop/src-tauri/src/revtunnel.rs`. Nothing under `mobile/` handles `tunnel_open` (a search finds no handler), so on a phone the request most likely fails; what a person sees there (the error, the terminal's output) is not yet observed and is read first.

## To decide

- Whether the phone listens on a loopback port of its own (and how the person opens it: the phone's browser, or a Chan view), and what "desktop port" means on a phone.
- The phone's limits: a port that lives only while the app is in the foreground (Android and iOS suspend sockets), the loopback rules of v0.137.0's phone hardening, and the cap of tunnels.
- iOS and Android alike; the same `cs tunnel` syntax.

Next: read (what happens today on each phone), then design.
