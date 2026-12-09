# A document's version and id end with its server object

Status: accepted for v0.139.0 on 2026-12-06 with the harmonised editing design, which the owner set as the plan that day ("let's carry on from this session and start building what fable has suggested"); not started. It follows [a live push is acknowledged before its text is durable](a-live-push-is-acknowledged-before-its-text-is-durable.md). Moved to v0.140.0 by the owner on 2026-12-09, after the v0.138.0 GA, its state unchanged ("everything else moves to v0.140").

## What is there now

In the v0.138.0 text-safety candidate, a document's version counts the updates of one in-memory session object, and the object's id is minted when it is built and never stored (`crates/chan-server/src/doc_sessions/mod.rs:mint_epoch`). A clean session is dropped 30 s after its last detach (`DOC_DETACH_GRACE`), and a restart builds every session again from the file or a recovery record with an empty log, so a reap, a restart, a crash and an upgrade each give the path another object. The log a resume reads holds 512 updates or 256 KiB (`DOC_LOG_MAX_UPDATES`, `DOC_LOG_MAX_BYTES`) and lives only in memory. A page that meets another object takes a snapshot (`DocRegistry::register_attach`), and where it held unsent edits or a push in doubt it asks which text to keep ([a document version does not identify which server incarnation issued it](../done/a-document-version-does-not-identify-which-server-incarnation-issued-it.md)).

It answers these parity cases: the server restarts or crashes, where every tab takes a snapshot and unsent edits ask, and should resume; the devserver is upgraded and the page reloads, where the tab should resume from its claimed recovery copy (with [two unsaved tabs of one file share one recovery copy, and a failed copy says so only on the console](two-unsaved-tabs-of-one-file-share-one-recovery-copy-and-a-failed-copy-says-so-only-on-the-console.md)); and typing offline then reconnecting, which should resume.

## Desired contract

A document's id and version belong to the file and outlive the session object, the socket and the process.

- **The lineage record.** One per document, in the workspace's editor-session store under `lineage/`, keyed by path and outside the `v1/` tree, so a clean lineage blocks no reset and no forget. It holds the id (128 random bits, minted once and kept while the record is), the version, the checkpoint (the version the file holds and the file's time, size and content hash) and the receipts of [a lost answer to a live push is settled by inference](a-lost-answer-to-a-live-push-is-settled-by-inference.md). It holds no text and no path, is about 1 KiB, and is rewritten at each checkpoint. Beside it a tail file holds the log's last entries, each with its client id and sequence number; a checkpoint appends to it and trims it, and its writes are not synced, since a lost tail costs a reset and nothing else. The id is minted with the first session and written with the first logged change, so opening a file writes nothing. The `epoch` field on the wire carries this id.
- **A session is a cache.** A reap drops the object and nothing else. An attach with no session builds one: the text is the file or its record with the journal's entries past it replayed before anything is compared with the disk, and the tail and receipts are the lineage's plus the journal's, so a crash resumes as a stop does. A file changed while no session held it (its hash is not the checkpoint's and no journal accounts for it) advances the version by one under `$disk`, and the tail restarts there. A path with no lineage gets a new id at version 0 over the file. A request that names this lineage with a version above its head proves the store lost history: the document takes a new id before the answer, so no number of the old lineage is reused, and the answer says `lost`.
- **A snapshot says why.** A resume that names the lineage and a version inside the tail is answered with the entries since; any other is a snapshot that names its reason: `gap` for the same id beyond the tail, `lineage` for another id, `first` when the page named none, `lost` as above.
- **The server says it keeps lineages.** `hello` carries `caps: ["lineage"]`, and `GET /api/fs` names the lineage whenever the path has one, not only while a session is loaded.
- **Bounds.** Per lineage, a tail of the in-memory log's size; receipts kept at least 7 days after their client was last seen, at most 1,024, oldest first. Per workspace, 128 MiB of tails and 10,000 lineages, the oldest attach evicted first and never a lineage with a journal. A lineage whose file is gone is swept at open and before a move lands on its name. Every eviction is logged with its count. A reset or a forget wipes `lineage/` with the store.

## Implementation boundaries

- Server. It lands after the journal of [a live push is acknowledged before its text is durable](a-live-push-is-acknowledged-before-its-text-is-durable.md): an id may outlive its object only once every acknowledged version is a journaled one.
- The records in `v1/` are read as v0.138.0 writes them. A document with no lineage record takes a new id, so the first start after an upgrade from v0.138.0 is, for the pages still open, what a v0.138.0 restart is; later ones resume.
- A page of v0.138.0 names the id it holds, which no longer changes at a reap or a restart, so it resumes from the tail; it reads no reason on a snapshot and judges one as it does today.
- Every new frame field and query field is optional in both directions.

## Acceptance

1. A restart, a crash, a reap and an upgrade, each with a page that holds a version inside the tail, resume with the entries since and nothing asked.
2. A file changed while no session held it gives a `gap` snapshot at the version after the checkpoint.
3. A lost lineage record gives a `lineage` snapshot; a version above the head gives a new id and `lost`.
4. Opening a file and reading it write nothing; a clean lineage blocks neither a reset nor a forget.
5. Each bound evicts oldest first, logs its count, and never evicts a lineage that holds a journal.
6. Each rule has a test shown red with the rule removed.
