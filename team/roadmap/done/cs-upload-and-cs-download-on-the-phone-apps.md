# `cs upload` and `cs download` on the phone apps

Status: shipped in v0.138.0: the phone apps take the browser's paths for `cs upload`, `cs download`, the Files pickers and downloads, with the iOS share sheet and Android's Downloads (merged at `95d6c6464` and `19642ff26` on `v0138/phone-integration`, on `main` since `48380cf07`); read in the iOS simulator against a direct devserver, before and after; not read on a device, on Android or through a gateway, and the Android code compiled by neither the lane nor CI; the review's follow-ups went to the owner without rows; closed at [v0.138.0](../../release/release-v0.138.0.md). Record before the close: accepted for v0.138.0 by the owner on 2026-12-05 as a follow-up row from the phone lane (decision 28, "1. New row: check first, then build (Recommended)"), after the owner asked "have we already validated that cs download and cs upload also work from mobile? and over gateway"; the owner chose by survey (decision 33, 2026-12-05) that the phones take the browser's paths. Built and read in the iOS simulator against a direct devserver; not yet read on a device, on Android or through a gateway. It follows [`cs tunnel` through a gateway on the phones](cs-tunnel-through-a-gateway-on-the-phones.md).

## What is asked

`cs upload <path>` and `cs download <path>`, run in a devserver terminal whose window is open on a phone, work there as they do on a desktop, on a direct devserver and through a gateway: the upload offers the phone's file picker and writes the picked files under the path, and the download saves the file where the phone's owner can open it.

## What existed before this row, by reading

- `cs upload` and `cs download` send `Upload` and `Download` control requests naming the terminal's window (`crates/chan-shell/src/cli.rs`), which the devserver turns into `upload` and `download` window commands for the workspace app showing that window.
- The workspace app takes its native paths in any Tauri webview (`isTauriDesktop()`, `web/packages/workspace-app/src/api/desktop.ts`), the phone apps included, since they carry the Tauri runtime and grant it to the devserver's origin: an upload raises the native picker and sends the files through `upload_files_native`, and a download calls `download_file_native` (`web/packages/workspace-app/src/state/store.svelte.ts`). The browser's paths, an upload request bubble with an `<input type="file">` picker (`uploadRequest.svelte.ts`) and an `<a download>` hand-off (`fileOps.downloadPath`), run only outside Tauri.
- The phone apps register neither native command: both are on the desktop-only list (`mobile/common/test_support/acl.rs`) and absent from the phone's handler (`mobile/common/src/lib.rs`). So by reading both fail on both phones with a refused call, after `cs` has already answered "upload request queued" or "download request queued", so the terminal reports success while the page fails: the status line shows "upload to ..." or "downloading ..." for a moment, then an upload shows no picker and leaves a failed transfer row and "upload failed", and a download leaves a failed transfer row whose Retry fails the same way. Nothing under `mobile/` answers a WebView download (no WKDownload delegate on iOS, no DownloadListener on Android) or gives Android's WebView a file chooser either, which matters only if the phones take the browser's paths. None of this has been observed.
- Through a gateway the browser's paths would be plain HTTP requests on the workspace's origin with the session cookie, which the gateway relays (`gateway/crates/devserver-proxy/src/proxy.rs`). On the native path the app's own side makes the request: the desktop borrows the webview's cookies and adds the CSRF header (`desktop/src-tauri/src/native_transfer.rs`). Not observed either.

## Decided

- The phones take the browser's paths (decision 33): the workspace app sends them down the upload card and the `<a download>` hand-off, and each phone answers its WebView's download. Native commands on the phones would have had to carry the gateway session, the CSRF header and the route themselves.
- Where a download lands: the iOS share sheet (Save to Files), Android's Downloads.
- A directory's download (the server's tar archive) was not put to the owner: it takes the same path as a file's, and was not read on a phone.

## What was built

- The workspace app asks whether the app runs a native transfer (`hostRunsTransfer`, `web/packages/workspace-app/src/api/nativeVocabulary.ts`): chan-desktop does, a phone app does not (its vocabulary lacks the commands; with no vocabulary read, a phone's user agent decides). The upload picker, the replace picker, the upload frame, a file's download and a draft's download take the browser's paths on a phone; so does a PDF export in the iOS app. In the Android app a PDF export fails with "not available in the Android app yet" (`hostSavesPageBytes`), since that app cannot read the page's `blob:` bytes.
- iOS (`mobile/common/src/downloads.rs`, `mobile/ios/src/share_sheet.rs`): the main WebView's downloads of http(s) and `blob:` addresses are saved under the app's temporary `downloads/` directory, one directory per download, and offered in the share sheet (Save to Files; Save Image is left out, as it needs a Photos usage description). A second download of an address already downloading is refused; each download is removed an hour after it finished, by the next download or the next start. The sheet is presented over whatever already shows.
- Android (`WebDownloads.kt`, `DownloadRequest.kt`): the WebView's download listener fetches the address through the WebView's own loopback proxy (so a gateway's origins ride WireGuard), with the WebView's user agent and cookies, follows no redirect, and saves under the server's file name: Android 10 and later in the shared Downloads collection, Android 9 in the app's own files. The upload uses the WebView's file chooser, which the app already answered. Not built on this host: no Android SDK; its JVM tests have not run.

## Read in the iOS simulator

Against a direct devserver (`dev/v0138/phones/designs/device-checklists.md`, item 19). Before: both commands answered "queued" and exited 0, and the page failed with "download_file_native" or "upload_files_native not allowed". After: `cs download` opens the share sheet on the file, with Save to Files; a second download while a sheet is up stacks its own; an image's sheet has no Save Image. `cs upload .` shows the Choose files card, whose button raises iOS's menu (Photo Library, Take Photo or Video, Choose Files), and a picked photo reached the workspace.

## Follow-ups proposed to the owner

From the review (`dev/v0138/phones/reviews/row10-transfers-review.md`): the iOS hook cannot see an HTTP error, so a failed download may be offered as a file (R10-5); downloads are taken from any frame or origin the main WebView shows (R10-7); an iOS download's failure shows only in the log (R10-11); a phone's page-side upload has no close guard, and `write_clipboard_html` is not on the phones (R10-15); the Android app cannot save page-made files (the PDF and metadata exports).

## Acceptance

- Read first, in the iOS simulator against a direct devserver: what `cs upload .` and `cs download <file>` do today, with the terminal's output and what the page shows.
- On a phone, `cs download <file>` saves the file where its owner can open it, and `cs upload <dir>` offers the picker and writes the picked files under `<dir>`, on iOS and Android, on a direct devserver and through a gateway; a test pins each native piece, and the gateway reading joins the device reading of the gateway tunnel row.

Next: the device readings, asked before the install: item 19 on the iPhone directly and through the owner's gateway (joined to row 8's gateway reading), and the four Android bench steps on the portal or a newer device.
