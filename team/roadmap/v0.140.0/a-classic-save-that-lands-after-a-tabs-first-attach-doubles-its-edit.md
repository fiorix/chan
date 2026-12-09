# A classic save that lands after a tab's first attach doubles its edit

Status: accepted for v0.139.0 on 2026-12-06 with the harmonised editing design, which the owner set as the plan that day ("let's carry on from this session and start building what fable has suggested"); not started. It follows [a tab's unconfirmed edits live in an editor mount and are rebuilt from text](a-tabs-unconfirmed-edits-live-in-an-editor-mount-and-are-rebuilt-from-text.md). Moved to v0.140.0 by the owner on 2026-12-09, after the v0.138.0 GA, its state unchanged ("everything else moves to v0.140").

## What is there now

In the v0.138.0 text-safety candidate, a tab saves whole text over the files route while it has no live session, and pushes once a session takes it. A classic save still in transit after the page's request failed, which lands after that tab's first attach, is applied as another writer's update: the server's attach fence refuses only a write that arrived before the attach, and the page's hold of the attach while a save runs does not reach a request already on the wire. A page of v0.138.0 meets its push of the same edit answered `push-stale`, holds the edit and asks, so the edit lands once (`crates/chan-server/src/routes/files.rs:a_late_classic_write_naming_the_version_lands_once_and_the_first_attach_edit_is_stale`); its cost is a question over text the server already holds. A v0.137 page pushes the edit again and it lands twice; an ignored test states that (`known_defect_a_late_classic_write_naming_the_version_doubles_the_first_attach_edit`), and v0.138.0 ships it for a page one release behind.

Around that write the page keeps machinery that exists because the base a tab's text descends from sits on tab objects: one gate every classic write passes to ask the session (`web/packages/workspace-app/src/state/tabs.svelte.ts:isDocSavePaused`), a base the session names through one door (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::writeTabBase`), a first-attach judgment, and an unsaved mark inferred from the server's words (`web/packages/workspace-app/src/state/tabs.svelte.ts:endUnsavedMark`, `isDirty`). The tab says whether its text is saved by inference, and the close question, the pane snapshot and autosave read that inference.

## Desired contract

A replica never writes whole text, and its state is read from the replica alone.

- **Saving is a flush request.** A replica's save asks the server to write the file now, on the socket or with `POST /api/doc/sync`, and is answered by the flush's result. It carries no text and holds nothing: the text is kept once acknowledged.
- **Three states.** Unsaved: an update is unconfirmed, or the server last said it cannot record or cannot write the file. Saved: nothing is unconfirmed. Offline: unsaved, with no transport up. Beside them, one line when the recovery copy cannot be stored. While the server cannot record, the tab offers "Save a copy", a create-only classic write to another path. The tab's mark, the close question and the pane snapshot read these states; nothing is inferred about the file.
- **Classic tabs stay classic.** A tab that is not a replica (a draft, a document over the size cap or with CRLF line ends, a drawing until [a drawing's version does not identify which session issued it](a-drawings-version-does-not-identify-which-session-issued-it.md), every tab of a standalone window) saves whole text with the file's token and base hash, as v0.138.0 does.
- **A missing file.** Where the file was deleted or moved outside chan under a tab, the tab offers Save here (create-only), Find and Close, and its replica and recovery copy keep the text meanwhile.
- **What goes.** For replicas: every classic write, the classic-write gate, the named and unbound bases, the first-attach judgment and its choice, the classic conflict dialog, the changed-on-disk banner, the "save unconfirmed" wait, the hold of a save over a push in doubt, and every question about another server object.

## Implementation boundaries

- The page. It needs the replica, its pump and its question; the removals come last, since today's gate guards the classic write until the replica's push replaces it.
- The tab fields the page writes for a live tab keep being written until this item removes their last reader.
- A page of v0.138.0 keeps its own first-attach window until it reloads; its classic write meets the base rule of [a lost answer to a live push is settled by inference](a-lost-answer-to-a-live-push-is-settled-by-inference.md).

## Acceptance

1. No replica sends a whole-text write on any path (autosave, an explicit save, a close's save, Save here, Overwrite), shown by a test over every save path; the ignored test's schedule, driven from a page of this release, doubles nothing.
2. The tab reads unsaved, saved and offline under each server word: an echo, `push-failed`, a flush error, a lost transport and a recovery copy that cannot be stored.
3. "Save a copy" creates only, and is offered only while the server cannot record.
4. Each exit of the missing-file question keeps the tab's text.
5. Each removed mechanism has no remaining reader, and each rule has a test shown red with the rule removed.
