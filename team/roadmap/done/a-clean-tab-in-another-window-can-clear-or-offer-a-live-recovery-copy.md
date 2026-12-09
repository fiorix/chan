# A clean tab in another window can clear or offer a live recovery copy

Status: shipped in v0.138.0: a clean tab in another window neither clears nor offers a live window's recovery copy (`cab857064`, with browser check 360 at `5545e89e9`, landed on `main` at `f139c70de`); read by browser check 360 in its secure and plain-http legs in a guest's Chrome, two Fable reviews and three full gates, with CI green on `main`; WebKitGTK and the phones not read; closed at [v0.138.0](../../release/release-v0.138.0.md). Record before the close: accepted for v0.138.0 by the owner on 2026-12-02; landed on `main` from branch `v0138/docs-recovery`, reviewed, with its browser check `scripts/e2e/browser-smoke/checks/360-recovery-copy-liveness.mjs`. On an origin without Web Locks (plain http at a LAN or tailnet address) the copy of a window that may still be open is offered under wording that says so; the item's second acceptance line holds there only for the clearing half.

## What is there now

At `5ed478da13c794f2b062025e2e953a272cce823a`, one localStorage recovery entry is keyed by workspace and path, with the writing page load's `sessionId` but no cross-window live owner (`web/packages/workspace-app/src/state/editorBuffer.ts:EditorBuffer:74-88`, `writeEditorBuffer:204-217`). Within one page, dirty or held mounts register by path; a clean sibling cancels only its own pending write and cannot clear the entry while another local owner remains. When a writer becomes clean, closes, or changes path, the newest remaining owner's text is queued under that owner (`web/packages/workspace-app/src/state/editorBuffer.ts:setBufferOwnerContent:107-126`, `cancelPendingBufferWrite:153-163`, `web/packages/workspace-app/src/components/FileEditorTab.svelte:recovery effects:379-416`; tests: `web/packages/workspace-app/src/components/FileEditorTab.test.ts:2982-3175`). A clean tab in another window sees no owner in its own page; it can still clear the shared entry by path unless it is offering that entry, including an entry written after its offer check (`web/packages/workspace-app/src/components/FileEditorTab.svelte:recovery effects:359-377`, `:390-415`).

The restore test treats any different page-load ID and text different from disk as an earlier load, without asking whether that load is still open (`web/packages/workspace-app/src/state/editorBuffer.ts:divergentBufferOrNull:356-370`). A clean tab in another live window can offer the first window's current unsaved text as crash recovery; Restore can then inject that live text into the second editor (`web/packages/workspace-app/src/components/FileEditorTab.svelte:restoreFromBuffer:418-453`). The seven-day age limit and total size cap govern retention, not liveness (`web/packages/workspace-app/src/state/editorBuffer.ts:MAX_BUFFER_AGE_MS:53`, `MAX_BUFFER_BYTES:57`).

## Desired contract

A clean tab clears only an entry written by its own page load or one whose content already equals the saved text. A recovery offer from another load is shown as abandoned work only after a cross-window liveness check establishes that the writer is gone. A live writer's text is never labeled as an earlier page load merely because the viewer has a different `sessionId`.

## Implementation boundaries

- Add a per-load liveness signal for windows sharing the origin and workspace, using Web Locks where available in secure contexts. Define how an unexpected crash releases ownership and how a newly opened window reads the entry after release.
- Define an explicit conservative behavior when Web Locks are unavailable, including insecure contexts; do not silently turn an unknown live entry into a proven crash recovery offer.
- Preserve ordinary save, explicit discard and restore of the tab's own entry, the age and size bounds, and the separate same-page dirty-tab accounting. Two simultaneously dirty tabs of one path still share one entry unless separately addressed.

## Acceptance

1. Two windows open the same path; one has dirty or held text and the other is clean, saves, receives a peer update, closes, or swaps tabs: the clean window does not clear the live entry. Once saved text equals the entry, either window may clear it.
2. While the writer window lives, the second window does not offer its text as an earlier load or replay it on Restore. After a crash or confirmed disappearance, the stored divergent text is offered and can be restored.
3. Tests cover lock handoff, simultaneous windows, a writer that disappears between checks, and an origin without Web Locks; no test relies on time alone as proof of death.
