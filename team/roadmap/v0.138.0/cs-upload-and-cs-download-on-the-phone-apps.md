# `cs upload` and `cs download` on the phone apps

Status: accepted for v0.138.0 by the owner on 2026-12-05 as a follow-up row from the phone lane (decision 28, "1. New row: check first, then build (Recommended)"), after the owner asked "have we already validated that cs download and cs upload also work from mobile? and over gateway"; not started. It follows [`cs tunnel` through a gateway on the phones](cs-tunnel-through-a-gateway-on-the-phones.md).

## What is asked

`cs upload <path>` and `cs download <path>`, run in a devserver terminal whose window is open on a phone, work there as they do on a desktop, on a direct devserver and through a gateway: the upload offers the phone's file picker and writes the picked files under the path, and the download saves the file where the phone's owner can open it.

## What exists today, by reading

- `cs upload` and `cs download` send `Upload` and `Download` control requests naming the terminal's window (`crates/chan-shell/src/cli.rs`), which the devserver turns into `upload` and `download` window commands for the workspace app showing that window.
- The workspace app takes its native paths in any Tauri webview (`isTauriDesktop()`, `web/packages/workspace-app/src/api/desktop.ts`), the phone apps included, since they carry the Tauri runtime and grant it to the devserver's origin: an upload raises the native picker and sends the files through `upload_files_native`, and a download calls `download_file_native` (`web/packages/workspace-app/src/state/store.svelte.ts`). The browser's paths, an upload request bubble with an `<input type="file">` picker (`uploadRequest.svelte.ts`) and an `<a download>` hand-off (`fileOps.downloadPath`), run only outside Tauri.
- The phone apps register neither native command: both are on the desktop-only list (`mobile/common/test_support/acl.rs`) and absent from the phone's handler (`mobile/common/src/lib.rs`). So by reading both fail on both phones with a refused call, after `cs` has already answered "upload request queued" or "download request queued", so the terminal reports success while the page fails: the status line shows "upload to ..." or "downloading ..." for a moment, then an upload shows no picker and leaves a failed transfer row and "upload failed", and a download leaves a failed transfer row whose Retry fails the same way. Nothing under `mobile/` answers a WebView download (no WKDownload delegate on iOS, no DownloadListener on Android) or gives Android's WebView a file chooser either, which matters only if the phones take the browser's paths. None of this has been observed.
- Through a gateway the browser's paths would be plain HTTP requests on the workspace's origin with the session cookie, which the gateway relays (`gateway/crates/devserver-proxy/src/proxy.rs`). On the native path the app's own side makes the request: the desktop borrows the webview's cookies and adds the CSRF header (`desktop/src-tauri/src/native_transfer.rs`). Not observed either.

## To decide

- Which path the phones take: the two native commands built for the phones (a picker for the upload and a save for the download, on iOS and Android), or the workspace app sending the phones down the browser's paths when the app does not grant the native commands (`hostVocabulary()`, `web/packages/workspace-app/src/api/nativeVocabulary.ts`, which also tells an older installed build from a newer one), with a WebView download handler on each phone and a file chooser on Android. Native commands on a phone would carry the gateway session, the CSRF header and the route themselves: its tunnel legs carry the session and the route (`mobile/common/src/revtunnel.rs`), and its own unsafe gateway requests the CSRF header (`mobile/common/src/devserver.rs`).
- Where a download lands on each phone: the iOS share sheet or Files, Android's Downloads.
- Whether a directory's download (an archive) is in scope on the phones.

## Acceptance

- Read first, in the iOS simulator against a direct devserver: what `cs upload .` and `cs download <file>` do today, with the terminal's output and what the page shows.
- On a phone, `cs download <file>` saves the file where its owner can open it, and `cs upload <dir>` offers the picker and writes the picked files under `<dir>`, on iOS and Android, on a direct devserver and through a gateway; a test pins each native piece, and the gateway reading joins the device reading of the gateway tunnel row.

Next: read.
