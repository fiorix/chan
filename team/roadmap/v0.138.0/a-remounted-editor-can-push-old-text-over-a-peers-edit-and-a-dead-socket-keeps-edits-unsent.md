# A remounted editor can push old text over a peer's edit, and a dead socket keeps edits unsent

Status: accepted for v0.138.0 by the owner on 2026-12-05 (the text-safety rows); not landed.

## What is there now

At `19642ff26aac33482954f0e12e5eb26c2b18ab72`, a live document session keeps its collaborative state only in the editor it has bound. When the editor unmounts, the session drops it (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::unbindView:779-799`). An update that arrives while no editor is bound moves the confirmed text and the tab's saved text forward but not the tab's content, since the bound editor is the only writer of remote changes (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::onUpdates:1756-1774`). On the next mount the session installs collab at the confirmed version and re-sends, as local edits, the text diff from the confirmed text to the editor's document (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::tryAttach:922-998`). That document is the tab's older text, so the peer's update is reverted and pushed back as this tab's edit. After a sent batch, a remount maps one text diff over another (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::attachAfterBatch:1115-1125`), and a resync snapshot maps the pending edits over a text diff of the old and new server text (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::onSnapshot:1529-1544`). A diff computed from two texts places an edit by position alone (`web/packages/workspace-app/src/state/docSync.svelte.ts:textChange:250-254`, over `presentableDiff`), so among repeated characters or nearby changes it can double text, bring deleted text back, or put an edit on the wrong copy. The server's own updates for a classic write through the session and for a disk merge or reload are text diffs too, one edit between a trimmed common prefix and suffix (`crates/chan-server/src/doc_sessions/changes.rs:replace_diff:191-196`, `crates/chan-server/src/doc_sessions/mod.rs:DocSession::replace_locked:940-953`), and the page applies them over its pending edits like any other update (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::onUpdates:1763-1774`).

An unanswered push is watched only while a save waits: the quiet window lives in the save's flush waiter (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::flush:599-615`, `DOC_FLUSH_TIMEOUT_MS:136`). A socket that died during a sleep can stay open to the page, and the resume signal only shortens a reconnect already waiting in backoff; it never closes an open socket (`web/packages/workspace-app/src/state/docSync.svelte.ts:DocSession::expediteReconnectAfterWake:460-467`), although the shared detector fires on every return to visible (`web/packages/web-shared/src/wake-gap.ts:createResumeWakeDetector:43-104`). Edits typed after the wake sit on the dead socket until a save times out.

## Desired contract

The page never maps its local edits over server changes it learned only as text, and a dead socket is found without a save.

- **A remount carries the edits exactly.** At unmount the session keeps the editor's unconfirmed change sets with their version, its client id and its undo history, rebuilt on a scratch state and checked against the editor's document. Updates that arrive while no editor is bound apply to that kept state one at a time. The next editor installs exactly that state; a new editor whose document matches neither the kept state nor the document at unmount asks the person. A hold while no editor is bound writes the kept text into the tab with its saved text at the confirmed text from before the update that holds.
- **A resume settles a batch once.** A catch-up is applied one update at a time, so an echo settles its batch before the next update is judged. A batch that may still land is re-sent exactly at its base and lands at most once; a batch the server moved past without its echo is dropped, and collab's mapped queue is sent as new edits.
- **Snapshots are adopted only when nothing can be lost.** A snapshot is adopted when it equals the page's text with no batch that can still land, or when the page has nothing pending. A snapshot from another server object whose last word was dirty, a write error or a conflict, and that differs from the confirmed text, asks. Anything else with pending edits keeps the page's text and asks.
- **Text-computed updates ask.** An update the server computed from text (a classic write through the session, a disk merge or reload) that arrives while anything is unconfirmed holds the tab and asks; with nothing unconfirmed it applies.
- **Hybrid Nav keeps the session's text.** A session that ends, and a cancel, write the session's text and tokens onto the tab the editor showed when that tab still holds the text it had; a live tab replaced during the mode holds and asks instead of pushing.
- **A dead socket is found.** An unanswered push gets the quiet window whether or not a save waits: no frame for the window on a socket that owes one, and the socket is closed and redialed, inside the reconnect grace and with no banner. An open idle socket is redialed after a real gap only: `online`, a `pageshow` from the back-forward cache, a wall-clock jump, or a hidden time of at least the wake gap; an ordinary tab switch does nothing.
- **Drawings** get the quiet window and the wake rule.

## Implementation boundaries

- The page, plus the elapsed wake in `web-shared`.
- It builds on the save states, the mark at a session's end, the list of pushes in doubt and `closed` as proof of a push that did not land, from [a tab whose live session fails can be left unsavable](a-tab-whose-live-session-fails-can-be-left-unsavable-or-shown-saved-before-its-text-is-written.md); which server object answered comes from [a document version does not identify which server incarnation issued it](a-document-version-does-not-identify-which-server-incarnation-issued-it.md).
- Every install of collab goes through its field initializer from a scratch state, never `collab()` beside a field that already holds a value. A unit test pins `@codemirror/collab`'s return shape and the field's lifecycle, so an upgrade that breaks them fails; if one does, collab is vendored with a way to seed its queue.
- The kept client id is used only where the installed queue is not empty; every install with an empty queue takes a fresh one, so a given-up push that lands later reads as another writer's update.
- The text-diff rebase paths are removed, not guarded.

## Acceptance

1. A peer's update between two mounts, with and without pending local edits, ends in collab's exact merge or a question; the old text is never pushed back.
2. Overlapping edits, repeated characters, deletions, a choice open, a mid-load editor and a queued bind each end in an exact merge or a question, across a remount and across a resume, with undo working after a remount.
3. A disk merge or a classic write through the session that arrives with edits pending holds and asks; with none it applies; behind an own echo in the same catch-up it applies after the echo settles.
4. A batch that may still land is re-sent and lands once, whichever copy arrives first.
5. A hold, an update and a session end during Hybrid Nav, then a commit or a cancel, keep the peer's edit and push nothing the person did not type.
6. After a wake with a dead socket an edit is sent without a save; a short tab switch does not redial; the same for drawings.
7. Each behaviour has a test shown red with the behaviour removed.
