# `cs upload` and `cs download` on the phone apps

Status: accepted for v0.138.0 by the owner on 2026-12-05 as a follow-up row from the phone lane (decision 28, "1. New row: check first, then build (Recommended)"), after the owner asked "have we already validated that cs download and cs upload also work from mobile? and over gateway"; not started. It follows [`cs tunnel` through a gateway on the phones](cs-tunnel-through-a-gateway-on-the-phones.md).

## What is asked

`cs upload <path>` and `cs download <path>`, run in a devserver terminal whose window is open on a phone, work there as they do on a desktop, on a direct devserver and through a gateway: the upload offers the phone's file picker and writes the picked files under the path, and the download saves the file where the phone's owner can open it.

## What exists today, by reading

- `cs upload` and `cs download` send `Upload` and `Download` control requests naming the terminal's window (`crates/chan-shell/src/cli.rs`), which the devserver turns into `upload` and `download` window commands for the workspace app showing that window.
- The workspace app takes its desktop paths only under chan-desktop (`isTauriDesktop()`, `web/packages/workspace-app/src/state/store.svelte.ts`). On a phone it takes the browser's: an upload request bubble whose tap opens an `<input type="file">` picker (`web/packages/workspace-app/src/state/uploadRequest.svelte.ts`), and a download through an `<a download>` hand-off to the browser's download manager (`fileOps.downloadPath`).
- The phone apps handle neither: nothing under `mobile/` answers a WebView download (no WKDownload delegate on iOS, no DownloadListener on Android) or gives Android's WebView a file chooser, while iOS's WKWebView presents a picker for a file input on its own. So by reading a download most likely does nothing on either phone, or opens the file in place, and an upload most likely works on iOS and not on Android. None of this has been observed.
- Through a gateway both are plain HTTP requests on the workspace's origin with the session cookie, which the gateway relays (`gateway/crates/devserver-proxy/src/proxy.rs`); not observed either.

## To decide

- Where a download lands on each phone: the iOS share sheet or Files, Android's Downloads.
- Whether a directory's download (an archive) is in scope on the phones.

## Acceptance

- Read first, in the iOS simulator against a direct devserver: what `cs upload .` and `cs download <file>` do today, with the terminal's output and what the page shows.
- On a phone, `cs download <file>` saves the file where its owner can open it, and `cs upload <dir>` offers the picker and writes the picked files under `<dir>`, on iOS and Android, on a direct devserver and through a gateway; a test pins each native piece, and the gateway reading joins the device reading of the gateway tunnel row.

Next: read.
