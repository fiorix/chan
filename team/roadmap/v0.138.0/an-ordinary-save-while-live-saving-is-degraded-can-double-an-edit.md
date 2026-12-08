# An ordinary save while live saving is degraded can double an edit

Status: accepted for v0.138.0 by the owner on 2026-12-02; built on branch `v0138/docs-degradedsave` with its browser check `scripts/e2e/browser-smoke/checks/69-doc-held-save.mjs`; that branch's review ended in the review of the v0.138.0 text-safety candidate, which holds it and is in review, and it lands with the candidate. The check has not run against the candidate's server. What it closes and what it leaves are at the end of this item.

## What is there now

At `5ed478da13c794f2b062025e2e953a272cce823a`, a degraded document session stops its push pump but can retain an open socket and installed collaborative editor. The classic save path remains available once its prior push has a known outcome (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::maybePush`, `DocSession::isOutagePaused`, `DocSession::fallbackSettlement`, `web/packages/workspace-app/src/state/tabs.svelte.ts:performSaveOnce`). It submits the full editor text and its authority-version precondition through HTTP (`web/packages/workspace-app/src/state/tabs.svelte.ts:performSaveOnce`, `web/packages/workspace-app/src/api/client.ts:api.write`). The document settlement work changed unanswered-push handling and save-line reasons, but leaves this reachable degraded classic-save path in place (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::judgeFrame`, `DocSession::mirror`).

The server routes that HTTP replacement through the live document as a synthetic `$http` update and fans it to every attachment, including the writer's still-open socket (`crates/chan-server/src/routes/files.rs:write_via_session`, `crates/chan-server/src/doc_sessions/mod.rs:DocSession::apply_http_replace`). The client applies `$http` as another writer's update because it does not carry the editor's collaborative client ID (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::onUpdates`). If the local edit is still pending in that editor, the full-body replacement and local pending change can both be applied; the code path permits duplicated text. A successful fallback hook starts a fresh dial only after the PUT, too late to prevent an earlier echo (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::healAfterFallbackSave`, `web/packages/workspace-app/src/state/tabs.svelte.ts:performSaveOnce`).

## Desired contract

An ordinary save during a reachable live-channel degradation applies each edit once. A confirmed HTTP body becomes a known accepted baseline; edits made after that body's capture remain local until they can be reconciled and sent once. A precondition refusal is not acceptance, while a lost response or a failed disk flush may follow an accepted authority write and must remain unknown until evidence resolves it. A successful HTTP response is not by itself a receipt for every concurrent peer change.

## Implementation boundaries

- Select one bounded shape before implementation: hand the exact immutable PUT body and request identity to the document session before dispatch and fence inbound adoption until it settles; suppress classic PUT while the live socket can still deliver collaborative updates and reconcile first; or close that socket before PUT, then redial and judge against the submitted body.
- A handoff must distinguish this request's `$http` update from another writer's `$http` update without treating all synthetic updates as local. It must cover save-time text transformation, remounts, a delayed response, and a snapshot that races the request.
- If classic PUT is suppressed, the save line must say that saving is paused while the channel is degraded. The existing permanent-stop fallback remains available after the live channel is actually retired. Budget roughly 5 to 9 engineering hours for the selected client shape and adversarial tests, plus review.

## Acceptance

1. With a degraded but open document socket, type `Y` over `hello`, save, and deliver the server's `$http` echo before the HTTP response: editor, authority, and disk end at `helloY`, never `helloYY` even transiently.
2. Type `Z` during the PUT, then settle it: the accepted body is `helloY`, the final text is `helloYZ`, and only `Z` is sent after reconciliation.
3. Cover peer edits before and after PUT, another writer's `$http`, equal-body success with no echo, 409 refusal, accepted authority write followed by 503 flush failure, lost response, socket loss, snapshot before response, remount, and save-time text transformation.
4. A mutation that removes the pre-dispatch fence or treats every `$http` as this tab's write fails; a suppressed-PUT shape instead proves zero PUTs while the socket can still echo and proves eventual save or a clear paused state.

## What v0.138.0 closes

As built in the text-safety candidate, read on 2026-12-08; the rules as built are stated in `web/packages/workspace-app/src/editor/design.md` (from "A document session is the tab's one writer").

The candidate takes the boundaries' second shape: a document session is the tab's one writer until it stops for good, and no classic write of the tab's text is sent meanwhile, whatever the session's status and its socket's state, by autosave, an explicit save, a close's save or the conflict dialog's Overwrite. Every classic write passes one gate that asks the session (`web/packages/workspace-app/src/state/tabs.svelte.ts:isDocSavePaused`, `web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::ownsSaves`). A save asks the session to confirm every local edit and waits for the server's flush (`DocSession::flush`); every other ending holds the save, with its reason on the save line and the unsaved mark on the tab, which ends only through `web/packages/workspace-app/src/state/tabs.svelte.ts:endUnsavedMark`. So no `$http` copy of the tab's own text reaches it beside its pending edit: acceptances 1 and 2 hold because no such write is sent, and acceptance 4 holds in its suppressed-write form, zero classic writes while a session holds the save and a held state the save line names. A session that stops for good hands a waiting save to the classic path in the same call.

## What v0.138.0 does not close

- **No HTTP path while the channel is down.** While the live channel cannot complete a save and the session has not stopped for good, the tab does not write the file, even where a plain HTTP request would get through; it says so and keeps the text. A push over HTTP is [a lost answer to a live push is settled by inference](../v0.139.0/a-lost-answer-to-a-live-push-is-settled-by-inference.md), and a replica that never writes whole text is [a tab's unconfirmed edits live in an editor mount and are rebuilt from text](../v0.139.0/a-tabs-unconfirmed-edits-live-in-an-editor-mount-and-are-rebuilt-from-text.md).
- **A push in doubt at a session's end holds the saves.** The tab keeps its text and its mark and writes nothing until a session takes it again and judges the push.
- **Saved means acknowledged, not durable.** A session that ends over text the server took and has not written leaves the tab reading saved, since that write is the server's to finish (a rename away from the path, and an attach refused for good, mark the tab unsaved instead), and a crash within one record tick of an acknowledgement loses that edit, a case the owner waived for this release on 2026-12-08: [a live push is acknowledged before its text is durable](../v0.139.0/a-live-push-is-acknowledged-before-its-text-is-durable.md).
