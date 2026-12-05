# `cs tunnel` does not reach the phone apps

Status: part built, not yet read on a device. Accepted for v0.138.0 by the owner on 2026-12-02 ("we can add new roadmap item for mobile: support the page refresh and support `cs tunnel` in case it does not yet"). The owner chose the tunnel's view by survey (decision 24, 2026-12-05): the iPhone's in-app Safari view and an Android WebView dialog, since Tauri's second webview is desktop-only. Built and reviewed: the owner's phone session reaches the tunnel legs; the phone apps answer `cs tunnel` with a listener on the phone's 127.0.0.1 only, at most eight at once and in the foreground only, closed when the app is suspended or its devserver's connection retires; the launcher draws a fresh port itself from 49152 up and never takes one a tunnel held there, unless a start cannot read its settings (such a port is kept for good, and past 1024 of them a new one is refused, while a port-0 tunnel draws below that range and keeps none), and the launcher's own ports are refused to a tunnel; the phone binds and keeps a tunnel's port before the devserver hears it is ready, so a refusal up to then reaches `cs` as a best effort; the pane menu lists the page's tunnels and opens one in the native view; and `cs tunnel`'s messages and help name the phone app. The owner chose by survey (decision 25, 2026-12-05) that the phone yields to a desktop when one window is on both: the phone answers a trigger 1.5 s late, so a desktop, which normally dials first, takes the tunnel, and on a direct devserver the phone stays silent when the devserver answers that another app holds the tunnel or that it has ended. A gateway hides that answer, so through one a phone's refusal of a tunnel the desktop took still shows on the phone's page; the owner took the gateway path as a row of its own, to follow in this round once this one is pushed (decision 26, [`cs tunnel` through a gateway on the phones](cs-tunnel-through-a-gateway-on-the-phones.md)).

## What is asked

`cs tunnel [bind:]desktop:devserver ...`, run in a devserver terminal whose window is open on a phone, forwards the devserver's port to the phone, so the phone can open that service, as it does today for a desktop.

## What exists today, by reading

- `cs tunnel` is reverse port forwarding from a devserver to the chan-desktop that owns the terminal's window (`crates/chan-revtunnel/design.md`): the devserver sends `tunnel_open` to the workspace app in that window, the app asks the desktop over native IPC to listen on a desktop port, and each accepted connection is spliced to the devserver's port over WebSockets. A standalone `chan serve` and the desktop's embedded host refuse it.
- The native side lives in `desktop/src-tauri/src/revtunnel.rs`. Nothing under `mobile/` handles `tunnel_open` (a search finds no handler), so on a phone the request most likely fails; what a person sees there (the error, the terminal's output) is not yet observed and is read first.

## To decide

- Whether the phone listens on a loopback port of its own (and how the person opens it: the phone's browser, or a Chan view), and what "desktop port" means on a phone.
- The phone's limits: a port that lives only while the app is in the foreground (Android and iOS suspend sockets), the loopback rules of v0.137.0's phone hardening, and the cap of tunnels.
- iOS and Android alike; the same `cs tunnel` syntax.

Next: the next iPhone install reads a tunnel end to end (`cs tunnel` in a devserver terminal, the pane menu's Tunnels row, the Safari view, the app sent to the background, and the window open on the Mac as well), and an Android reading the same once an SDK is allowed.
