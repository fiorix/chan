# A lost answer to a live push is settled by inference

Status: accepted for v0.139.0 on 2026-12-06 with the harmonised editing design, which the owner set as the plan that day ("let's carry on from this session and start building what fable has suggested"); not started. It follows [a document's version and id end with its server object](a-documents-version-and-id-end-with-its-server-object.md). Moved to v0.140.0 by the owner on 2026-12-09, after the v0.138.0 GA, its state unchanged ("everything else moves to v0.140").

## What is there now

In the v0.138.0 text-safety candidate, the server confirms a push by its echo and `push-ok` on the socket that sent it (`crates/chan-server/src/doc_sessions/mod.rs:DocAttachHandle::push`), and the page mints a fresh client id at every install of collab (`web/packages/workspace-app/src/state/docSync.svelte.ts:freshClientId`, `DocSession::tryAttach`). After a redial or a remount the page cannot recognise its own entries in the log, so an unanswered push is judged at the next snapshot by its text: its sent text there means it landed, its base text that it did not, and any other text that the outcome is not known, when the tab keeps its text and asks ([a remounted editor can push old text over a peer's edit, and a dead socket keeps edits unsent](../done/a-remounted-editor-can-push-old-text-over-a-peers-edit-and-a-dead-socket-keeps-edits-unsent.md)).

A whole-text HTTP write to a live document is logged as one update under the synthetic author `$http`, which is not its writer, judged by preconditions of its own (`crates/chan-server/src/doc_sessions/mod.rs:DocSession::apply_http_replace`, `crates/chan-server/src/self_writes.rs:check_write_preconditions_based`): an equal base hash satisfies it whatever version it names, so a delayed write whose base text the document returned to is taken ([a classic save whose answer was lost can land after the page's later requests](../done/a-classic-save-whose-answer-was-lost-can-land-after-the-pages-later-requests.md)).

It answers the parity case of a lost acknowledgement: the next attach settles it exactly, nothing asked.

## Desired contract

Every update a client sends is numbered, and the server keeps how far each client's updates landed.

- **An attach names the client and settles it.** An attach carries the lineage id (or the file's token where the page holds no lineage), the version and the client id. Under the state lock the session first ends every older attachment of that client id; a push from an ended attachment is refused with the reason `superseded` on the existing `error` frame. It then answers a resume (the entries since, the client's own included) or a reset: a snapshot that says why and carries this client's receipt, a number or `unknown`.
- **A push lands at most once.** Each update carries its client's sequence number (`seq`). A push is applied only at the head, only from an attachment under its own client id, and only when its first number is above the client's receipt; each applied update raises the receipt. A second delivery is refused by its version and by its number. Nothing but a client's own updates is ever logged under its id.
- **The same over HTTP.** `POST /api/doc/sync` takes the attach's fields and, optionally, one push and a flush request, and answers as the attach does, then as the push does. It has a row in `route_authority.rs` for the local caller, the owner and a grantee.
- **Whole-text writers have a base.** A writer with no client of its own (a page of v0.138.0's classic write, an upload that replaces a text file, the resolve route) goes through the session of a path that has a lineage, loaded when none is, and is logged as one entry of whole-line hunks under a synthetic author, never under a client id, its text line-end-normalised first. One that names the lineage and its version is applied at the head and refused behind it; one that names only a file time names the checkpoint and is applied only where the head is the checkpoint; one that names nothing is merged as an outside edit. An equal text is a success that changes nothing. A path with no lineage is judged by the file's token and base hash as v0.138.0 judges it; the attach fence and the base hash's admission across objects go, since a version does not repeat inside one lineage.

## Implementation boundaries

- Server. It needs the lineage of [a document's version and id end with its server object](a-documents-version-and-id-end-with-its-server-object.md); the receipts live in that record. The page's half is [a tab's unconfirmed edits live in an editor mount and are rebuilt from text](a-tabs-unconfirmed-edits-live-in-an-editor-mount-and-are-rebuilt-from-text.md). The MCP writer and link rewrites go through the session with [a link rewrite or an MCP write goes around a live session and a conflict answer drops the other side](a-link-rewrite-or-an-mcp-write-goes-around-a-live-session-and-a-conflict-answer-drops-the-other-side.md).
- Every addition is a field an older peer ignores, or a frame or route sent only to a peer that announced it: `client` on the attach query, `seq` on updates, `reset` and `landed` on the snapshot. No new client frame type is added, since an unknown one closes the socket.
- A page of v0.138.0 names no client: its pushes are logged under the ids they carry, with no numbers and no receipt, a reset gives it a snapshot it judges as it does today, and its classic write names the version and id it holds and meets the base rule.

## Acceptance

1. A push from an ended attachment never applies; a duplicate push is refused by its version and by its number.
2. A push whose answer was lost is settled at the next attach by the receipt, over the socket and over `POST /api/doc/sync`, with nothing asked.
3. An evicted receipt answers `unknown`.
4. A whole-text write behind the head is refused and one at the head is applied, by lineage version and by checkpoint time; a write that names nothing merges as an outside edit.
5. A page of v0.138.0 attaches, pushes and writes classically against this server and loses nothing.
6. Each rule has a test shown red with the rule removed.
