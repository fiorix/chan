# A link rewrite or an MCP write goes around a live session, and a conflict answer drops the other side

Status: accepted for v0.139.0 on 2026-12-06 with the harmonised editing design, which the owner set as the plan that day ("let's carry on from this session and start building what fable has suggested"); not started. Three steps, each reviewed on its own: the path gate on the files routes, the MCP writer with the link rewrite and the conflict answer, and the read-only view. It follows the base rule of [a lost answer to a live push is settled by inference](a-lost-answer-to-a-live-push-is-settled-by-inference.md). Moved to v0.140.0 by the owner on 2026-12-09, after the v0.138.0 GA, its state unchanged ("everything else moves to v0.140").

## What is there now

In the v0.138.0 text-safety candidate, a rename's link rewrite reads each linking file from the disk and writes it back with the core's compare-and-swap, around any live session of that file (`crates/chan-workspace/src/workspace.rs:Workspace::rename_with_link_rewrite_with_limit`), and the in-process MCP `write_file` writes through the workspace facade (`crates/chan-llm/src/mcp.rs:Server::write_file`, `crates/chan-llm/src/tools.rs:exec_write_file`). A live session meets either as an outside edit and merges it back, and over unflushed text in the same place it becomes a conflict. That conflict's answer through the resolve route takes one side and drops the other: a reload lets the session's unflushed text go (`crates/chan-server/src/doc_sessions/mod.rs:DocSession::reload_from_disk`), and keeping chan's text writes it over the file's outside edit and fans a snapshot to every attachment (`DocSession::overwrite_conflict`), which a replica would read as a reset. The candidate takes a side only over what the person was shown, refusing a resolution that names another version, object or disk side with `stale_resolution`, so the side dropped is one the person saw; it is dropped all the same. Each route is taught the per-path rules on its own, and every route holds the mutating facade. v0.138.0 ships the dropped side and the writers around the session as known defects.

It answers the parity case of a file edited outside chan: merged by hunks as today, asking only where the outside edit and unflushed text changed the same place, and keeping the other side.

## Desired contract

Every change to a workspace path's bytes or name goes through one gate in the server, and no answer destroys a side.

- **One gate per path.** A change to the bytes or the name of a workspace path goes through one function family of the session registry: it takes the path's lock on the runtime before any blocking-pool thread, loads the session where the path has one or a lineage, applies the change as a log entry or a lifecycle step, and persists it. A move or another subtree operation holds the tenant's tree lock exclusively; every other gate operation, every attach's load and every flush holds it shared; one that cannot take it within a bound answers busy and changes nothing. The files routes' write, replacing upload and delete of document paths go through it.
- **Writers in the server are authors.** The in-process MCP bridge hands the tools a reader that serves the head text and names its lineage, and a writer that hands that lineage back and goes through the gate as the `$mcp` author. The link rewrite is split: the core plans the mapping and the files to rewrite, and the gate applies each rewrite to that file's head text under its lock as a `$links` entry. Without a server (the standalone MCP binary, the CLI) the tools read and write the facade and are an outside author.
- **No side is dropped.** Where an outside edit and unflushed text changed the same place, the question is answered on the server: the side not chosen is first written as a draft, the chosen side reaches every replica as a logged change, and no snapshot is fanned. A replica's unconfirmed edits belong to neither side and map over that change as over any other.
- **The gate is enforced.** Routes hold a read-only view of the workspace, the mutating facade is reachable only in the gate's module, and a test walks the route-authority table (`route_authority.rs`) and fails on a mutating route that does not reach the gate.

## Implementation boundaries

- Server, with the core's link-rewrite split. No permit crosses crates: `chan-workspace` stays the synchronous bottom crate, and `chan-llm` and the CLI keep writing through it with no server, as outside authors.
- The tree lock is what [a renamed file's editor compares versions of two different documents](a-renamed-files-editor-compares-versions-of-two-different-documents.md) holds for a move.
- A stated cost kept from today: an outside program that saves an old copy of a file replaces chan's newer text in that file, now as a visible change by the disk author.

## Acceptance

1. The route test fails on a mutating route that does not reach the gate, and the crate builds with no route holding the mutating facade.
2. A classic write during a flush is ordered by the gate; no blocking-pool thread waits for a path's lock with one worker.
3. A link rewrite and an MCP write over unflushed text are logged changes that every page receives, not outside edits.
4. Each answer of an outside-edit conflict leaves the other side in a draft, and fans no snapshot.
5. Each rule has a test shown red with the rule removed.
