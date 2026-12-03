# Release v0.137.0

Shipped from `0.137.0-ga`: the release commit `chore(release): 0.137.0` (`e675e4252`, cut 2026-12-02; `main` fast-forwarded to it and the annotated tag `v0.137.0` pushed at 2026-12-03T01:09Z by the lead on the owner's word, D36) (every version pin moved from 0.136.0 to 0.137.0, the three lockfiles regenerated and both Nix fixed-output hashes harvested again, and these documents folded in: the CHANGELOG section, this record, the release index line, the eleven rows that close moved to `done/`, and the roadmap's completed entry). Its own proofs are under Validation.

The cycle opened at the v0.136.0 GA on 2026-11-29 with thirteen rows: the four large rows the owner had set for v0.137.0 on 2026-11-27 ("let's do 1-11 for v0.136, and then 12-15 to v0.137"), the three v0.136.0 moved at its GA (the FUSE reading, the Windows claim readings, the macOS WireGuard test) and the six the v0.136.0 release found. Two teams built it from 2026-11-30 to 2026-12-02, team A (a lead and five seats: MobileCoreA, MobileWebA, AndroidA, PlatformA, PackagingA) and team B (a lead and its seats), coordinated over a NATS bus. During the round the owner added work from his own use of Chan for iOS (D19: the phone apps lose their connection after sleep and offer no way back), asked for a fix to documents that could double text (D22), for the iOS TLS gap to close (D17), and for Chan for Android to be buildable locally (D1, D4). On 2026-12-02 he moved program resume through OSC 7577 to v0.138.0 before it started (D23, "we are not starting OSC 7577 at all; move it to next version already"), answered the round's open questions with the recommendations (D28), and chose to release straight to GA without his iPhone test, which he runs as the release goes out (D32, D35).

## What shipped

Eleven rows close and move to `team/roadmap/done/`, ten as shipped and the FUSE reading closed apart from its updater arms; each row's status line holds its merges and readings:

- `restartmodes` (B): a terminal no longer keeps an exited program's keyboard protocol across a devserver restart, and a lossy restore no longer draws its ring over the kept screen.
- `csfocus` (B): `cs` creators and openers leave the caller's focus where it was by default.
- `termwrites` (B): the app terminal's write path no longer carries the xterm.js-era scaffolding, and its redial decision lives in one place.
- `wgmacwait` (B): the WireGuard resolution test that failed tagged runs on the macOS runner is bounded by the driver's progress.
- `fusemode` (A): read and closed apart from the updater arms: the AppImage environment row was revived (D5) and its items 3, 5, 6 and 7 read green in FUSE mode, item 8 natively; the updater arms need a published release.
- `clipin`, `iostauri`, `pincopies` (A): the desktop Makefile, the iOS targets and every copy of the tauri-cli pin check the pinned version; the iOS acceptance ran on the owner's Mac.
- `appimgcheck`, `plugpin` (A): the shipped AppImages are built with pinned, checksum-verified tools and checked for their desktop entries.
- `aurkill` (A): the AUR desktop recipe drops the debug split package and builds under 12 GiB (D7).

Built for the work the owner added:

- **The phone apps recover after sleep and network changes (D19).** Chan for Android and iOS share one recovery: on returning to the foreground the app proves that its local listeners are its own before any credential goes through them, repairs a listener another app took, and reconnects the page; the web side narrows wake redials, coalesces bursts, and leaves a disconnected window for Computers, Abandon or Close promptly. Abandon cancels a reconnect that was in flight. The empty-pane animation pauses behind covers and menus, which on phones had kept the UI thread busy enough to delay every tap.
- **The phone apps refuse local folders and terminals (Security line in the CHANGELOG).** Built and kept on the lead's machine until the release, as the owner chose (Q5).
- **Documents no longer double text (D22).** Team B's document round (a redial judges an unanswered edit from the server's answer, the owner's wording, corrected sentences, the reload recovery copy) on team A's push guard, merged with A's web side in one reviewed resolution.
- **iOS checks gateway certificates through the system (D17).**
- **The last-shown-window guard** (B): closing the last pane of the last shown window asks before hidden windows' terminals end.
- **Team B's WireGuard stack**: keepalive (an outage under three minutes survives), the clock catch-up after a sleep, the listener probe and restart, the loopback switch, outcome logging, and the tunnel refresh (landed in the crate; the phones switch to it in v0.138.0, D33).

Found and fixed during the round: the index status that could read "building" after a rebuild (a CI flake on macOS), the Windows second start that restored the first window behind others (the foreground grant, D34), the Abandon race on the phone, a docSync conflict between the two teams' fixes of the same unsaved mark, and team B's layout write that a busy tab deferred past a discard.

Moved to `team/roadmap/v0.138.0/`: program resume through OSC 7577 (D23, not started), the Windows claim's remaining readings (D34, read in part), and the rows this round found (both teams' lists in the roadmap's v0.138.0 section).

## Merge and review

Every A unit landed as its own `--no-ff` merges into `v0137/a-int`, gated at its tip and, where the tree differs, on the merge. The phone work was integrated on a local branch (`v0137/a-int-phone`) and joined `v0137/a-int` only for the release, because it carries the local-files refusal. Team B delivered by exact SHA over the bus (deliveries 1 to 20 on `v0137/b-int`), and A merged each after its own gate.

Code was reviewed by Fable xhigh (A's ReviewA2 seat, and Fable subagents of the lead for short reads), kits and operations by agy Carbon (ReviewA6) by the owner's standing preference (D13, D18). Team B reviewed its own ranges with Fable xhigh, several rounds where a review asked for changes. Notable catches: a listener proof that finished after a suspend and was still trusted (fixed before the merge), a server test that passed only without a built launcher bundle, the Abandon race, the empty-pane animation's cost, and in B's document round a refusal judged across a reseeded session that would have doubled text (removed before delivery).

## Validation

- **The combined gate**, the round's gate kit in an isolated Ubuntu guest (12 GiB, the committed tree cloned from the main repository): the whole `make pre-push`, the symlinked-TMPDIR suite and the Windows-target clippy, PASS at `06a1cb6a2` (the integration with the phone work and the Nix re-pin) and PASS on the release commit `e675e4252` (job ga-1). On the release commit also: `make gateway-packaging-isolation-test` and `make windows-cross-check`, both green.
- **The release commit's runs**: `ci.yml` 46983456750 (every job green), Gateway CI 46983462085, the `release.yml` dry run 46983466591 (attempts 1 and 2 failed only by the macOS desktop package job, which GitHub never gave a macOS arm64 runner, a capacity notice; attempt 3 ran it green, signing and notarizing), `publish-downstream` dry runs 46983471442 (docker) and 46983476507 (cachix); then the tagged Release run 47009155756 (GitHub release with 27 assets; chan.app's `/dl/releases.json` names 0.137.0 latest) and the downstream run 47019908435, every job green (Docker images and manifests on both platforms, Cachix pins and both substitution smokes, both COPR packages built and verified at the tag, the AUR's three packages, the Homebrew tap). The PPA: `lp-builds.sh` reads amd64 successfully built for `chan` and `chan-desktop` on noble and resolute (2026-12-03T09:48Z); the arm64 builds were still waiting in Launchpad's queue (516 virtual arm64 jobs ahead, about ten days estimated), so the PPA is not yet counted published.
- **CI during the round**: `ci.yml` green on every platform at `c0dd0b944` (including `make ci-macos` and `make ci-windows`, where the handoff's Windows pipe test runs natively) and Gateway CI green at `2ea7eb40a` (the iOS TLS change touches `chan-tls`). Two macOS reds during the round were read to their cause and fixed: the index race and a WireGuard test that dialed an address macOS does not configure.
- **Android**, on an emulator bench with a fixture gateway (the AndroidA kit, sealed and reviewed by Carbon at every change): today's app (`e29668005`) read 34 PASS; the release's phone work (`19c876b4f`) reads 37 PASS, every current-bundle Computers row within 2 s from the tap, Abandon during a pending reconnect staying disconnected, every sleep and outage row (10 s to 600 s) recovering all five channels, no tunnel failure. The remaining fails are a devserver older than v0.137.0 (its own pages), a kit expectation, and an interrupted reading.
- **iOS**, on the owner's Mac (macOS 27): tier 2 46/46 and tier 4 19/19 at `e21408128`; the certificate check was inconclusive because the e2e runner crashed under macOS's bash 3.2 and still exited 0, which is fixed in this release; by D30 it did not block.
- **Windows**, on the local Windows 11 VM, sessions 323 to 339: the owner query boundary, the uninstall in three shapes, the seven targeted diagnostics, the old build's defect in its own words and the new build's handoff were read; the window coming to the front under real input was not (D34, the remainder in v0.138.0). For the release, the release dry run's own signed installer instead of a guest build (CI's `make ci-windows` builds and tests natively at this commit; what the VM adds is the shipping installer on a real desktop): a silent `/S` install for `chan`, the installed files equal to the pinned hashes, `chan-desktop 0.137.0` and `chan 0.137.0` from the release commit, one launch with a visible titled window and a screenshot, then both accounts' installations and Desktop shortcuts restored VERIFIED (session 342; 340 and 341 stopped on kit faults, each restored VERIFIED). `/S` differs from a person's install: it always writes the Desktop shortcut and does not start Chan. Two Windows findings, both older than this release, became v0.138.0 rows: the shipped desktop's build id ends in `-dirty` (as in 0.135.0 and 0.136.0), and starting the desktop opens console windows for its `where.exe` children.
- **Team B** took no platform readings of its own; its readings are the gates and CI above and its own load and playback readings in its rows.
- **Not read**: the documents in a browser against a live server, the native window closes on macOS and Wayland, and the phones on real devices before the tag (the owner's iPhone test runs with the release, D32).

## Team and process

Two leads with their own worktrees and seats, one NATS stream with exact-SHA deliveries and handled-once messages, heavy jobs through two slots (long and short) with the lead holding every waiter, reviewers who never run a kit against the live tree (after one reviewer's sandbox reproduction wrote into a live kit), and the owner's choices recorded verbatim in the decision log (D1 to D35). The owner's machine was respected as his: a Windows session was held while he played, and its memory gate refused the one start that crossed the hold.

## Retrospective

Highlights: the Android bench turned "it does not reconnect" into measured rows and found two real bugs and the cause of the slow Computers screen, which was neither of the suspects; the reviews caught a credential path, a test that only passed on an unbuilt tree, and a doubling path, each before a merge.

Lowlights: the Windows readings used seventeen VM sessions, most stopped by the kit itself (an undeployed helper, a function no script loaded, a closed log writer, a missing foreground), none by Chan, and the row closed in part; three Android builds failed on fresh-checkout orchestration before one measured; one two-hour silence between the teams before a status message; the lead asked the owner a question through a tool the round's rules said not to use.

Honest feedback: a harness that can be trusted is the first deliverable of a reading, and a long kit should be proved against the real target in a cheap dry session before it is asked to prove the product.

## Follow-ups

- The owner's iPhone test of v0.137.0, as it ships (D32); its findings become new rows.
- The v0.138.0 rows: program resume (OSC 7577), the Windows claim's remaining readings, the phones calling the tunnel refresh, phone hardening, the Portal's older WebView, Tauri's init scripts on Android, the Windows handoff's account check, `cs tunnel` and page refresh on the phones, and team B's six (the document epoch, the degraded-save door, rename versions, cross-window recovery copies, the sleeping-page discard, native closes of the last visible window).
- The round's teardown: worktrees, guests, local refs, and the archive of its records to chan-dev.
