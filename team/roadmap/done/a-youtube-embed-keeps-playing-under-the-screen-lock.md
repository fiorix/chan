# A YouTube embed keeps playing under the screen lock

Status: shipped in v0.136.0: at the lock the app posts the player's pause to every YouTube embed frame, with no sandbox change, merged at `853a138b8` with its follow-ups (the Built section); read red at the base and green at the tip in a guest's Chrome on a real player, WKWebView on the owner's Mac recorded unread at the release (D342) and WebKitGTK unread; closed at [v0.136.0](../../release/release-v0.136.0.md). Record before the close: accepted by the owner on 2026-11-21 as a row of its own ("yes", `dev/v0133/decisions.md`), for v0.134.0. Not started. Moved to v0.135.0 by the owner on 2026-11-23 ("all other roadmap items will move to next version"). Moved to v0.136.0 at the v0.135.0 GA on 2026-11-27, not built in v0.135.0. Built in v0.136.0 on 2026-11-28 (the last section): at the lock the app posts the player's pause to every YouTube embed frame, with no sandbox change; read red at the base and green at the tip in a guest's Chrome on a real player, WebKitGTK and WKWebView unread.

Record: the screen lock row pauses every `<video>` and `<audio>` in the page when the lock comes up, by the owner's ruling ("yes media should pause with no auto-resume"). A cross-origin frame is out of the page's reach, so a YouTube embed left playing keeps its sound on a locked screen, though the lock paints over it. Found while that row was built, and left out of it because it changes every embed URL and needs a networked guest to prove.

## What is there now

Read at `v0133/int` `add52591c`; not run.

- A markdown YouTube embed is a sandboxed iframe whose src is `https://www.youtube-nocookie.com/embed/<id>` (`web/packages/workspace-app/src/api/embed.ts:139`), with no player API enabled.
- The lock's media rule is `web/packages/workspace-app/src/state/lockMedia.svelte.ts`. Its header names a cross-origin embed as out of reach.

## Desired contract

1. When the screen lock comes up, a playing YouTube embed pauses and keeps its position.
2. It stays paused after the lock lifts. Nothing resumes it.
3. An embed that starts or is opened while the lock is up does not play.
4. An embed with no lock involved behaves as it does today.

The candidate is YouTube's IFrame Player API: `enablejsapi=1` on the embed URL and a `pauseVideo` command posted to the frame at the lock, with the exact embed origin as the target. Check that it works under the frame's sandbox and the desktop CSP before relying on it.

## Boundaries

- YouTube embeds only. Map embeds have no sound.
- Extension frames are not here: pausing them needs a message contract of their own.
- The screen lock's own UI, PIN and timers are not touched.

## Acceptance

1. A unit test for the embed URL and for the command posted at the lock, each killed by a named mutation.
2. An end-to-end reading in a networked guest with a real embed: playing at lock time, paused under the lock, still paused at its position after unlock, and an embed opened under the lock does not play. Red at the base.
3. The same reading in chan-desktop on the owner's Mac, since WKWebView is where the embed's frame policy differs.

## Decided, 2026-11-27: the sandbox may be loosened for the player API

The session that prepared the v0.136.0 round asked the owner whether loosening the embed's sandbox is acceptable if YouTube's player API cannot work under it; he answered on 2026-11-27: "ytlock: sure". Read as: the YouTube embed's frame may get the sandbox tokens the player API needs, and nothing wider; the build records exactly which tokens it adds and why each is needed, and the map embed and extension frames keep theirs. The probe under the present sandbox and the desktop CSP still comes first, since a pause that works with no change is the smaller fix. A change to the desktop CSP was not asked and stays the owner's.

## Built, 2026-11-28

Built on `v0136/u8-embed-lock` (`c0ccac3fb..6b10c23cd`). Over it, `v0136/u8-unify` (`6b10c23cd..00d7e5590`) carries the raw-frame line first written on `v0136/u8-rawframe` and one origin constant, and `v0136/u8-check` (`6b10c23cd..fb9b26045`) carries browser check 355. The two meet on `v0136/u8-all` (`c0ccac3fb..f75577e3a`), merged into `v0136/int` as `853a138b8`. Its review's follow-up on `v0136/u8-2` (`853a138b8..7cc340575`) merged as `b6d2f6ebd`. `detectEmbed` writes a YouTube embed's src as `https://www.youtube-nocookie.com/embed/<id>?enablejsapi=1`. The sanitizer hook in `api/markdown.ts` appends `enablejsapi=1` to an author's raw YouTube iframe on that host and keeps the author's other parameters and an `enablejsapi` value of their own. When the screen lock comes up, `state/lockMedia.svelte.ts` posts `{"event":"command","func":"pauseVideo","args":[]}` to every iframe in the document whose src origin is the embed origin, with that origin as the target, never `*`. A capture `load` listener posts the same command at each load of such a frame while the lock is up, so a frame that arrives or reloads under the lock does not start. Nothing is posted when the lock lifts. A printed document's or deck's embed stand-in shows the embed's address without the parameter, and Copy as HTML carries it. A probe on a real player in a guest's Chrome 156, under the present sandbox, found that the pause works with no handshake, no `origin` parameter and no sandbox change. So the owner's word on loosening the sandbox (the section above) was not used: the embed's `SANDBOX` in `api/embed.ts` is unchanged.

- Acceptance 1: unit tests in `api/embed.test.ts`, `state/lockMedia.test.ts`, `api/markdown.test.ts` and `editor/exportEmbedStandIn.test.ts`. The cases for each new behaviour read red at the base. The cases that pin what must not change (an existing parameter, the map, an unparsable src, the printed address) are green there by construction. Each guard dies to a named mutant: the parameter dropped, `stopVideo` for `pauseVideo`, the target widened to `*`, every frame messaged, a post when the lock lifts, the load listener in the bubble phase or left after teardown, the origin test loosened, the hook folded onto the builder's rule, and the printed text cleaned while the link keeps the raw src. One mutant that replaces a type test with a cast is equivalent. A load path that pauses each frame only once survived the first review. It is now pinned by a case that dispatches two loads per frame under the lock and expects one pause per load.
- Acceptance 2: browser check 355 through `networked-guest.sh` in a guest's Chrome (156.0.8078.80), on a real embed of the player API's example video. With the check planted over the base `c0ccac3fb`, the src, lock, unlock and raw legs failed: under the lock the clock gained 7.04 s over 7037 ms, and the author's autoplay frame ran from 0.00 to 3.19 s. At the build without the sanitizer line (`6b10c23cd`) the raw leg alone failed. At `f75577e3a` all nine legs passed: src, play, control, lock, unlock, autoplay, image, raw and map. The video paused 0 ms after the cover at 8.11 s and held there for 7032 ms. It was still paused after the PIN, an image-link video and the raw autoplay frame shown under the lock never started, and the map's src carried no parameter. The no-lock control and the autoplay control held at every build. Run again at `853a138b8` and `7cc340575`, all nine legs passed at both. Before the follow-up, the check's own cleanup sent the open page its fixture folder's removal ahead of the result in all four runs of the check. That stopped at `7cc340575`.
- Acceptance 3: lines 2a (build A, `v0136/int` at `c0ccac3fb`, the red) and 2b (build B, `v0136/u8-all` at `f75577e3a`, the green) of the owner's Mac walk (`owner-mac-checks-1.md`) read the same in chan-desktop's WKWebView. They have not been run.

Not read: WKWebView on the owner's Mac and WebKitGTK, and so the desktop CSP's effect on the frame. End to end, a frame another renderer built (a survey or the preview) playing at the lock rests on the unit tests and the same frame selection. No browser reads a reload under the lock. YouTube's player accepts the pause without the `id` and `channel` fields its own widget sends; whether it keeps doing so is read only when check 355 runs with network. The editor widget writing the parameter a second time is not pinned; Copy as HTML is, through both its builders (merged as `1cd7242e5` and `df0d8712c`). Known limits of the rule: an author's `enablejsapi=0`, or the bare parameter, is kept, so that frame does not pause. A raw frame with its own `sandbox` and no `allow-same-origin` has an opaque origin, so the pause is dropped; closing that needs a sandbox change, which is the owner's. Outside this row and not changed: an Excalidraw board's embed on `www.youtube.com` is sent nothing.
