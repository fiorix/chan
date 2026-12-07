# A native hide, close or quit does not ask a page about unconfirmed edits

Status: accepted for v0.139.0 on 2026-12-06 with the harmonised editing design, which the owner set as the plan that day ("let's carry on from this session and start building what fable has suggested"); not started. It follows [a classic save that lands after a tab's first attach doubles its edit](a-classic-save-that-lands-after-a-tabs-first-attach-doubles-its-edit.md) and [two unsaved tabs of one file share one recovery copy, and a failed copy says so only on the console](two-unsaved-tabs-of-one-file-share-one-recovery-copy-and-a-failed-copy-says-so-only-on-the-console.md).

## What is there now

At `75d8cc3458c00964f9228328643d5e808d55b766`, the v0.138.0 text-safety candidate, a window's hide writes every tab's input to its recovery buffer and asks the desktop to bury the window, which closes a workspace window's webview with no unload event the page can count on (`web/packages/workspace-app/src/state/closeConfirm.svelte.ts:flushAndHideWindow:183-188`); a window's close writes the buffers and asks for native admission (`flushAndCloseWindow:194-216`). A tab close saves the tabs that read dirty (`web/packages/workspace-app/src/state/tabs.svelte.ts:confirmCloseTabs:3708-3785`), and `cs pane close` and the pane snapshot compare text with saved text (`web/packages/workspace-app/src/state/store.svelte.ts:paneCloseBlock:1783-1787`, `paneQueryTab:1792-1815`). None waits for unconfirmed updates to be confirmed, and none knows whether the recovery copy it wrote was stored. On a phone the system can kill a hidden WebView with no `pagehide`.

It answers the parity case of closing or quitting with unsent text: today it asks and keeps the text; it should drain, then ask one question, or none when everything is acknowledged.

## Desired contract

A close drains first, asks once, and never offers to keep what it could not store.

- **Drain, then ask.** Closing a tab or a window with updates still unconfirmed first waits for their confirmation, up to 2 s, while a transport is up, and asks only if updates are still unconfirmed.
- **The question.** "Keep on this device and close" is offered only after a synchronous write of the recovery copy has succeeded; the copy is what the next page that claims the tab resumes from. Otherwise the question says the text cannot be kept on this device and offers "Keep editing" and "Close without these edits", which also removes the copy.
- **The desktop asks the page first.** Before a hide, a close, a quit, and `cs window hide` or `cs window rm`, the desktop asks each page, bounded, and the question runs in that preflight. One question covers all the windows of a quit.
- **Phones.** The recovery copy is written synchronously when the page turns hidden, as well as on its debounce. Leaving a remote origin for Computers runs the same preflight. A replaced transport redials at once.

## Implementation boundaries

- The page, the desktop shell and the phone apps. It reads the tab states of [a classic save that lands after a tab's first attach doubles its edit](a-classic-save-that-lands-after-a-tabs-first-attach-doubles-its-edit.md) and the copy's write result of [two unsaved tabs of one file share one recovery copy, and a failed copy says so only on the console](two-unsaved-tabs-of-one-file-share-one-recovery-copy-and-a-failed-copy-says-so-only-on-the-console.md).
- The desktop's close and quit paths and the phones' were not read for the plan; they are read before this item is built.
- That a copy written just before a kill survives it in WKWebView, WebKitGTK, WebView2 and the phones' WebViews is measured before "kept on this device" is offered on that shell.

## Acceptance

1. A close with a push in flight that is confirmed within the drain asks nothing.
2. A close whose copy write failed does not offer to keep, and says why.
3. A desktop hide, close and quit, `cs window hide` and `cs window rm`, and a phone's switch to Computers each ask before they close a page with unconfirmed updates; a quit asks once for all its windows.
4. Each rule has a test shown red with the rule removed, and the desktop paths are read in chan-desktop on each platform.
