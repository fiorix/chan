# An ordinary save while live saving is degraded can double an edit

Status: accepted for v0.138.0 by the owner on 2026-12-02; built, in review on branch `v0138/docs-degradedsave`.

## What is there now

At `5ed478da13c794f2b062025e2e953a272cce823a`, a degraded document session stops its push pump but can retain an open socket and installed collaborative editor. The classic save path remains available once its prior push has a known outcome (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::maybePush:963-974`, `DocSession::isOutagePaused:455-472`, `DocSession::fallbackSettlement:656-660`, `web/packages/workspace-app/src/state/tabs.svelte.ts:performSaveOnce:6800-6849`). It submits the full editor text and its authority-version precondition through HTTP (`web/packages/workspace-app/src/state/tabs.svelte.ts:performSaveOnce:6864-6896`, `web/packages/workspace-app/src/api/client.ts:api.write:1023-1055`). The document settlement work changed unanswered-push handling and save-line reasons, but leaves this reachable degraded classic-save path in place (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::judgeFrame:1073-1117`, `DocSession::mirror:1792-1814`).

The server routes that HTTP replacement through the live document as a synthetic `$http` update and fans it to every attachment, including the writer's still-open socket (`crates/chan-server/src/routes/files.rs:write_via_session:2754-2774`, `crates/chan-server/src/doc_sessions/mod.rs:DocSession::apply_http_replace:889-953`). The client applies `$http` as another writer's update because it does not carry the editor's collaborative client ID (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::onUpdates:1659-1718`). If the local edit is still pending in that editor, the full-body replacement and local pending change can both be applied; the code path permits duplicated text. A successful fallback hook starts a fresh dial only after the PUT, too late to prevent an earlier echo (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::healAfterFallbackSave:662-674`, `web/packages/workspace-app/src/state/tabs.svelte.ts:performSaveOnce:6928-6929`).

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
