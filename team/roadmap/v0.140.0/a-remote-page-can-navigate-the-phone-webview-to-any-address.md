# A remote page can navigate the phone WebView to any address

Status: accepted for v0.138.0 by the owner on 2026-12-04 as a follow-up row from the phone lane ("Add the seven rows"); not started, and not built in this round's phone lane. Moved to v0.139.0 at the v0.138.0 GA on 2026-12-09, not started in v0.138.0. Moved to v0.140.0 by the owner on 2026-12-09, after the v0.138.0 GA, its state unchanged ("everything else moves to v0.140").

## What is asked

The phone apps' single WebView goes only where the app sends it: the launcher, a connected gateway's pages, and the direct devservers a connect accepted. A page cannot navigate it elsewhere.

## What exists today, by reading

- One webview (`main`) navigates between the launcher and remote origins. Nothing filters its navigations, so a page it loads can send it to any URL.
- Native commands are granted per exact origin at connect, and [the release-build hardening row](the-phone-apps-keep-debug-surfaces-and-wide-permissions-in-release-builds.md) is to narrow the launcher's loopback grant, today every loopback port, to its exact origin. What stays open after it is the navigation: Tauri has no `remove_capability`, so an origin keeps its grant until the app restarts, and a page that navigates the WebView to a granted origin gets that origin's commands. The hardening row narrows grants and also lists inspection, event scoping and an Origin check; none of them filters where the WebView navigates.

## To decide

- The allow list's source of truth (the roster's proxy origins, the live direct connections, the launcher's loopback origin) and how a refused navigation is shown.
- Whether external links open in the system browser instead.

## Acceptance

- A page that navigates the WebView to an origin outside the list stays where it is; on iOS and Android alike, read on a device.

Next: design.
