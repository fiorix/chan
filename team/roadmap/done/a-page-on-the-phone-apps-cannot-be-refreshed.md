# A page on the phone apps cannot be refreshed

Status: shipped in v0.138.0: Reload window in the phone apps' pane menu and in the tmux badge's menu, repairing the app's connection first (`b5098d618`, merged at `6904a31ce` on `v0138/phone-integration`, on `main` since `48380cf07`); read by unit and mounted tests with mutations and a WebKit smoke with an iPhone profile; not read in a simulator or on a device; closed at [v0.138.0](../../release/release-v0.138.0.md). Record before the close: built, not yet read on a phone. Accepted for v0.138.0 by the owner on 2026-12-02 ("we can add new roadmap item for mobile: support the page refresh and support `cs tunnel` in case it does not yet"); the owner chose menu items and no gesture on 2026-12-04.

## What is asked

A person on the phone apps (Android and iOS) can refresh the page they are on, the way a browser's reload does, when a page looks stuck or stale.

## What exists today

- The disconnect cover has a Reload button (v0.137.0, D19). It goes through the native recovery first (`mobile_recover_connection`) and falls back to the page's own reload only when that recovery does not refuse; on a refusal the person stays on the cover with the reason. See `web/packages/workspace-app/src/api/desktop.ts` (`reloadWindow`).
- Outside the cover the phone apps have no address bar. The workspace window's Reload window sits in the pane's right-click menu, which iOS never opens (WKWebView fires no `contextmenu` on a long-press), and in the command launcher. The launcher's command launcher, its only menu, already offers Reload on every surface (`ab16210fe`), through `reloadLauncher()`: recovery first, then `reload_window`. No pull-to-refresh gesture exists.
- The Android bench's `reload-cover-gateway-down` row drives a CDP page reload, not a person's action; it is a kit correction for later and says nothing about this row.

## Decided and built

- Menu items, no gesture (the owner, 2026-12-04): a downward drag inside a pane already scrolls a terminal, the editor or the launcher's list.
- The pane's hamburger lists Reload window after Search workspace, away from Close pane, in the phone apps only (`isTauriMobileApp()`: the Tauri runtime on a mobile user agent, an iPad's included); a phone's browser has its own reload and the desktop its right-click menu and chord.
- A tmux window's panes draw no strip and so no hamburger; in the phone apps the bar's tmux badge opens a menu with Command launcher and Reload window (the owner, decision 20, 2026-12-04).
- Both rows run `reloadWindow()`, the same path as the cover's Reload: native recovery first, then `reload_window`, so the v0.137.0 reload boundary rules hold. The status bar says the reload is under way, and a refusal stays there with its reason. What the WebView shows when a direct devserver's page is reloaded while that devserver is down is not yet read. The launcher keeps its existing Reload.
- A direct devserver's page recovers the local listeners only; a test pins that it gets that scope rather than a refusal.
- iOS and Android alike; built on `v0138/phone-refresh`.

Next: read it on the simulator (Reload window in a workspace window and a tmux window, with the keyboard up and down; a direct devserver stopped, then the cover's Reload, since the cover hides the strip; started again, then Reload), then on the owner's iPhone with the next install.
