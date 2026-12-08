# A renamed file's editor compares versions of two different documents

Status: accepted for v0.138.0 by the owner on 2026-12-02; not landed. Extended on 2026-12-05, when the owner accepted the text-safety rows, with a move's sources and destinations: a move within the flush delay leaves a confirmed edit at the old path, and new content at a path whose session lingers meets that session's text. The original rationale and contract stand; the additions are the paragraphs and list items marked "Added on 2026-12-05". Its session half and its file safety were built and reviewed on the unmerged branch `v0138/docs-ren` and do not land as built: on 2026-12-06 the owner set the harmonised editing design as the plan, under which the sessions under a move end and are not carried, and the branch's no-replace renames become [a draft promotion or an upload can replace a file that appeared after its check](a-draft-promotion-or-an-upload-can-replace-a-file-that-appeared-after-its-check.md). Moved to v0.139.0 the same day, under that file-safety item, which it needs. Amended on 2026-12-07 with the plan's move: the section "Amended on 2026-12-07" holds where it differs from the contract above, and its acceptance replaces acceptances 4 to 6.

## What is there now

At `19642ff26aac33482954f0e12e5eb26c2b18ab72`, a file or directory rename releases the old document session and changes the tab path in place while preserving the editor buffer and save metadata, without clearing the tab's authority version (`web/packages/workspace-app/src/state/tabs.svelte.ts:rekeyTabsForRename`). A new document session is acquired under the new path (`web/packages/workspace-app/src/state/docSync.svelte.ts:acquireDocSession`); its first snapshot judges an inherited unresolved push by comparing the new path's version with the version the tab kept from the old path (`DocSession::onSnapshot`), and when that snapshot holds the local text for a choice, the tab keeps the old path's version (`DocSession::onSnapshot`). A classic save passes the tab's authority version to the new path's HTTP write, where the live session checks it against that path's version (`web/packages/workspace-app/src/state/tabs.svelte.ts:performSaveOnce`, `crates/chan-server/src/doc_sessions/mod.rs:DocSession::apply_http_replace`). Nothing binds the inherited token to the old path or clears it on rename.

Version zero is common for both old and new paths. Equal numbers can therefore be mistaken for comparable history even though the old path's unresolved operation cannot land in the new path's authority. The resulting hold or save refusal can ask for a choice without evidence of a conflict in the renamed document.

Added on 2026-12-05. At `19642ff26aac33482954f0e12e5eb26c2b18ab72`, a move renames on disk without consulting either session registry (`crates/chan-server/src/routes/files.rs:api_move`); outside its tests, `routes/files.rs` consults them only in the read, resolve and write routes (`crates/chan-server/src/routes/files.rs:api_read_file`, `api_resolve_session_conflict`, `api_write_file`), and `crates/chan-server/src/routes/drafts.rs` not at all, so the transfer, create, upload and draft-promotion routes create content at a path without asking either. A confirmed edit still inside the 800 ms flush debounce (`crates/chan-server/src/doc_sessions/mod.rs:DOC_FLUSH_DEBOUNCE`) stays in the session at the old path, and the moved file carries the older text. At the destination, a session that lingers removed takes the new file in as a disk update of the old session object, its version and attachments continuing (`crates/chan-server/src/doc_sessions/mod.rs:reconcile_session_locked`, `DocSession::merge_disk`). One that lingers conflicted keeps its old text as the authority and only refreshes its retained disk side to the new file (`crates/chan-server/src/doc_sessions/mod.rs:reconcile_conflicted_locked`), while every read of the path serves the old text (`crates/chan-server/src/routes/files.rs:api_read_file`) and a resolve's Overwrite writes it over the new content.

## Desired contract

A version and any pending operation lineage belong to a document identity, not just a tab. Rename transfers that identity only when the server explicitly proves continuity; otherwise the new path starts with a fresh authority reading and the old path's version cannot settle, block, or authorize a save against it. The user's dirty text remains in the editor and recovery copy throughout the rekey.

Added on 2026-12-05: a move keeps every confirmed edit, and new content at a path starts with a new session.

- Before a move or a transfer (move and copy, every source up front), the server loads any dormant recovery record at each source path and under it and flushes every document and drawing session there. A source whose session stays dirty or conflicted refuses the operation, naming the paths, and keeps its session live. On a move, the moved sessions are closed and their records removed only after the rename succeeded, and never a session whose text reached neither its file nor its record.
- Every route that creates content at a path (move, transfer, create, draft promotion, upload, and the control socket's open) checks the destination, exact and under a directory: a dirty or conflicted session there refuses, and a lingering removed one is evicted first.
- Classic writes and a move are serialized: a write the server admitted before the move, at a source or under a source directory, finishes, applied or refused, before the move flushes and renames that source, so an applied write's text goes with the move and no admitted write renames over a source after it. A request the page sent before the move that reaches the server only after it is fenced by [a classic save whose answer was lost can land after the page's later requests](../v0.138.0/a-classic-save-whose-answer-was-lost-can-land-after-the-pages-later-requests.md), not by this item. On the page, a path being moved, with every path under it, holds its classic saves and ignores a `removed` frame's side effects until its tabs are rekeyed.

## Implementation boundaries

- Handle single-file and directory renames, the immediate old-session release, new-path acquisition, and any classic save before the new snapshot arrives.
- Keep the moved file's valid disk mtime precondition where the server preserves it, but clear or rebind the document authority token and unresolved-operation guard by proven identity rather than by equal numeric version.
- Preserve local edits and give a real conflict choice only when the new path's own text or token provides evidence for one; do not silence a genuine peer edit at the destination.
- Added on 2026-12-05: the source flush, the record removal and the per-path lock come from [the server treats a path that holds unwritten authority text as free](../v0.138.0/the-server-treats-a-path-that-holds-unwritten-authority-text-as-free.md). A refusal answers 409 naming the paths; documents and drawings alike.

## Acceptance

1. Start an unanswered edit on the old path, rename to a new path whose authority also reports version zero, and reopen: the old push cannot cause an inert Overwrite wait or confirm a new-path edit.
2. Repeat with unequal versions, a directory move, a remount, and a classic save before the new snapshot; the final text is saved once or remains visibly held with a reason based on the new path's evidence.
3. A concurrent edit on the destination remains visible and cannot be overwritten by a token from the old path; a mutation that keeps comparing only the two numeric versions fails.
4. Added on 2026-12-05: an edit confirmed within the flush delay before a move is at the new path after it, for a file, a directory and a drawing; a dirty or conflicted source refuses with its path named and stays live; a copy flushes its sources and closes nothing.
5. Added on 2026-12-05: a move, transfer, create, draft promotion, upload or open onto a path whose session lingers dirty or conflicted refuses; onto one that lingers removed it evicts that session, and the new content opens with a fresh session and none of the old text.
6. Added on 2026-12-05: when a classic write admitted at a source, or under a moved directory, is paused before its rename and a move arrives, the write finishes first; if it was applied the destination holds its text afterwards, and in no case is the source recreated. Requests sent before the move that arrive after it are tested with [a classic save whose answer was lost can land after the page's later requests](../v0.138.0/a-classic-save-whose-answer-was-lost-can-land-after-the-pages-later-requests.md).

## Amended on 2026-12-07: a move is one durable transaction

**What v0.138.0 closes of it.** The original comparison: in the text-safety candidate at `75d8cc3458c00964f9228328643d5e808d55b766` a rename releases the tab's session and keeps the tab's version with the id of the server object that issued it (`web/packages/workspace-app/src/state/tabs.svelte.ts:rekeyTabsForRename`), and the page treats two different ids as two objects, comparing, waiting on and resuming nothing across them (`web/packages/workspace-app/src/state/docSync.svelte.ts:versionLineage`), so an equal number at the new path is not taken for the old path's history. A save's accepted answer for a path the tab left installs nothing on the tab.

**What it closes in v0.139.0.** v0.138.0 ships a move within the flush delay that leaves the last confirmed edit at the old path, kept as a recovered draft and not in the moved file (`crates/chan-server/src/routes/files.rs:known_defect_a_move_within_the_flush_delay_leaves_a_confirmed_edit_at_the_old_path`, ignored): a move renames on disk without consulting the session registries (`api_move`). It answers the parity case of a move or a rename while editing: the tabs reconnect at the new path, nothing asked.

**Contract.** A move of a file or a directory runs under the tenant's tree lock held exclusively, as one durable transaction:

1. It refuses unless the destination is absent, and sweeps a lineage a deleted file left at the destination's name.
2. It writes and syncs an intent record: the source, the destination, and the source's file identity read before the rename.
3. It ends each session under the source: under its `io_lock` and state lock the session is closed, and its attachments are sent `moved` with the new path and closed. Nothing is flushed, since every acknowledged change is in its journal.
4. It renames the file or directory without replacing, by the no-replace chain of the file-safety item.
5. It renames the lineage and record entries, or their subtrees, to the new name, and rewrites the path each record names.
6. It loads a session for each moved document that holds text past its file, so the flusher writes it under the new name.
7. It marks the intent done and keeps it 7 days.

At start, before any record loads, each open intent is finished or dropped: destination present with the recorded identity and source absent, steps 5 to 7 run again, each idempotent; source still present, nothing moved and the intent is dropped; anything else, the records stay where they are and a record whose file is gone keeps its text as a draft. An attach that names a lineage its path no longer holds is looked up in the kept intents and answered `moved`, so a tab that was offline at the move follows it. A session ends and is rebuilt and never changes path, so the flusher needs no rule for a path that moves under it.

**Boundaries.** Server and page. It needs the file-safety item above, the tree lock of [a link rewrite or an MCP write goes around a live session and a conflict answer drops the other side](a-link-rewrite-or-an-mcp-write-goes-around-a-live-session-and-a-conflict-answer-drops-the-other-side.md), the journal of [a live push is acknowledged before its text is durable](a-live-push-is-acknowledged-before-its-text-is-durable.md) and the lineage of [a document's version and id end with its server object](a-documents-version-and-id-end-with-its-server-object.md). `moved` is sent only to an attachment that named a client; a page of v0.138.0 has its socket closed at a move, dials the old path again and takes its missing-file flow. A directory move holds every write in the workspace while it runs.

**Acceptance.**

1. The ignored move test runs and passes: an edit confirmed within the flush delay before a move is in the moved file, for a file, a directory and a drawing.
2. A kill at every step of a move, of a file and of a directory, leaves every confirmed edit at the destination or, with the source in place, at the source, and the next start finishes or drops the intent.
3. A move during typing reconnects the tab at the new path with nothing asked; a tab offline at the move follows it on its next attach.
4. A file another program puts at the destination before the rename is never replaced; the move refuses.
5. A v0.138.0 page across a move keeps its text and takes its missing-file flow.
6. Each rule has a test shown red with the rule removed.
