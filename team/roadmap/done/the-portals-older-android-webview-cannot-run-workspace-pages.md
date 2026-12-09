# The Portal's older Android WebView cannot run workspace pages

Status: shipped in v0.138.0: a stated engine floor (Chromium 116, Safari 17.4) with one screen that says what to update, and the iOS and macOS minimums raised to 17.4 and 14.4 (`5773c5759`, `46ea32f5e`, `7bc6f152c`, merged at `837cac051` on `v0138/phone-integration`, on `main` since `48380cf07`); read by the launcher tests and a WebKit smoke without `AbortSignal.any`; not read on the Portal or an older Chromium, and the desktop bundle, its Info.plist and the updater manifest not produced; closed at [v0.138.0](../../release/release-v0.138.0.md). Record before the close: built, not yet read on a device. Accepted as not in v0.137.0 by the owner on 2026-12-02 (question 11, "taking yur recommendations for the open items": "Not in v0.137"); taken into v0.138.0's phone lane, where the owner chose a stated minimum with a clear screen (decision 11, 2026-12-04) and said "the portal device is an old device, we don't need to stress much about it... im happy with whatever is a reasonable floor for chrome on android; dont spend much time on this".

## What exists

On the owner's Meta Portal, Android's system WebView is Chromium 102. Workspace pages use browser features newer than that, so the phone app on that device cannot run them. Newer Android WebViews run them.

## Read (static, on the built bundles)

- A workspace page composes each request's signal with `AbortSignal.any` (`web/packages/workspace-app/src/api/transport.ts`), which arrived in Chromium 116 and iOS 17.4. Without it every API call with a timeout or a caller's signal throws before `fetch`, so a page cannot load its data. That alone explains the Portal.
- Also above Chromium 102: `URL.canParse` (Chromium 120) through mermaid's URL sanitizer, so a diagram with a link fails to render, on Chromium 116 to 119 too, above the floor; and styling that is dropped rather than broken (`color-mix()`, `:has()`, container queries and others).

## Decided and built

- Chan states a minimum and says so on older engines (the owner, decision 11): the launcher probes `AbortSignal.any` before anything mounts and, without it, shows only one screen with what Chan needs, the engine's version where the user agent states one, and what to update: Android System WebView from Google Play (some devices cannot update it, and Chan does not run on them), iOS through Software Update, or the browser. No Chromium 102 support work; the Portal is unsupported.
- The iOS app's minimum is iOS 17.4, the first with `AbortSignal.any` (the owner, decision 21), in the Tauri config and the Xcode project, and a test keeps them and the launcher's screen in step; the iOS e2e contract checks follow.
- The desktop app's macOS minimum is 14.4, whose WebKit is Safari 17.4's (the owner, decision 22, after row 7's review found the same gap there), and in the desktop app the screen names macOS, WebKitGTK or WebView2 instead of the browser; a test keeps the launcher's macOS floor and the desktop config in step.
- Known limits: the screen guards the launcher only, so a workspace page opened directly (a bookmark, a `chan serve` URL) still fails without it; and mermaid diagrams with links need Chromium 120.
- Built on `v0138/phone-webview-floor`.

Next: read the screen on the Portal; the next iPhone install shows the app still installs on the owner's iOS.
