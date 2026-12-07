# A draft promotion or an upload can replace a file that appeared after its check

Status: accepted for v0.139.0 on 2026-12-06 with the harmonised editing design, which the owner set as the plan that day ("let's carry on from this session and start building what fable has suggested"); first among its server items. Part built: the no-replace renames and the route inventory it needs were built and reviewed on the unmerged branch `v0138/docs-ren` and are salvaged from there, without that branch's session half. [A renamed file's editor compares versions of two different documents](a-renamed-files-editor-compares-versions-of-two-different-documents.md) follows it.

## What is there now

At `75d8cc3458c00964f9228328643d5e808d55b766`, the v0.138.0 text-safety candidate, a workspace draft promotion checks that its target is absent and then renames over whatever is there. A single-file draft checks (`crates/chan-workspace/src/drafts.rs:promote_single_file:561-578`, `ensure_absent:987-992`) and installs through `copy_file_atomic:925-950`, whose `fs::rename` at line 942 replaces an existing file; a directory draft checks at line 619 and renames its staged copy at line 631 (`copy_draft_to_new_dir:614-646`). A file another program puts at the target in between is overwritten. An upload that replaces a text file takes no path lock (`crates/chan-server/src/routes/files.rs:api_upload_file:4158-4195`): on the files route only the classic write and the conditional delete take the path's lock (`write_streamed_text:3118-3250`, `delete_if_empty:8337-8393`), so an upload is not ordered with a classic write or a first attach of the same path.

The core already has a rename the operating system refuses over an existing destination (`crates/chan-workspace/src/no_replace.rs:rename:49-58`), which the standalone window's draft store publishes through (`crates/chan-workspace/src/draft_store.rs:DraftStore::publish:316-351`). On a filesystem without the native call its fallback checks and then renames under a process-wide lock (`crates/chan-workspace/src/no_replace.rs:fallback:219-234`), which a writer outside chan does not take, so there the check-then-replace remains.

v0.138.0 ships this as a known defect. No parity case names it; it is the file safety every later move and create stands on.

## Desired contract

No create, promotion or upload replaces a file it did not judge.

- **Publish without replacing.** A create and a draft promotion, of a file or of a directory, publish by a rename that never replaces: the native no-replace rename; where the filesystem lacks it, a hard link and an unlink; where links are refused, an exclusive create written in place. Never a check followed by a replacing rename.
- **A taken name is a conflict.** A publish that finds the name taken answers the write conflict naming the path, removes what it staged and keeps the draft.
- **An upload is ordered with the path's other writers.** An upload that replaces a text file awaits the path's lock, as a classic write does, and replaces only the file it judged: the file at the path must still be the one whose identity it read.
- **Every creating route is listed.** One inventory names each route that creates content at a workspace path, and each goes through the rules above.

## Implementation boundaries

- The core and the server; no page change beyond showing the conflict a publish answers.
- Salvaged from `v0138/docs-ren`: its no-replace fallback chain and its route inventory, read again at the tip of the branch it lands on. Its session half (flushing and carrying sessions across a move) is not salvaged; the move is [a renamed file's editor compares versions of two different documents](a-renamed-files-editor-compares-versions-of-two-different-documents.md).
- The path's lock is taken on the runtime before any blocking-pool thread, as the classic write takes it.
- Windows keeps `MoveFileExW` without replacement; a target with no native call takes the fallback chain.

## Acceptance

1. A file another writer creates at the target between a promotion's check and its publish is never replaced, for a single-file and a directory draft: the promotion answers the conflict and the draft stays.
2. The same holds for a create and for an upload that replaces a text file.
3. On a filesystem without the native call, the link-and-unlink arm and the exclusive-create arm each refuse a taken name.
4. An upload waits behind a classic write that holds the path, and refuses when the file at the path is no longer the one it judged.
5. Each rule has a test shown red with the rule removed.
