# A board's push applied after the Source write can replace its text or bring back an element it deleted

Status: accepted for v0.139.0 by the owner on 2026-12-08 ("the drawing case can go to v0.139"), from the closing review of the v0.138.0 text-safety candidate; not started. v0.138.0 ships the case: it joins the owner's waiver of the same day, an acknowledged push lost by a crash within one record tick ([a live push is acknowledged before its text is durable](a-live-push-is-acknowledged-before-its-text-is-durable.md)), as the second case he named for that release. Moved to v0.140.0 by the owner on 2026-12-09, after the v0.138.0 GA, its state unchanged ("everything else moves to v0.140").

## What is there now

At `5e205e091`, the v0.138.0 candidate, a drawing's board that leaves for Source with its last push on the wire lets the tab go at once and keeps that push's socket for up to 4 s for its answer, with the tab's save held (`web/packages/workspace-app/src/state/sceneSync.svelte.ts:SCENE_RELEASE_ANSWER_MS`, `SceneSession::awaitAnswerAfterRelease`). With no answer within that bound the wait ends with the push in doubt (`SceneSession::endAnswerWait`). Where the tab is back on its board with text typed in Source, that end lifts the hold and asks for the text's write through the files route, naming the version the tab holds, before any session takes the tab (`writeSourceText`, `sceneBoardBack`, `acquireSceneSession`): a push that landed first moved the version, so the server meets the write as the write conflict and the person is asked.

The server takes a write that names its current version as a whole-scene replace: each element the body changes is adopted at `max(stored + 1, incoming)` with a fresh nonce, and each live element the body omits becomes a tombstone (`crates/chan-server/src/scene_sessions/scene.rs:Scene::apply_parsed_replace_with_limit`). A live push is merged by Excalidraw's per-element rule, under which a stored element survives an incoming one only where its version is higher, or the versions tie and its nonce is lower (`stored_wins`, applied by `Scene::apply_push_with_limit`).

## The case

The closing review's finding S1, shown by its probe R2 on the real server's session and files route:

1. A board change's push is on the wire as the person switches to Source.
2. In Source the person retypes or deletes an element that push carries.
3. The push has no answer within the 4 s bound.
4. The person goes back to the board, and the write of the Source text goes 0.8 s later, naming the version the tab holds.
5. The server applies the push after that write: the push's socket frame is held 4.8 s or more and delivered behind the later HTTP request.

The write is accepted, since the server is still at the version it names, and it stamps each element it changed past the stored copy. The late push carries the element at the version the write stamped, so the nonce comparison decides which copy stays. An element the push adds and the text deleted comes back: the server never held it, so the write's omission made no tombstone. Nothing is refused or asked, and the tab reads saved.

In probe R2 the write got 200 (`label@3 "typed label", x@1`). With the board's nonce low, the push then left `label@3 "board label", stroke@1, x@1`: the typed label replaced and the deleted stroke back. With it high, it left `label@3 "typed label", stroke@1, x@1`: the label kept and the stroke still back. No arm was refused. The probe applied the push by hand after the write; step 5 on a real link, and how long one can hold a socket frame behind a later HTTP request, are not measured. No test pins the case.

## Desired contract

A push the server applies after a whole-scene write that the page sent later never replaces an element that write changed, and never brings back an element that write deleted, with nothing said: the written copy stands, or the person is asked.

## Implementation boundaries

- The review's candidate: the replace stamps a changed element at `max(stored, incoming) + 1` instead of `max(stored + 1, incoming)`, so a written copy outranks a push of the same version. It covers a retyped element and not a deleted one, since an element the push adds after the write was never in the scene the write replaced and no tombstone answers it. It changes the merge rule every whole-scene write goes through (a classic write, a Source save, a disk merge), so it wants its own review.
- The deleted element needs a rule of its own, which this item does not settle.
- The parked [drawings item](a-drawings-version-does-not-identify-which-session-issued-it.md) replaces the Source save's whole-scene write with a push of the elements its text changed, a deletion as a tombstone. Which of the two takes this case is settled when either is taken up.

## Acceptance

1. Probe R2's schedule as a test on the real server's session and files route: after a Source write naming the current version, a late push that carries a retyped element at the version the write stamped leaves the written copy, in both nonce orders.
2. The same schedule with an element the write deleted and the late push adds: the element does not come back unasked.
3. Each rule has a test shown red with the rule removed, and the merge-rule change has its own review.
