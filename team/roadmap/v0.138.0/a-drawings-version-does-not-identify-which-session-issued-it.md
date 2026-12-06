# A drawing's version does not identify which session issued it

Status: accepted for v0.138.0 by the owner on 2026-12-05 (the text-safety rows); not landed.

## What is there now

At `19642ff26aac33482954f0e12e5eb26c2b18ab72`, a scene session counts accepted mutations from zero, a number its own comment calls informational on the wire (`crates/chan-server/src/scene_sessions/mod.rs:SceneState:153-156`, `SceneSession::new:318-358`). Nothing names the session object on its frames (`crates/chan-server/src/routes/scene.rs:ServerFrame:109-208`) or on its HTTP answers (`crates/chan-server/src/routes/files.rs:api_read_file:1582-1594`). The canvas stamps that bare number into the tab from push acknowledgements, snapshots and updates, whether or not a board took the frame in (`web/packages/workspace-app/src/state/sceneSync.svelte.ts:SceneSession::onFrame:1222-1223`, `SceneSession::onSnapshot:1318`, `SceneSession::onUpdate:1374`), and a source-mode save of the drawing sends it as its precondition (`web/packages/workspace-app/src/state/tabs.svelte.ts:performSaveOnce:6891-6917`). A changed replacement must name the current session's version and a disk time equal to the session's disk token; a scene equal to the session's passes without either, and a conflicted session refuses before any check (`crates/chan-server/src/scene_sessions/mod.rs:SceneSession::apply_http_replace:723-755`, `crates/chan-server/src/self_writes.rs:check_write_preconditions:94-126`); neither token names the session object. A save that names version N of an earlier session therefore passes against a new session that has reached N whenever its disk time also matches that session's token, and the replace tombstones every live element missing from its body (`crates/chan-server/src/scene_sessions/scene.rs:Scene::apply_replace_with_limit:423-435`): elements drawn on the new session are deleted.

Reload from disk on a drawing works only in a conflict: `reload_conflict` refuses every other state, and the resolve route then answers 409 (`crates/chan-server/src/scene_sessions/mod.rs:SceneSession::reload_conflict:967-1029`, `crates/chan-server/src/routes/files.rs:api_resolve_session_conflict:1867-1881`). A conflicted scene stops reading the disk, so a later outside write never refreshes the retained disk side that a Reload adopts (`crates/chan-server/src/scene_sessions/mod.rs:reconcile_session_locked:1743-1751`), where a document's conflict follows the live disk and collapses when it converges (`crates/chan-server/src/doc_sessions/mod.rs:reconcile_conflicted_locked:2190-2276`). A scene session fans nothing when it enters a conflict (`crates/chan-server/src/scene_sessions/mod.rs:SceneSession::enter_conflict_locked:848-874`), and the scene wire has no conflict frame (`crates/chan-server/src/routes/scene.rs:ServerFrame:109-208`); a resolution fans only ordinary state frames, an update, `removed` or a snapshot after a Reload and a snapshot after a successful Overwrite (`crates/chan-server/src/scene_sessions/mod.rs:SceneSession::reload_conflict:967-1029`, `SceneSession::overwrite_conflict:1035-1064`). Snapshots carry a `conflicted` flag (`crates/chan-server/src/scene_sessions/mod.rs:snapshot_frame:253-278`), but the canvas uses it only to keep a conflicted session's token from being recorded as the file's, and never turns it into the tab's conflict state (`web/packages/workspace-app/src/state/sceneSync.svelte.ts:SceneSession::onSnapshot:1345-1347`).

## Desired contract

Each scene session has an opaque object identity distinct from its version, as a document session has once [a document version does not identify which server incarnation issued it](a-document-version-does-not-identify-which-server-incarnation-issued-it.md) lands.

- **The identity travels.** Only scene snapshot, update and push acknowledgement frames carry it, and every HTTP answer about a drawing carries it; hello, cursor, flush and error frames do not. The canvas stamps the tab's identity and version from scene frames only for content the tab holds, and names them on a classic write.
- **A write names its object.** A drawing's classic write that names another object, or names none while a live session holds the path, is refused with the current tokens, never applied as a replace. An equal scene still answers as an equal body does.
- **Reload works in every state.** Reload from disk adopts the live file in every scene state, clean, dirty, conflicted and removed, its files included, never a retained capture.
- **Conflicts are live.** A conflicted scene refreshes its retained disk side on later outside writes and collapses when the disk converges on the authority or returns to the baseline. Scene sessions fan a conflict frame on entry, refresh and exit, and the canvas mirrors it onto the tab as a document's does.

## Implementation boundaries

- Server and page. Follow the document identity's shape where it fits; drawings keep merging by element version, so there is no incremental resume or push version check, and drawings send no base hash.
- The identity and the conflict frame are optional on the wire both ways for one release: an older page ignores them, and against an older server the page keeps today's behaviour.
- The save-state marks for a drawing's conflict, and its use in the close check, belong to [a tab whose live session fails can be left unsavable](a-tab-whose-live-session-fails-can-be-left-unsavable-or-shown-saved-before-its-text-is-written.md), which builds on this item for drawings.

## Acceptance

1. A source-mode save that names version N of an earlier scene session, against a new session at N, is refused and tombstones nothing.
2. Snapshot, update and push acknowledgement frames and every HTTP answer about a drawing carry the identity, and hello, cursor, flush and error frames do not; the tab names an identity and version only for content it holds.
3. Reload from disk adopts the file in each scene state, an embedded file whose id was reused included.
4. An outside write during a conflict refreshes the retained side; a converging write collapses it; entry, refresh and exit reach every canvas as a conflict frame and mark the tab.
5. Each behaviour has a test shown red with the behaviour removed.
