# A renamed file's editor compares versions of two different documents

Status: accepted for v0.138.0 by the owner on 2026-12-02; not started.

## What is there now

At `5ed478da13c794f2b062025e2e953a272cce823a`, a file or directory rename releases the old document session and changes the tab path in place while preserving the editor buffer and save metadata (`web/packages/workspace-app/src/state/tabs.svelte.ts:rekeyTabsForRename:9559-9586`). A new document session is acquired under the new path, but the tab's last authority version can still name the old path until a new answer replaces it (`web/packages/workspace-app/src/state/docSync.svelte.ts:acquireDocSession:1890-1909`, `DocSession::onSnapshot:1410-1454`, `:1525-1547`). A classic save passes the tab's authority version to the new path's HTTP write, where the live session checks it against that path's version (`web/packages/workspace-app/src/state/tabs.svelte.ts:performSaveOnce:6864-6896`, `crates/chan-server/src/doc_sessions/mod.rs:DocSession::apply_http_replace:889-926`). The document settlement work changed snapshot judgment but did not bind this inherited token to the old path or clear it on rename (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::onSnapshot:1440-1453`, `web/packages/workspace-app/src/state/tabs.svelte.ts:rekeyTabsForRename:9569-9585`).

Version zero is common for both old and new paths. Equal numbers can therefore be mistaken for comparable history even though the old path's unresolved operation cannot land in the new path's authority. The resulting hold or save refusal can ask for a choice without evidence of a conflict in the renamed document.

## Desired contract

A version and any pending operation lineage belong to a document identity, not just a tab. Rename transfers that identity only when the server explicitly proves continuity; otherwise the new path starts with a fresh authority reading and the old path's version cannot settle, block, or authorize a save against it. The user's dirty text remains in the editor and recovery copy throughout the rekey.

## Implementation boundaries

- Handle single-file and directory renames, the immediate old-session release, new-path acquisition, and any classic save before the new snapshot arrives.
- Keep the moved file's valid disk mtime precondition where the server preserves it, but clear or rebind the document authority token and unresolved-operation guard by proven identity rather than by equal numeric version.
- Preserve local edits and give a real conflict choice only when the new path's own text or token provides evidence for one; do not silence a genuine peer edit at the destination.

## Acceptance

1. Start an unanswered edit on the old path, rename to a new path whose authority also reports version zero, and reopen: the old push cannot cause an inert Overwrite wait or confirm a new-path edit.
2. Repeat with unequal versions, a directory move, a remount, and a classic save before the new snapshot; the final text is saved once or remains visibly held with a reason based on the new path's evidence.
3. A concurrent edit on the destination remains visible and cannot be overwritten by a token from the old path; a mutation that keeps comparing only the two numeric versions fails.
