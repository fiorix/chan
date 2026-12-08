# Roadmap

Active development scope for chan, organized by the release it targets. This is the roadmap front door: what has been accepted as work for an upcoming version, and where each item goes once it ships, is withdrawn, or slips. It is not a second release report; closed history lives in [`../release/`](../release/README.md), and the process that moves an idea from a problem to a shipped release is described in [`../README.md`](../README.md).

Each item is one Markdown file that names an observed behavior or need, the evidence for it, the desired contract, its implementation boundaries, and its acceptance checks. An item earns a place here only once it is accepted scope for a concrete target version; a raw draft in the gitignored `dev/` tree is not a roadmap item until it is copied in and accepted.

## Lifecycle

1. `vX.Y.Z/{item}.md` is accepted active scope for that target version.
2. Implementation and validation evidence accumulate in the proposal, its candidate report, or the round's artifacts, without replacing the proposal's original rationale.
3. At GA the item moves to `done/{item}.md` and gains a status line linking to `[vX.Y.Z](../../release/release-vX.Y.Z.md)`; the text says `shipped` only when the item actually shipped.
4. A withdrawn item also moves to `done/`, states plainly that it did not ship, and links to the release report that records the decision.
5. A deferred item moves to the next active version directory before GA. It is not marked done.
6. After the GA close commit the released version's directory is gone; every one of its items lives in `done/` or in a later active version.

## Layout rules

`done/` is intentionally flat, so item filenames must stay descriptive and repository-wide unique. If a future item would collide with a closed one, prefix that filename with its version when it is closed.

The Active table keeps to the 80-column table rule in [`.agents/writing-rules.md`](../../.agents/writing-rules.md), which is what the short cells and the reference-style links are for: state and next are a word or two, and everything else belongs in the item. The next cell moves with each commit that changes an item's state (measure, design, build, review, landed, closed, docs, decision, owner), so the table reads true between a ruling and a seat's start. The item cell displays a short title; its reference-link definition names the file. Closing tools must resolve that definition instead of treating the displayed title as a filename.

## Active

[lockholes]: done/the-screen-lock-lets-keys-focus-and-viewers-through-to-the-window-under-it.md
[streamlag]: done/a-terminal-that-falls-behind-a-fast-stream-loses-part-of-it.md
[ghosttyng]: done/chan-drives-ghostty-web-from-outside-through-its-private-internals.md
[fusemode]: done/the-appimages-environment-fixes-are-unread-in-fuse-mode.md
[conpty]: done/a-ghostty-terminal-on-a-windows-pty-pulls-history-into-the-screen-when-it-grows-taller.md
[pillcover]: done/the-index-status-pill-covers-a-terminal-notices-dismiss-button.md
[winclaimread]: v0.138.0/the-windows-claims-two-account-and-compatibility-readings.md
[tlswin]: done/the-tls-rows-windows-trust-readings.md
[termredproofs]: done/the-terminal-regression-browser-checks-red-proofs.md
[exitedtry]: done/the-rich-prompt-says-to-try-again-over-a-terminal-that-has-exited.md
[unburywin]: done/the-minimized-window-raise-is-unread-on-windows.md
[appenv]: done/host-programs-started-from-the-appimage-get-the-bundles-environment-and-its-cli-searches-the-current-directory-for-libraries.md
[detailsclear]: done/the-workspace-details-command-clears-the-selection-of-the-file-browser-focused-last.md
[wikiplaces]: done/copy-as-html-the-link-preview-survey-bodies-and-the-table-widget-show-wikilinks-as-typed.md
[mousefamily]: done/the-attach-prelude-re-asserts-every-mouse-mode-a-program-set-where-a-terminal-keeps-only-the-last.md
[capwalks]: done/the-graph-walks-a-workspace-over-the-listing-cap-three-times-per-load-and-shows-no-folder-layer.md
[ctlresize]: done/a-control-terminal-hidden-in-place-on-windows-stops-following-resizes.md
[surveytab]: done/a-survey-over-an-unfocused-pane-takes-tab-and-its-keys.md
[wakemac]: done/the-half-scale-wake-fix-is-unread-on-macos.md
[csfocus]: done/a-cs-command-run-from-a-terminal-takes-the-focus-from-it.md
[ytlock]: done/a-youtube-embed-keeps-playing-under-the-screen-lock.md
[queuehold]: done/a-queued-message-waits-behind-a-stopped-view-of-an-idle-program-on-macos-and-windows.md
[noxterm]: done/chan-carries-xterm-js-as-a-second-terminal-backend.md
[rejectkey]: done/the-retired-terminal-ghostty-key-is-accepted-with-a-warning.md
[macrepeat]: done/a-held-key-in-a-macos-terminal-opens-the-accent-picker-instead-of-repeating.md
[redialmodes]: done/a-redialed-terminal-keeps-a-dead-programs-modes-and-a-short-ack-wedges-a-view.md
[tabpanes]: done/a-tab-walk-lands-in-another-panes-terminal-and-types-into-it-without-making-that-pane-active.md
[surveypress]: done/a-press-beside-a-survey-card-drops-the-keyboard-and-a-survey-body-link-navigates-the-app-away.md
[stylereach]: done/the-markdown-sanitizer-keeps-a-style-element-whose-rules-reach-the-whole-app.md
[tokenreload]: done/a-local-window-cannot-reload-after-webkits-network-process-crashes.md
[backlinkcap]: done/backlinks-list-the-whole-tree-per-call-and-miss-links-to-unindexed-files-over-the-listing-cap.md
[capselect]: done/over-the-listing-cap-a-graph-tab-opened-on-a-file-the-answer-does-not-hold-selects-nothing.md
[restartmodes]: done/a-terminal-across-a-restart-keeps-a-dead-programs-keyboard-protocol-and-a-lossy-restore-draws-its-ring-over-the-kept-screen.md
[termwrites]: done/the-app-terminal-keeps-write-scaffolding-built-for-xterm-js-and-spreads-its-redial-decision-over-six-sites.md
[livetail]: done/a-live-sockets-lossy-recovery-past-a-lost-alternate-screen-exit-drops-the-retained-tail.md
[trackris]: done/the-servers-screen-and-mode-tracker-misses-a-reset-and-control-bytes-inside-a-switch.md
[invrange]: done/a-find-match-whose-end-precedes-its-start-paints-a-band-across-the-rows-between.md
[resume7577]: v0.139.0/a-program-in-a-chan-terminal-cannot-register-how-to-resume-itself-osc-7577.md
[phonerefresh]: v0.138.0/a-page-on-the-phone-apps-cannot-be-refreshed.md
[phonetunnel]: v0.138.0/cs-tunnel-does-not-reach-the-phone-apps.md
[phonetunnelgw]: v0.138.0/cs-tunnel-through-a-gateway-on-the-phones.md
[phonetransfer]: v0.138.0/cs-upload-and-cs-download-on-the-phone-apps.md
[phonerefreshcall]: v0.138.0/the-phone-apps-do-not-call-the-tunnel-refresh-after-a-wake.md
[phonehardening]: v0.138.0/the-phone-apps-keep-debug-surfaces-and-wide-permissions-in-release-builds.md
[portalwebview]: v0.138.0/the-portals-older-android-webview-cannot-run-workspace-pages.md
[tauriinit]: v0.138.0/android-runs-taurus-init-scripts-twice-on-the-loopback-launcher.md
[winhandoffsid]: v0.138.0/the-windows-handoffs-account-check-reads-the-pipes-pid.md
[docepoch]: v0.138.0/a-document-version-does-not-identify-which-server-incarnation-issued-it.md
[degradedsave]: v0.138.0/an-ordinary-save-while-live-saving-is-degraded-can-double-an-edit.md
[renameversions]: v0.139.0/a-renamed-files-editor-compares-versions-of-two-different-documents.md
[crosswinrecovery]: v0.138.0/a-clean-tab-in-another-window-can-clear-or-offer-a-live-recovery-copy.md
[windirtyid]: v0.138.0/the-windows-desktops-build-id-says-dirty-in-every-release.md
[winwherewindows]: v0.138.0/starting-the-windows-desktop-opens-console-windows-for-where.md
[sleepdiscard]: v0.138.0/a-discarded-library-window-can-reconnect-and-save-before-learning-it-was-discarded.md
[nativeclose]: v0.138.0/native-closes-of-the-last-visible-window-do-not-ask-the-last-window-question.md
[pageready]: v0.138.0/the-phones-tunnel-refresh-reports-ready-for-the-whole-gateway-not-for-the-pages-own-ingress.md
[desktoptokenmove]: v0.138.0/the-desktop-keeps-a-devservers-token-when-its-address-moves-to-another-origin.md
[phonenavfilter]: v0.138.0/a-remote-page-can-navigate-the-phone-webview-to-any-address.md
[directtoken]: v0.138.0/the-phones-direct-devserver-token-sits-in-the-config-file-in-clear.md
[tsoverlap]: v0.138.0/a-gateway-that-routes-inside-100-64-0-0-10-captures-a-tailnet-devservers-traffic.md
[desktopfollow]: v0.138.0/the-desktop-lacks-the-phones-capability-string-check-and-its-forwarded-events-can-be-parked.md
[mobiletimeouts]: v0.138.0/mobile-tests-that-wait-on-a-tauri-listener-with-a-timeout-can-flake-under-load.md
[testsockets]: v0.138.0/in-process-test-servers-bind-their-sockets-in-the-developers-real-socket-directory.md
[unwrittenpath]: v0.138.0/the-server-treats-a-path-that-holds-unwritten-authority-text-as-free.md
[durableack]: v0.139.0/a-live-push-is-acknowledged-before-its-text-is-durable.md
[savepaths]: v0.138.0/a-tab-whose-live-session-fails-can-be-left-unsavable-or-shown-saved-before-its-text-is-written.md
[remountresume]: v0.138.0/a-remounted-editor-can-push-old-text-over-a-peers-edit-and-a-dead-socket-keeps-edits-unsent.md
[classicorder]: v0.138.0/a-classic-save-whose-answer-was-lost-can-land-after-the-pages-later-requests.md
[drawepoch]: v0.139.0/a-drawings-version-does-not-identify-which-session-issued-it.md
[filesafety]: v0.139.0/a-draft-promotion-or-an-upload-can-replace-a-file-that-appeared-after-its-check.md
[lineage]: v0.139.0/a-documents-version-and-id-end-with-its-server-object.md
[settlement]: v0.139.0/a-lost-answer-to-a-live-push-is-settled-by-inference.md
[replica]: v0.139.0/a-tabs-unconfirmed-edits-live-in-an-editor-mount-and-are-rebuilt-from-text.md
[recoverycopy]: v0.139.0/two-unsaved-tabs-of-one-file-share-one-recovery-copy-and-a-failed-copy-says-so-only-on-the-console.md
[latesave]: v0.139.0/a-classic-save-that-lands-after-a-tabs-first-attach-doubles-its-edit.md
[closeask]: v0.139.0/a-native-hide-close-or-quit-does-not-ask-a-page-about-unconfirmed-edits.md
[pathgate]: v0.139.0/a-link-rewrite-or-an-mcp-write-goes-around-a-live-session-and-a-conflict-answer-drops-the-other-side.md
[oidc]: v0.138.0/the-gateway-signs-people-in-only-through-github-google-and-gitlab.md
[signedin]: v0.138.0/the-desktops-first-connect-sign-in-leaves-the-browser-on-the-profile-page-with-a-notice.md
[drawlate]: v0.139.0/a-boards-push-applied-after-the-source-write-can-replace-its-text-or-bring-back-an-element-it-deleted.md
[wgmacwait]: done/a-wireguard-resolution-test-times-out-on-the-macos-runner-at-a-tagged-release.md
[clipin]: done/the-desktop-makefile-runs-any-installed-tauri-cli-without-checking-its-version.md
[iostauri]: done/the-ios-targets-and-the-xcode-build-phase-run-an-unpinned-cargo-tauri.md
[pincopies]: done/nothing-holds-the-tauri-cli-pins-copies-equal-or-to-the-locked-tauri-runtime.md
[appimgcheck]: done/the-shipped-appimages-are-built-without-the-desktop-entries-check.md
[plugpin]: done/the-appimage-bundling-downloads-linuxdeploy-plugin-appimage-from-a-floating-release.md
[aurkill]: done/the-aur-desktop-recipes-build-is-killed-on-githubs-runners.md

### v0.138.0

Opened on 2026-12-02, when the owner moved program resume through OSC 7577 out of v0.137.0 before it started ("we are not starting OSC 7577 at all; move it to next version already"), its state unchanged ([resume7577]). At the close of v0.137.0 the lead moved the Windows claim's remaining readings here under the owner's plan B ([winclaimread]) and added the rows that round found ([phonerefreshcall], [phonehardening], [portalwebview], [tauriinit], [winhandoffsid]), and team B added its six for documents and windows ([docepoch], [degradedsave], [renameversions], [crosswinrecovery], [sleepdiscard], [nativeclose]), each not started. The same day the owner added two phone rows ("we can add new roadmap item for mobile: support the page refresh and support `cs tunnel` in case it does not yet"), each not started ([phonerefresh], [phonetunnel]). On 2026-12-04 the owner accepted seven follow-up rows found by the phone lane's reviews ("Add the seven rows; accept the two residuals"), each not started and none built by that lane: readiness scoped to a page's own ingress ([pageready]), the desktop's token on an address move ([desktoptokenmove]), a navigation filter for the phone WebView ([phonenavfilter]), the direct devserver token's storage ([directtoken]), a gateway routing inside Tailscale's range ([tsoverlap]), the desktop's capability check and parked events ([desktopfollow]), and the listener-and-timeout mobile tests ([mobiletimeouts]). On 2026-12-05 the owner accepted two follow-up rows from the phone lane's decisions, each not started: `cs tunnel` through a gateway ([phonetunnelgw], decision 26) and `cs upload` and `cs download` on the phones ([phonetransfer], decision 28). The same day he moved program resume through OSC 7577 to v0.139.0 before it started, beyond a partial reading of its baseline ("yes move to v0.139"), its state unchanged ([resume7577]), and made closing every known case where the editor loses, doubles or overwrites text a priority of this version ("editing text safely is a priority for me, we have to verify and validate these broken cases and fix them; ... we have to close this off"). The text-safety rows that close those cases were accepted with that word, each landing with its item: a path that holds unwritten text ([unwrittenpath]), a live push acknowledged before it is durable ([durableack]), a tab whose live session fails ([savepaths]), a remounted editor and a dead socket ([remountresume]), a classic save that lands late ([classicorder]) and a drawing's object identity ([drawepoch]); the rename row took a move's sources and destinations ([renameversions]). On 2026-12-06 the owner set the harmonised editing design as the plan for these rows ("let's carry on from this session and start building what fable has suggested"), its recommendations standing as working decisions unless he says otherwise. Under it v0.138.0 lands one text-safety candidate, in review since 2026-12-07, that builds three rows whole, the unwritten-text row ([unwrittenpath]), the document epoch ([docepoch]) and the degraded save ([degradedsave]), and three in part, the save paths ([savepaths]), remounts and dead sockets ([remountresume]) and late classic writes ([classicorder]), whose designs the plan stops and whose open cases go to v0.139.0 items; each closes at the GA with what shipped. The candidate names the defects it ships, each in the item that carries it. By the owner's word of 2026-12-05 it also closes, in a narrow form, a move within the flush delay, which the plan had left to v0.139.0: a move writes the live sessions it takes first, or refuses while one holds text it cannot write ([unwrittenpath]); the move as one durable transaction stays with [renameversions]. Three cases ship with it. Two are pinned by an ignored test: an acknowledged push lost by a crash within one record tick, which the owner waived for this release on 2026-12-08 ("waive for v0.138") and [durableack] closes, and a late classic write that doubles a tab's first attach edit, which only a page one release behind meets ([latesave]). The third, which no test pins, the owner moved to v0.139.0 the same day ("the drawing case can go to v0.139"): a drawing board's push the server applies 4.8 s or more late, after the write of text typed in Source, can replace that text's elements or bring back one deleted there ([drawlate]). The epoch row, marked landed on 2026-12-05, had not reached `main`; it lands with the candidate. On 2026-12-06 the durable acknowledgement ([durableack]), the rename row ([renameversions]) and the drawing row ([drawepoch]), none built in v0.138.0, moved to v0.139.0, the drawing row parked. On 2026-12-08 the owner accepted for v0.139.0 a generic OpenID Connect provider for the gateway's sign-in, so a gateway can trust an issuer its operator chooses beside GitHub, Google and GitLab, and the same day, as its built and reviewed branch came into the candidate, moved it here ("i want these in v0.138 as we absorb them here right now"), to land with the candidate ([oidc]). With the same word he set for v0.138.0 the desktop sign-in's end on a page to close, which he had asked for that day and which came in on the same branch, built and reviewed ([signedin]).

In v0.137.0, which opened on 2026-11-27, these rows came in as follows: the owner set v0.136.0 to its eleven small and medium rows and moved the four large rows there ("let's do 1-11 for v0.136, and then 12-15 to v0.137"), each with its state unchanged and in the order he took: a terminal across a restart, whose first step is its reading of a real fd-store restore ([restartmodes]); a script of `cs` commands keeping its terminal's focus unless a command passes `--focus` ([csfocus]); the app terminal's scaffolding, a cleanup with no change of behaviour that follows the restart row so that it inherits its tests ([termwrites]); and program resume through OSC 7577, which the owner had added to v0.136.0 the same day ([resume7577]). At the v0.136.0 GA on 2026-11-29 three rows moved there from v0.136.0, each with its state unchanged, as the Lifecycle above moves a deferred item: the AppImage's FUSE reading, read in part, whose item 6 defect was built and shipped in v0.136.0 on the owner's answer ("Build it in v0.136 (recommended)") and whose items 4, 5 and 8 wait for a kit change and a guest package ([fusemode]); the Windows claim's readings, read in part, whose build stage waits for a fix to the kit's VM clone script ([winclaimread]); and the WireGuard test that times out on the macOS runner at a tagged release, not started ([wgmacwait]). Of the two readings the owner answered the lead's list of what might hold the GA with "1-4 arent real blockers" on 2026-11-28, so their rest goes to a later round; he has not set which. On 2026-11-29, after the v0.136.0 release, the owner accepted the six rows that release had found ("create them too, all of them"), each not started: the desktop Makefile's tauri-cli target, which runs any installed CLI without checking its version ([clipin]); the `ios-*` targets and the Xcode build phase, which run a bare `cargo tauri` ([iostauri]); a build-matrix contract over the tauri-cli pin's ten copies and the locked tauri runtime ([pincopies]); the desktop entries check on the AppImages that ship, arm64 among them ([appimgcheck]); the `linuxdeploy-plugin-appimage` download from a floating release ([plugpin]); and the AUR desktop recipe's build, killed on GitHub's runners, which kept v0.136.0 off the AUR ([aurkill]). At the v0.137.0 GA ten shipped, the FUSE reading closed apart from its updater arms, and [winclaimread] and [resume7577] moved to v0.138.0.

In v0.136.0, which opened at the v0.135.0 GA on 2026-11-27, these rows came in as follows: the eighteen rows v0.135.0 accepted and did not build moved there with their states unchanged. Eight came from v0.134.0 and had stayed outside the batch the owner set for v0.135.0 on 2026-11-25 ("from the list of things ready to build, let's remove the cs focus one and plan to build the rest"; "later i will look into the items which need design and decisions"): the AppImage's FUSE reading ([fusemode]); the wikilink places, built in part on an unmerged v0.132.0 branch ([wikiplaces]); the Windows readings of the claim and the TLS rows ([winclaimread], [tlswin]); the wake fix's macOS reading ([wakemac]); the `cs` focus row that word took out of the batch ([csfocus]); a YouTube embed under the screen lock ([ytlock]); and the retired key's rejection, which waited for the warning period that started with v0.134.0 ([rejectkey]). Four more rows carried from v0.134.0 closed at that GA instead, on the owner's choice (asked "Which of these four should close rather than move to v0.136.0?", he chose all four): the minimized-window raise on Windows ([unburywin]), and the AppImage children's environment, the index pill and the Workspace details selection, each built on an unmerged v0.132.0 branch ([appenv], [pillcover], [detailsclear]). Ten had been accepted during v0.135.0 as rows for the next version: on 2026-11-26 six from that round's candidates ("app and workspace recommendations are good to me": [tabpanes], [surveypress], [stylereach], [tokenreload], [backlinkcap], [capselect]) and two terminal rows ("agree with your list, let's set 11 for later cleanup in the next version": [restartmodes], [termwrites]); on 2026-11-27, with a "yes", the mode tracker's gaps ([trackris]) and a third case of [restartmodes], and ("yes add the guard as a row") a guard for an inverted find match ([invrange]). On 2026-11-27 the owner added program resume through OSC 7577 as an early item ("including dev/osc-7577-program-resume-plan.md as an early item", [resume7577]), then set the version to eleven rows, the small and medium ones that are not features, and moved the four large ones to v0.137.0 ("let's do 1-11 for v0.136, and then 12-15 to v0.137"): [restartmodes], [csfocus], [termwrites] and [resume7577]. The eleven, in the order he took: [tabpanes], [trackris], [stylereach], [surveypress], [invrange], [capselect], [tokenreload], [ytlock], [wikiplaces], [rejectkey] and [backlinkcap]. He put the four readings in the round the same day ("let's add these to the round": [fusemode], [winclaimread], [tlswin], [wakemac]) and with the same answer gave the wake fix's reading on his Mac ("terminals been good so far"). His answers that day chose option (a) for [tabpanes], [stylereach] and [tokenreload], set a survey body's links to the editor's model ("just reuse the editor model", [surveypress]), and allowed the YouTube embed's sandbox to be loosened for the player API if its probe needed it ([ytlock]); a second set settled what the preparation's reading had opened: the retired key refused at the API and the CLI and tolerated in the file ("ok take your recommendation", [rejectkey]); `<style>` forbidden in the slide and document export too ("as recommended", [stylereach]); a click on a survey body's link opening the drop-down ("just like in our editor", [surveypress]); survey bodies showing labels, with bracket text that is not a link as typed, shown to him before that surface merged ("yes", [wikiplaces]); and the Windows VM free for both readings ("you can do anything with that windows vm - it's for our development and testing", [winclaimread], [tlswin]). After the v0.135.0 tagged Release run went red on a WireGuard test on the macOS runner, he accepted that test's row for v0.136.0 the same day ([wgmacwait]). At the v0.136.0 GA the eleven shipped, the TLS and wake readings closed, and [fusemode], [winclaimread] and [wgmacwait] moved to v0.137.0.

In v0.135.0, which opened on 2026-11-23, these rows came in as follows: the owner set v0.134.0 to the Ghostty work and the gateway tunnel fixes merged by then and moved every other row there ("all other roadmap items will move to next version"), each with its state unchanged. Three of the rows moved had work that shipped in v0.134.0 and carried the rest: the Ghostty migration ([ghosttyng]), whose pointer, focus, selection, paint, theme, scrollback and find work shipped with the fixes its reviews asked for, while the private-field seal and the input modernization stayed open; the xterm.js removal ([noxterm]), whose key retirement shipped while the load-failure error UI and the removal of the `@xterm/*` packages stayed open; and the redial row ([redialmodes]), of which only the client half of the short ack was fixed. The retired key's rejection ([rejectkey]) waits for the warning period that started with v0.134.0. On 2026-11-26 the owner accepted six rows from the round's candidates ("app and workspace recommendations are good to me"): Tab landing in another pane's terminal ([tabpanes]), a press beside a survey card with a survey body's links ([surveypress]), the sanitizer's kept `<style>` element ([stylereach]), a local window's reload after WebKit's network process crashes ([tokenreload]), backlinks over the listing cap ([backlinkcap]) and a graph tab opened on a file the over-cap answer does not hold ([capselect]); and two terminal rows ("agree with your list, let's set 11 for later cleanup in the next version"), a terminal across a restart ([restartmodes]) and the app terminal's scaffolding as a cleanup with no change of behaviour ([termwrites]), and then, with a "yes", a live socket's lossy recovery that drops the tail ([livetail]); on 2026-11-27, with a "yes", the mode tracker's gaps ([trackris]), a third case of [restartmodes], and a guard for an inverted find match ([invrange]); none was built in v0.135.0 but [livetail], built the next day on the owner's word, and the rest moved to v0.136.0 at its GA. On 2026-11-26 the owner also closed the four terminal and Ghostty rows the v0.135.0 team worked on, with nothing carried ("not carrying anything about terminal and ghostty, we will close them all"), and five terminal rows outside its scope ([conpty], [termredproofs], [exitedtry], [ctlresize], [macrepeat]) on the lead's list ("agree with your list").

In v0.134.0, which opened on 2026-11-20, these rows came in as follows: the owner made the six merged rows the base of v0.133.0 and moved there the nineteen rows v0.133.0 held before them, the parked rows and the Windows and AppImage readings among them, each with its state unchanged ("the carry items and the current items in v0.133 move to v0.134 roadmap"). Two of the nineteen went back and shipped in v0.133.0: the screen lock's holes ([lockholes]) and the fast stream ([streamlag]). On 2026-11-21 the owner added a row so that a script of `cs` commands run from a terminal keeps its focus unless a command passes `--focus` ([csfocus]), and accepted two follow-ups of rows landed in v0.133.0: a YouTube embed keeps playing under the screen lock ([ytlock]), and a queued message waits behind a stopped view of an idle program on macOS and Windows ([queuehold]). On 2026-11-23 the owner took the Ghostty-only plan: xterm.js leaves chan with the `terminal.ghostty` key retired under a warning period ([noxterm]), the key's later rejection is a row of its own that waits for that period ([rejectkey]), and the mouse-mode prelude was deferred until the core's mouse state was measured, then withdrawn on that reading ([mousefamily]). The same day the owner accepted a held key in a macOS terminal opening the accent picker ([macrepeat]) and two inherited stream findings, a redial keeping a dead program's modes and a short ack wedging a view ([redialmodes]).

In v0.133.0, which opened on 2026-11-18, these rows came in as follows: the owner moved two v0.132.0 rows out of that cycle ("the fuse-mode appimage is def moving to next v0.133, out of this current cycle; mouse-mode prelude as well"). On 2026-11-19 the owner took the graph's walks over the listing cap ([capwalks]) and the screen lock's remaining holes ([lockholes]), and at the v0.132.0 cut ("move them and cut") the twelve rows still open there moved to v0.133.0, with a control terminal that stops resizing after a hide in place on Windows ([ctlresize]); under that word the lead split the keyboard-owner row's unbuilt amendment into a row of its own ([surveytab]) and carried the wake fix's macOS reading ([wakemac]). A row built and not merged reads `review`: its branch is read again before it lands.

| Item | State | Next |
| --- | --- | --- |
| [phones cannot refresh a page][phonerefresh] | built | simulator reading |
| [`cs tunnel` on the phones][phonetunnel] | part built | device reading |
| [`cs tunnel` via a gateway][phonetunnelgw] | built | device reading |
| [`cs upload` and `cs download` on the phones][phonetransfer] | built | device reading |
| [the Windows claim readings][winclaimread] | part read | continue |
| [phones skip the tunnel refresh][phonerefreshcall] | built, unmeasured | measure |
| [phone release-build hardening][phonehardening] | part built | credential, device reading |
| [the Portal's old WebView][portalwebview] | built | device reading |
| [Tauri init runs twice on Android][tauriinit] | not started | read |
| [the handoff's account check][winhandoffsid] | reviewed | land |
| [the document epoch][docepoch] | built, in review | land |
| [a degraded save can double][degradedsave] | built, in review | land |
| [cross-window recovery copies][crosswinrecovery] | landed | closed |
| [a sleeping page's discard][sleepdiscard] | reviewed | phone reading |
| [native last-window closes][nativeclose] | reviewed | Mac reading |
| [the desktop's -dirty build id][windirtyid] | reviewed | release reading |
| [where.exe console windows][winwherewindows] | reviewed | land |
| [page-scoped tunnel ready][pageready] | not started | design |
| [desktop token on a move][desktoptokenmove] | not started | build |
| [phone navigation filter][phonenavfilter] | not started | design |
| [direct token storage][directtoken] | not started | design |
| [Tailscale range overlap][tsoverlap] | not started | read |
| [desktop follow-ups][desktopfollow] | not started | build |
| [mobile listener timeouts][mobiletimeouts] | not started | build |
| [test sockets in the real directory][testsockets] | not started | decide |
| [unwritten text treated as free][unwrittenpath] | built, in review | land |
| [save paths and states][savepaths] | part built, in review | land part |
| [remounts, dead sockets][remountresume] | part built, in review | land part |
| [late classic writes][classicorder] | part built, in review | land part |
| [sign-in through any OIDC issuer][oidc] | built, reviewed | land |
| [desktop sign-in ends on a page][signedin] | built, reviewed | land |

### v0.139.0

Opened on 2026-12-05, when the owner moved program resume through OSC 7577 out of v0.138.0 before it started, beyond a partial reading of its baseline ("yes move to v0.139"), its state unchanged ([resume7577]).

On 2026-12-06 the owner set the harmonised editing design as the plan for the text-safety rows ("well let's not stop them if the work they're doing is useful; let's carry on from this session and start building what fable has suggested"), its recommendations standing as working decisions unless he says otherwise. Under it v0.138.0 lands its text-safety candidate and names the defects it ships, and the rows that close them came in here the same day, not started unless stated, in the plan's build order: file safety for creates, draft promotions and uploads, part built on the unmerged rename branch ([filesafety]), with the rename row under it, moved from v0.138.0 and amended to carry a move as one durable transaction, which builds last ([renameversions]); the durable acknowledgement, moved from v0.138.0 and amended to a journal ([durableack]); a document's lineage that outlives its server object ([lineage]); a push numbered per client and settled by a receipt, with the HTTP sync route ([settlement]); the tab's replica, its mirrored views, its attach and pump, and its reset question ([replica]); a recovery copy per replica ([recoverycopy]); saves as flush requests with the states read from the replica ([latesave]); the close's drain and question on the desktop and the phones ([closeask]); and one gate per path ([pathgate]). The drawing row moved from v0.138.0 the same day as the one item for drawings, parked by the owner's word that day ("leave for later") until the document rows are done, since the roadmap has no place for later work ([drawepoch]).

On 2026-12-08 the owner moved here, not started, the case the closing review of the v0.138.0 candidate found in drawings ("the drawing case can go to v0.139"): a board's push the server applies after the write of text typed in Source can replace that text or bring back an element it deleted ([drawlate]).

| Item | State | Next |
| --- | --- | --- |
| [program resume through OSC 7577][resume7577] | not started | design |
| [creates and uploads that replace][filesafety] | part built | salvage |
| [rename compares two versions][renameversions] | part built | build last |
| [a push acked before it is durable][durableack] | not started | measure |
| [version and id end with the object][lineage] | not started | build |
| [lost answers settled by inference][settlement] | not started | build |
| [edits live in an editor mount][replica] | not started | build, spike |
| [one recovery copy per file][recoverycopy] | not started | measure |
| [a late classic save doubles][latesave] | not started | build |
| [closes do not ask the page][closeask] | not started | read |
| [writers around a live session][pathgate] | not started | build |
| [drawings on the envelope][drawepoch] | parked | after documents |
| [a late board push over Source text][drawlate] | not started | design |


## Completed

### v0.137.0

Shipped 2026-12-02; see [release-v0.137.0](../release/release-v0.137.0.md). A no-rc release by the owner's word ("Straight to GA"), built by two teams from 2026-11-30 to 2026-12-02 over the owner's baseline `f0dba0b10`, which sits on the v0.136.0 release commit `943464231`. Team B built the restart, terminal-write, `cs` focus and WireGuard test rows on `v0137/b-int`, with its live-document and last-window fixes, reviewed them and delivered each merge to team A over the round's message bus. Team A built the packaging rows, read the three tauri-cli rows the owner's baseline built, ported the AppImage environment fix, read the FUSE and Windows rows, and built Chan for Android with the mobile core it shares with iOS; it merged everything `--no-ff` into its integration branch `v0137/a-int` with its own reviews and gates. Under thirteen rows. Ten shipped and are in [`done/`](done/): the restart's keyboard modes and lossy restore, the terminal's write scaffolding, `cs` keeping the caller's focus, the WireGuard resolution tests, the Makefile's tauri-cli version check, the iOS targets' pinned tauri-cli, the contract over the pin's copies, the shipped AppImages' entries check, the pinned AppImage plugin and the AUR desktop recipe. The AppImage's FUSE reading was read and closed apart from its updater arms and is in [`done/`](done/) too. Two moved to v0.138.0: the Windows claim's readings, read in part, under the owner's plan B, and program resume through OSC 7577, not started. Shipped without a row: Chan for Android, the phone apps' recovery after sleep and their disconnect screen, iOS trust of a certificate authority installed on the device, the Windows second start bringing the running window forward, the AppImage children's environment revived from its unmerged v0.132.0 branch (owner D5), team B's live-document, last-window and WireGuard gateway fixes, and the owner's baseline changes to touch taps in Files, a window's last pane and the iOS link health.

- [a-cs-command-run-from-a-terminal-takes-the-focus-from-it](done/a-cs-command-run-from-a-terminal-takes-the-focus-from-it.md) - A cs command run from a terminal takes the focus from it (shipped: `cs` creators and openers keep the caller's focus unless `--focus`; read on WebKitGTK and Linux X11, the Wayland, macOS and Windows window-manager readings not recorded).
- [a-program-in-a-chan-terminal-cannot-register-how-to-resume-itself-osc-7577](v0.139.0/a-program-in-a-chan-terminal-cannot-register-how-to-resume-itself-osc-7577.md) - A program in a chan terminal cannot register how to resume itself (OSC 7577) (not started; moved to v0.138.0 by the owner on 2026-12-02).
- [a-terminal-across-a-restart-keeps-a-dead-programs-keyboard-protocol-and-a-lossy-restore-draws-its-ring-over-the-kept-screen](done/a-terminal-across-a-restart-keeps-a-dead-programs-keyboard-protocol-and-a-lossy-restore-draws-its-ring-over-the-kept-screen.md) - A terminal across a restart keeps a dead program's keyboard protocol, and a lossy restore draws its ring over the kept screen (shipped; read on a real systemd fd-store restore at the base and the tip).
- [a-wireguard-resolution-test-times-out-on-the-macos-runner-at-a-tagged-release](done/a-wireguard-resolution-test-times-out-on-the-macos-runner-at-a-tagged-release.md) - A WireGuard resolution test times out on the macOS runner at a tagged release (shipped: bounded by driver progress; read under load in guests and on the macOS runner).
- [nothing-holds-the-tauri-cli-pins-copies-equal-or-to-the-locked-tauri-runtime](done/nothing-holds-the-tauri-cli-pins-copies-equal-or-to-the-locked-tauri-runtime.md) - Nothing holds the tauri-cli pin's copies equal or to the locked tauri runtime (shipped: the build-matrix contract holds the pin's copies and the locked runtime in lockstep).
- [the-app-terminal-keeps-write-scaffolding-built-for-xterm-js-and-spreads-its-redial-decision-over-six-sites](done/the-app-terminal-keeps-write-scaffolding-built-for-xterm-js-and-spreads-its-redial-decision-over-six-sites.md) - The app terminal keeps write scaffolding built for xterm.js and spreads its redial decision over six sites (shipped with no change of behaviour; read by the terminal browser suite and the replay reading).
- [the-appimage-bundling-downloads-linuxdeploy-plugin-appimage-from-a-floating-release](done/the-appimage-bundling-downloads-linuxdeploy-plugin-appimage-from-a-floating-release.md) - The AppImage bundling downloads linuxdeploy-plugin-appimage from a floating release (shipped: the upstream versioned release, checked by SHA-256).
- [the-appimages-environment-fixes-are-unread-in-fuse-mode](done/the-appimages-environment-fixes-are-unread-in-fuse-mode.md) - The AppImage's environment fixes are unread in FUSE mode (read and closed on the ported environment fix; the updater arms need the published release).
- [the-aur-desktop-recipes-build-is-killed-on-githubs-runners](done/the-aur-desktop-recipes-build-is-killed-on-githubs-runners.md) - The AUR desktop recipe's build is killed on GitHub's runners (shipped: `!debug`; the AUR publication is the GA's downstream run).
- [the-desktop-makefile-runs-any-installed-tauri-cli-without-checking-its-version](done/the-desktop-makefile-runs-any-installed-tauri-cli-without-checking-its-version.md) - The desktop Makefile runs any installed tauri-cli without checking its version (shipped in the owner's baseline; read in a Linux guest and on the Windows test VM).
- [the-ios-targets-and-the-xcode-build-phase-run-an-unpinned-cargo-tauri](done/the-ios-targets-and-the-xcode-build-phase-run-an-unpinned-cargo-tauri.md) - The iOS targets and the Xcode build phase run an unpinned cargo tauri (shipped in the owner's baseline; read on the owner's Mac).
- [the-shipped-appimages-are-built-without-the-desktop-entries-check](done/the-shipped-appimages-are-built-without-the-desktop-entries-check.md) - The shipped AppImages are built without the desktop entries check (shipped; a planted fault read red at the check before signing in a dry run).
- [the-windows-claims-two-account-and-compatibility-readings](v0.138.0/the-windows-claims-two-account-and-compatibility-readings.md) - The Windows claim's two-account and compatibility readings (read in part; moved to v0.138.0 under the owner's plan B, the new build's handoff proved).

### v0.136.0

Shipped 2026-11-29; see [release-v0.136.0](../release/release-v0.136.0.md). A no-rc release by the owner's word ("once it's green and all items in, we can go ga"): the eleven small and medium rows the owner set for v0.136.0 on 2026-11-27 and four readings, which a four-seat team, v0136, built and read from 2026-11-27 to 2026-11-28 as twelve units, each merged `--no-ff` into the integration branch `v0136/int` over the v0.135.0 release commit `1bbdb2e47` with its own reviews and gates, with the owner's iOS branch merged at his request and `main`'s v0.135.0 publication record merged in at `752549c40`. Under sixteen rows. Eleven shipped and are in [`done/`](done/): the Tab order across panes, the mode tracker's reset, the kept `<style>` element, a survey's press and body links, the inverted find match, a graph tab on an unheld file over the cap, the reload after WebKit's network crash, the YouTube embed under the lock, the wikilink places, the retired key and the backlinks over the cap. Two readings were read and closed and are in [`done/`](done/) too: the TLS rows on Windows and the wake fix. Three moved to v0.137.0 at the GA: the AppImage's FUSE reading and the Windows claim's readings, each read in part, and the WireGuard test on the macOS runner, not started; the FUSE reading's item 6 defect was built and shipped in this release. Shipped without a row: Chan for iOS and the gateway's mobile sign-in and bearer surface, from the owner's branch.

- [a-find-match-whose-end-precedes-its-start-paints-a-band-across-the-rows-between](done/a-find-match-whose-end-precedes-its-start-paints-a-band-across-the-rows-between.md) - A find match whose end precedes its start paints a band across the rows between (shipped; read on the real core in the widget's tests, no browser engine read for the band).
- [a-local-window-cannot-reload-after-webkits-network-process-crashes](done/a-local-window-cannot-reload-after-webkits-network-process-crashes.md) - A local window cannot reload after WebKit's network process crashes (shipped; read on WebKitGTK, WKWebView on the owner's Mac unread).
- [a-press-beside-a-survey-card-drops-the-keyboard-and-a-survey-body-link-navigates-the-app-away](done/a-press-beside-a-survey-card-drops-the-keyboard-and-a-survey-body-link-navigates-the-app-away.md) - A press beside a survey card drops the keyboard, and a survey body's link navigates the app away (shipped; read in Chrome and on WebKitGTK, WKWebView on the owner's Mac unread).
- [a-tab-walk-lands-in-another-panes-terminal-and-types-into-it-without-making-that-pane-active](done/a-tab-walk-lands-in-another-panes-terminal-and-types-into-it-without-making-that-pane-active.md) - A Tab walk lands in another pane's terminal and types into it without making that pane active (shipped; read in Chrome and on WebKitGTK, WKWebView on the owner's Mac unread).
- [a-wireguard-resolution-test-times-out-on-the-macos-runner-at-a-tagged-release](done/a-wireguard-resolution-test-times-out-on-the-macos-runner-at-a-tagged-release.md) - A WireGuard resolution test times out on the macOS runner at a tagged release (accepted on 2026-11-27; moved to v0.137.0 at the GA, not started).
- [a-youtube-embed-keeps-playing-under-the-screen-lock](done/a-youtube-embed-keeps-playing-under-the-screen-lock.md) - A YouTube embed keeps playing under the screen lock (shipped; read in Chrome on a real player, WebKitGTK and WKWebView unread).
- [backlinks-list-the-whole-tree-per-call-and-miss-links-to-unindexed-files-over-the-listing-cap](done/backlinks-list-the-whole-tree-per-call-and-miss-links-to-unindexed-files-over-the-listing-cap.md) - Backlinks list the whole tree per call and miss links to unindexed files over the listing cap (shipped; read by route tests and a guest's measurement, not in a browser).
- [copy-as-html-the-link-preview-survey-bodies-and-the-table-widget-show-wikilinks-as-typed](done/copy-as-html-the-link-preview-survey-bodies-and-the-table-widget-show-wikilinks-as-typed.md) - Copy as HTML, the link preview, survey bodies and the table widget show wikilinks as typed (shipped; read in Chrome, the table cell also on WebKitGTK).
- [over-the-listing-cap-a-graph-tab-opened-on-a-file-the-answer-does-not-hold-selects-nothing](done/over-the-listing-cap-a-graph-tab-opened-on-a-file-the-answer-does-not-hold-selects-nothing.md) - Over the listing cap a graph tab opened on a file the answer does not hold selects nothing (shipped; read in Chrome over a generated tree).
- [the-appimages-environment-fixes-are-unread-in-fuse-mode](done/the-appimages-environment-fixes-are-unread-in-fuse-mode.md) - The AppImage's environment fixes are unread in FUSE mode (read in part; its item 6 defect built and shipped in v0.136.0; moved to v0.137.0 at the GA, items 4, 5 and 8 for a later round).
- [the-half-scale-wake-fix-is-unread-on-macos](done/the-half-scale-wake-fix-is-unread-on-macos.md) - The half-scale wake fix is unread on macOS (read and closed: the owner's Mac by his word, WebKitGTK at a device scale of 2).
- [the-markdown-sanitizer-keeps-a-style-element-whose-rules-reach-the-whole-app](done/the-markdown-sanitizer-keeps-a-style-element-whose-rules-reach-the-whole-app.md) - The Markdown sanitizer keeps a style element whose rules reach the whole app (shipped; read in Chrome).
- [the-retired-terminal-ghostty-key-is-accepted-with-a-warning](done/the-retired-terminal-ghostty-key-is-accepted-with-a-warning.md) - The retired terminal.ghostty key is accepted with a warning (shipped: refused at the API and the CLI, tolerated in the file).
- [the-servers-screen-and-mode-tracker-misses-a-reset-and-control-bytes-inside-a-switch](done/the-servers-screen-and-mode-tracker-misses-a-reset-and-control-bytes-inside-a-switch.md) - The server's screen and mode tracker misses a reset and control bytes inside a switch (shipped; read by library and server tests and a replay in a guest, no browser engine read).
- [the-tls-rows-windows-trust-readings](done/the-tls-rows-windows-trust-readings.md) - The TLS rows' Windows trust readings (read and closed on the Windows test VM; the macOS lines stay postponed).
- [the-windows-claims-two-account-and-compatibility-readings](v0.138.0/the-windows-claims-two-account-and-compatibility-readings.md) - The Windows claim's two-account and compatibility readings (read in part; moved to v0.137.0 at the GA, its build stage waiting for a kit fix).

### v0.135.0

Shipped 2026-11-27; see [release-v0.135.0](../release/release-v0.135.0.md). A no-rc release by the owner's word ("once we're all green we can merge onto main and start preparing for ga"): the first batch a four-seat team, v0135, built from 2026-11-25 to 2026-11-27 as eight units, each merged `--no-ff` into the integration branch `v0135/int` over `main` at `3a34491ce` with its own reviews and gates, and `main` fast-forwarded to `bba47f639`, the integration tip, on 2026-11-27. Under thirty-four rows. Seven shipped and are in [`done/`](done/): the Ghostty migration and the xterm.js removal, both closed by the owner on 2026-11-26 with nothing carried, the queued message, the redial row, the unfocused survey, the graph's walks, and the live socket's lost tail, built on the owner's word of 2026-11-27. Nine closed without shipping and are in [`done/`](done/) too: five terminal rows outside the batch, closed by the owner on 2026-11-26, and four rows carried from v0.134.0, closed by the owner at the GA (asked "Which of these four should close rather than move to v0.136.0?", he chose all four). Eighteen accepted rows not built moved to v0.136.0 at the GA. Shipped without a row: the manual's tmux control mode and Computers screen captures.

- [a-control-terminal-hidden-in-place-on-windows-stops-following-resizes](done/a-control-terminal-hidden-in-place-on-windows-stops-following-resizes.md) - A control terminal hidden in place on Windows stops following resizes (closed by the owner on 2026-11-26, not started; it did not ship).
- [a-cs-command-run-from-a-terminal-takes-the-focus-from-it](done/a-cs-command-run-from-a-terminal-takes-the-focus-from-it.md) - A cs command run from a terminal takes the focus from it (moved to v0.136.0 at the GA, not started; the owner took it out of the batch on 2026-11-25).
- [a-find-match-whose-end-precedes-its-start-paints-a-band-across-the-rows-between](done/a-find-match-whose-end-precedes-its-start-paints-a-band-across-the-rows-between.md) - A find match whose end precedes its start paints a band across the rows between (accepted on 2026-11-27; moved to v0.136.0 at the GA; built 2026-11-28).
- [a-ghostty-terminal-on-a-windows-pty-pulls-history-into-the-screen-when-it-grows-taller](done/a-ghostty-terminal-on-a-windows-pty-pulls-history-into-the-screen-when-it-grows-taller.md) - A ghostty terminal on a Windows PTY pulls history into the screen when it grows taller (closed by the owner on 2026-11-26; its client half stays unmerged, and it did not ship).
- [a-held-key-in-a-macos-terminal-opens-the-accent-picker-instead-of-repeating](done/a-held-key-in-a-macos-terminal-opens-the-accent-picker-instead-of-repeating.md) - A held key in a macOS terminal opens the accent picker instead of repeating (closed by the owner on 2026-11-26, not started; it did not ship).
- [a-live-sockets-lossy-recovery-past-a-lost-alternate-screen-exit-drops-the-retained-tail](done/a-live-sockets-lossy-recovery-past-a-lost-alternate-screen-exit-drops-the-retained-tail.md) - A live socket's lossy recovery past a lost alternate-screen exit drops the retained tail (accepted on 2026-11-26 and built on the owner's word of 2026-11-27 with the redial's own case; shipped, its macOS and Chrome readings open).
- [a-local-window-cannot-reload-after-webkits-network-process-crashes](done/a-local-window-cannot-reload-after-webkits-network-process-crashes.md) - A local window cannot reload after WebKit's network process crashes (built in v0.136.0 on 2026-11-28).
- [a-press-beside-a-survey-card-drops-the-keyboard-and-a-survey-body-link-navigates-the-app-away](done/a-press-beside-a-survey-card-drops-the-keyboard-and-a-survey-body-link-navigates-the-app-away.md) - A press beside a survey card drops the keyboard, and a survey body's link navigates the app away (built in v0.136.0 on 2026-11-28).
- [a-queued-message-waits-behind-a-stopped-view-of-an-idle-program-on-macos-and-windows](done/a-queued-message-waits-behind-a-stopped-view-of-an-idle-program-on-macos-and-windows.md) - A queued message waits behind a stopped view of an idle program on macOS and Windows (shipped; acceptance 3 read on the owner's Mac with a real agent, and on Windows by the native test with a real PTY).
- [a-redialed-terminal-keeps-a-dead-programs-modes-and-a-short-ack-wedges-a-view](done/a-redialed-terminal-keeps-a-dead-programs-modes-and-a-short-ack-wedges-a-view.md) - A redialed terminal keeps a dead program's modes, and a short ack wedges a view (shipped: both server halves, the app half and the lost tail's fix; its recorded limits not built).
- [a-survey-over-an-unfocused-pane-takes-tab-and-its-keys](done/a-survey-over-an-unfocused-pane-takes-tab-and-its-keys.md) - A survey over an unfocused pane takes Tab and its keys (shipped; read in WKWebView on the owner's Mac and on WebKitGTK, Tab past media or the embed frame unread).
- [a-tab-walk-lands-in-another-panes-terminal-and-types-into-it-without-making-that-pane-active](done/a-tab-walk-lands-in-another-panes-terminal-and-types-into-it-without-making-that-pane-active.md) - A Tab walk lands in another pane's terminal and types into it without making that pane active (accepted on 2026-11-26; moved to v0.136.0 at the GA; built 2026-11-28).
- [a-terminal-across-a-restart-keeps-a-dead-programs-keyboard-protocol-and-a-lossy-restore-draws-its-ring-over-the-kept-screen](done/a-terminal-across-a-restart-keeps-a-dead-programs-keyboard-protocol-and-a-lossy-restore-draws-its-ring-over-the-kept-screen.md) - A terminal across a restart keeps a dead program's keyboard protocol, and a lossy restore draws its ring over the kept screen (accepted on 2026-11-26 and widened on 2026-11-27; moved to v0.136.0 at the GA, not started).
- [a-youtube-embed-keeps-playing-under-the-screen-lock](done/a-youtube-embed-keeps-playing-under-the-screen-lock.md) - A YouTube embed keeps playing under the screen lock (moved to v0.136.0 at the GA; built 2026-11-28).
- [backlinks-list-the-whole-tree-per-call-and-miss-links-to-unindexed-files-over-the-listing-cap](done/backlinks-list-the-whole-tree-per-call-and-miss-links-to-unindexed-files-over-the-listing-cap.md) - Backlinks list the whole tree per call and miss links to unindexed files over the listing cap (accepted on 2026-11-26; moved to v0.136.0 at the GA; built 2026-11-28).
- [chan-carries-xterm-js-as-a-second-terminal-backend](done/chan-carries-xterm-js-as-a-second-terminal-backend.md) - chan carries xterm.js as a second terminal backend (shipped: the failure card with no fallback, and xterm.js gone but the parity tests' development dependency; the card's module-import case unread in WKWebView).
- [chan-drives-ghostty-web-from-outside-through-its-private-internals](done/chan-drives-ghostty-web-from-outside-through-its-private-internals.md) - chan drives ghostty-web from outside, through its private internals (shipped: the 1.0.2 core, find on the widget and the private-field seal; closed by the owner on 2026-11-26 with nothing carried, the input modernization not built).
- [copy-as-html-the-link-preview-survey-bodies-and-the-table-widget-show-wikilinks-as-typed](done/copy-as-html-the-link-preview-survey-bodies-and-the-table-widget-show-wikilinks-as-typed.md) - Copy as HTML, the link preview, survey bodies and the table widget show wikilinks as typed (built in v0.136.0 on 2026-11-28).
- [host-programs-started-from-the-appimage-get-the-bundles-environment-and-its-cli-searches-the-current-directory-for-libraries](done/host-programs-started-from-the-appimage-get-the-bundles-environment-and-its-cli-searches-the-current-directory-for-libraries.md) - Host programs started from the AppImage get the bundle's environment and its CLI searches the current directory for libraries (closed by the owner at the GA on 2026-11-27; built on `v0132/appenv` and never merged, it did not ship).
- [over-the-listing-cap-a-graph-tab-opened-on-a-file-the-answer-does-not-hold-selects-nothing](done/over-the-listing-cap-a-graph-tab-opened-on-a-file-the-answer-does-not-hold-selects-nothing.md) - Over the listing cap a graph tab opened on a file the answer does not hold selects nothing (accepted on 2026-11-26; moved to v0.136.0 at the GA; built 2026-11-28).
- [the-app-terminal-keeps-write-scaffolding-built-for-xterm-js-and-spreads-its-redial-decision-over-six-sites](done/the-app-terminal-keeps-write-scaffolding-built-for-xterm-js-and-spreads-its-redial-decision-over-six-sites.md) - The app terminal keeps write scaffolding built for xterm.js and spreads its redial decision over six sites (accepted on 2026-11-26 as a next-version cleanup; moved to v0.136.0 at the GA, not started).
- [the-appimages-environment-fixes-are-unread-in-fuse-mode](done/the-appimages-environment-fixes-are-unread-in-fuse-mode.md) - The AppImage's environment fixes are unread in FUSE mode (read in part on 2026-11-28; one defect carried to the owner).
- [the-graph-walks-a-workspace-over-the-listing-cap-three-times-per-load-and-shows-no-folder-layer](done/the-graph-walks-a-workspace-over-the-listing-cap-three-times-per-load-and-shows-no-folder-layer.md) - The graph walks a workspace over the listing cap three times per load and shows no folder layer (shipped; read on the owner's Mac and on WebKitGTK, a case-folding volume unread).
- [the-half-scale-wake-fix-is-unread-on-macos](done/the-half-scale-wake-fix-is-unread-on-macos.md) - The half-scale wake fix is unread on macOS (moved to v0.136.0 at the GA, not started).
- [the-index-status-pill-covers-a-terminal-notices-dismiss-button](done/the-index-status-pill-covers-a-terminal-notices-dismiss-button.md) - The index status pill covers a terminal notice's Dismiss button (closed by the owner at the GA on 2026-11-27; built on `v0132/pillcover` and never merged, it did not ship).
- [the-markdown-sanitizer-keeps-a-style-element-whose-rules-reach-the-whole-app](done/the-markdown-sanitizer-keeps-a-style-element-whose-rules-reach-the-whole-app.md) - The Markdown sanitizer keeps a style element whose rules reach the whole app (accepted on 2026-11-26; moved to v0.136.0 at the GA; built 2026-11-27).
- [the-minimized-window-raise-is-unread-on-windows](done/the-minimized-window-raise-is-unread-on-windows.md) - The minimized-window raise is unread on Windows (closed by the owner at the GA on 2026-11-27, read in part on the Windows VM; it did not ship).
- [the-retired-terminal-ghostty-key-is-accepted-with-a-warning](done/the-retired-terminal-ghostty-key-is-accepted-with-a-warning.md) - The retired terminal.ghostty key is accepted with a warning (moved to v0.136.0 at the GA; built 2026-11-28).
- [the-rich-prompt-says-to-try-again-over-a-terminal-that-has-exited](done/the-rich-prompt-says-to-try-again-over-a-terminal-that-has-exited.md) - The Rich Prompt says to try again over a terminal that has exited (closed by the owner on 2026-11-26; its branch stays unmerged, and it did not ship).
- [the-servers-screen-and-mode-tracker-misses-a-reset-and-control-bytes-inside-a-switch](done/the-servers-screen-and-mode-tracker-misses-a-reset-and-control-bytes-inside-a-switch.md) - The server's screen and mode tracker misses a reset and control bytes inside a switch (accepted on 2026-11-27; moved to v0.136.0 at the GA; built 2026-11-28).
- [the-terminal-regression-browser-checks-red-proofs](done/the-terminal-regression-browser-checks-red-proofs.md) - The terminal regression browser checks' red proofs (closed by the owner on 2026-11-26; the browser red proofs were not read, and it did not ship).
- [the-tls-rows-windows-trust-readings](done/the-tls-rows-windows-trust-readings.md) - The TLS rows' Windows trust readings (moved to v0.136.0 at the GA, its kit ready).
- [the-windows-claims-two-account-and-compatibility-readings](v0.138.0/the-windows-claims-two-account-and-compatibility-readings.md) - The Windows claim's two-account and compatibility readings (read in part on 2026-11-28; the build stage waits for a kit fix).
- [the-workspace-details-command-clears-the-selection-of-the-file-browser-focused-last](done/the-workspace-details-command-clears-the-selection-of-the-file-browser-focused-last.md) - The Workspace details command clears the selection of the file browser focused last, not the tab that shows the details (closed by the owner at the GA on 2026-11-27; built on `v0132/detailsclear` and never merged, it did not ship).

### v0.134.0

Shipped 2026-11-24; see [release-v0.134.0](../release/release-v0.134.0.md). A no-rc release by the owner's word ("ga"): the Ghostty-only work a team built on 2026-11-23 on `v0134/ghostty-ng-int` over `f5657caab`, with `cs tunnel` through the desktop's WireGuard route and a devserver unit fix on top, and then, in one integration session, the team's unmerged widget stack and app migration, the tunnel driver's recovery, `main`, two independent reviews and four fix orders, fast-forwarded into the integration branch `v0134/int`. Under twenty-four rows. None closed as shipped: three shipped in part and carry for the rest (the Ghostty migration, the xterm.js removal and the redial row), one was withdrawn and is in [`done/`](done/), and the twenty-three open rows moved to v0.135.0 on 2026-11-23 ("all other roadmap items will move to next version"). Shipped without a row: `cs tunnel` through the desktop's WireGuard route, a gateway tunnel that keeps running across a network change, the commented lines of a devserver unit, and the home page's background change at the graph part of its tour.

- [a-control-terminal-hidden-in-place-on-windows-stops-following-resizes](done/a-control-terminal-hidden-in-place-on-windows-stops-following-resizes.md) - A control terminal hidden in place on Windows stops following resizes (moved to v0.135.0 on 2026-11-23, not started).
- [a-cs-command-run-from-a-terminal-takes-the-focus-from-it](done/a-cs-command-run-from-a-terminal-takes-the-focus-from-it.md) - A cs command run from a terminal takes the focus from it (moved to v0.135.0 on 2026-11-23, not started).
- [a-ghostty-terminal-on-a-windows-pty-pulls-history-into-the-screen-when-it-grows-taller](done/a-ghostty-terminal-on-a-windows-pty-pulls-history-into-the-screen-when-it-grows-taller.md) - A ghostty terminal on a Windows PTY pulls history into the screen when it grows taller (moved to v0.135.0 on 2026-11-23, partly built).
- [a-held-key-in-a-macos-terminal-opens-the-accent-picker-instead-of-repeating](done/a-held-key-in-a-macos-terminal-opens-the-accent-picker-instead-of-repeating.md) - A held key in a macOS terminal opens the accent picker instead of repeating (moved to v0.135.0 on 2026-11-23, not started).
- [a-queued-message-waits-behind-a-stopped-view-of-an-idle-program-on-macos-and-windows](done/a-queued-message-waits-behind-a-stopped-view-of-an-idle-program-on-macos-and-windows.md) - A queued message waits behind a stopped view of an idle program on macOS and Windows (moved to v0.135.0 on 2026-11-23, not started).
- [a-redialed-terminal-keeps-a-dead-programs-modes-and-a-short-ack-wedges-a-view](done/a-redialed-terminal-keeps-a-dead-programs-modes-and-a-short-ack-wedges-a-view.md) - A redialed terminal keeps a dead program's modes, and a short ack wedges a view (the client half of the short ack shipped; the rest moved to v0.135.0 on 2026-11-23, not started).
- [a-survey-over-an-unfocused-pane-takes-tab-and-its-keys](done/a-survey-over-an-unfocused-pane-takes-tab-and-its-keys.md) - A survey over an unfocused pane takes Tab and its keys (moved to v0.135.0 on 2026-11-23, not started).
- [a-youtube-embed-keeps-playing-under-the-screen-lock](done/a-youtube-embed-keeps-playing-under-the-screen-lock.md) - A YouTube embed keeps playing under the screen lock (moved to v0.135.0 on 2026-11-23, not started).
- [chan-carries-xterm-js-as-a-second-terminal-backend](done/chan-carries-xterm-js-as-a-second-terminal-backend.md) - chan carries xterm.js as a second terminal backend (the key's retirement shipped; the load-failure error UI and the removal of the `@xterm/*` packages moved to v0.135.0 on 2026-11-23).
- [chan-drives-ghostty-web-from-outside-through-its-private-internals](done/chan-drives-ghostty-web-from-outside-through-its-private-internals.md) - chan drives ghostty-web from outside, through its private internals (the pointer, focus, selection, paint, theme, scrollback and find work shipped with its review fixes; the input modernization and the private-field seal moved to v0.135.0 on 2026-11-23).
- [copy-as-html-the-link-preview-survey-bodies-and-the-table-widget-show-wikilinks-as-typed](done/copy-as-html-the-link-preview-survey-bodies-and-the-table-widget-show-wikilinks-as-typed.md) - Copy as HTML, the link preview, survey bodies and the table widget show wikilinks as typed (moved to v0.135.0 on 2026-11-23, partly built).
- [host-programs-started-from-the-appimage-get-the-bundles-environment-and-its-cli-searches-the-current-directory-for-libraries](done/host-programs-started-from-the-appimage-get-the-bundles-environment-and-its-cli-searches-the-current-directory-for-libraries.md) - Host programs started from the AppImage get the bundle's environment and its CLI searches the current directory for libraries (moved to v0.135.0 on 2026-11-23, built and not merged).
- [the-appimages-environment-fixes-are-unread-in-fuse-mode](done/the-appimages-environment-fixes-are-unread-in-fuse-mode.md) - The AppImage's environment fixes are unread in FUSE mode (moved to v0.135.0 on 2026-11-23, not started).
- [the-attach-prelude-re-asserts-every-mouse-mode-a-program-set-where-a-terminal-keeps-only-the-last](done/the-attach-prelude-re-asserts-every-mouse-mode-a-program-set-where-a-terminal-keeps-only-the-last.md) - The attach prelude re-asserts every mouse mode a program set, where a terminal keeps only the last (withdrawn by the owner on 2026-11-23 on the core's mouse-state reading; it did not ship).
- [the-graph-walks-a-workspace-over-the-listing-cap-three-times-per-load-and-shows-no-folder-layer](done/the-graph-walks-a-workspace-over-the-listing-cap-three-times-per-load-and-shows-no-folder-layer.md) - The graph walks a workspace over the listing cap three times per load and shows no folder layer (moved to v0.135.0 on 2026-11-23, not started).
- [the-half-scale-wake-fix-is-unread-on-macos](done/the-half-scale-wake-fix-is-unread-on-macos.md) - The half-scale wake fix is unread on macOS (moved to v0.135.0 on 2026-11-23, not started).
- [the-index-status-pill-covers-a-terminal-notices-dismiss-button](done/the-index-status-pill-covers-a-terminal-notices-dismiss-button.md) - The index status pill covers a terminal notice's Dismiss button (moved to v0.135.0 on 2026-11-23, built and not merged).
- [the-minimized-window-raise-is-unread-on-windows](done/the-minimized-window-raise-is-unread-on-windows.md) - The minimized-window raise is unread on Windows (moved to v0.135.0 on 2026-11-23, read in part).
- [the-retired-terminal-ghostty-key-is-accepted-with-a-warning](done/the-retired-terminal-ghostty-key-is-accepted-with-a-warning.md) - The retired terminal.ghostty key is accepted with a warning (moved to v0.135.0 on 2026-11-23, not started).
- [the-rich-prompt-says-to-try-again-over-a-terminal-that-has-exited](done/the-rich-prompt-says-to-try-again-over-a-terminal-that-has-exited.md) - The Rich Prompt says to try again over a terminal that has exited (moved to v0.135.0 on 2026-11-23, built and not merged).
- [the-terminal-regression-browser-checks-red-proofs](done/the-terminal-regression-browser-checks-red-proofs.md) - The terminal regression browser checks' red proofs (moved to v0.135.0 on 2026-11-23, its kit drafted).
- [the-tls-rows-windows-trust-readings](done/the-tls-rows-windows-trust-readings.md) - The TLS rows' Windows trust readings (moved to v0.135.0 on 2026-11-23, its kit ready).
- [the-windows-claims-two-account-and-compatibility-readings](v0.138.0/the-windows-claims-two-account-and-compatibility-readings.md) - The Windows claim's two-account and compatibility readings (moved to v0.135.0 on 2026-11-23, its kit ready).
- [the-workspace-details-command-clears-the-selection-of-the-file-browser-focused-last](done/the-workspace-details-command-clears-the-selection-of-the-file-browser-focused-last.md) - The Workspace details command clears the selection of the file browser focused last, not the tab that shows the details (moved to v0.135.0 on 2026-11-23, built and not merged).

### v0.133.0

Shipped 2026-11-22; see [release-v0.133.0](../release/release-v0.133.0.md). A no-rc release by the owner's word ("if aur is the only blocker we can move to ga"): twelve `--no-ff` merges into the integration branch `v0133/int` over `main` at `793d86522`, with four roadmap commits between them, under twenty-eight rows. Two lanes the owner started, ui and muse, built six rows on 2026-11-20; the third, carry, never started. Merge sessions then landed the Computers key bar, the card letters, GitHub issue #9 on touch screens, the screen lock's holes, and the fast stream with its wake fix. Eleven shipped and are in [`done/`](done/), six of them with a reading or a question open for the owner. Seventeen moved to v0.134.0 on 2026-11-20 ("the carry items and the current items in v0.133 move to v0.134 roadmap"). Shipped without a row: the fixes to two server tests that failed CI on the integration branch (`v0133/acktest` and `v0133/uploadeof`).

- [a-command-a-muse-agent-prints-across-rows-copies-with-a-line-break-at-each-row](done/a-command-a-muse-agent-prints-across-rows-copies-with-a-line-break-at-each-row.md) - A command a Muse agent prints across rows copies with a line break at each row.
- [a-control-terminal-hidden-in-place-on-windows-stops-following-resizes](done/a-control-terminal-hidden-in-place-on-windows-stops-following-resizes.md) - A control terminal hidden in place on Windows stops following resizes (moved to v0.134.0 on 2026-11-20, not started).
- [a-ghostty-terminal-on-a-windows-pty-pulls-history-into-the-screen-when-it-grows-taller](done/a-ghostty-terminal-on-a-windows-pty-pulls-history-into-the-screen-when-it-grows-taller.md) - A ghostty terminal on a Windows PTY pulls history into the screen when it grows taller (moved to v0.134.0 on 2026-11-20, partly built).
- [a-link-in-a-ghostty-terminal-underlines-on-hover-and-a-click-does-nothing](done/a-link-in-a-ghostty-terminal-underlines-on-hover-and-a-click-does-nothing.md) - A link in a ghostty terminal underlines on hover and a click does nothing (shipped; its WKWebView walk open for the owner).
- [a-row-letter-does-nothing-while-the-card-itself-is-selected](done/a-row-letter-does-nothing-while-the-card-itself-is-selected.md) - A row letter does nothing while the card itself is selected (shipped; its Mac reading open for the owner).
- [a-survey-over-an-unfocused-pane-takes-tab-and-its-keys](done/a-survey-over-an-unfocused-pane-takes-tab-and-its-keys.md) - A survey over an unfocused pane takes Tab and its keys (moved to v0.134.0 on 2026-11-20, not started).
- [a-tap-on-a-touch-screen-cannot-open-a-file-and-landscape-runs-under-the-notch](done/a-tap-on-a-touch-screen-cannot-open-a-file-and-landscape-runs-under-the-notch.md) - A tap on a touch screen cannot open a file, and landscape runs under the notch (shipped; a real phone's reading and closing issue #9 open for the owner).
- [a-terminal-that-falls-behind-a-fast-stream-loses-part-of-it](done/a-terminal-that-falls-behind-a-fast-stream-loses-part-of-it.md) - A terminal that falls behind a fast stream loses part of it (shipped; its WKWebView, machine sleep and gateway readings open for the owner).
- [a-tmux-connections-card-lists-the-buried-terminal-that-ran-it](done/a-tmux-connections-card-lists-the-buried-terminal-that-ran-it.md) - A tmux connection's card lists the buried terminal that ran it.
- [a-tour-part-the-pointer-crossed-stays-lit](done/a-tour-part-the-pointer-crossed-stays-lit.md) - A tour part the pointer crossed stays lit (shipped; a touch scroll's rest and the walk open for the owner).
- [a-held-key-in-a-macos-terminal-opens-the-accent-picker-instead-of-repeating](done/a-held-key-in-a-macos-terminal-opens-the-accent-picker-instead-of-repeating.md) - A held key in a macOS terminal opens the accent picker instead of repeating (accepted on 2026-11-23, not started).
- [a-redialed-terminal-keeps-a-dead-programs-modes-and-a-short-ack-wedges-a-view](done/a-redialed-terminal-keeps-a-dead-programs-modes-and-a-short-ack-wedges-a-view.md) - A redialed terminal keeps a dead program's modes, and a short ack wedges a view (accepted on 2026-11-23, not started).
- [chan-carries-xterm-js-as-a-second-terminal-backend](done/chan-carries-xterm-js-as-a-second-terminal-backend.md) - chan carries xterm.js as a second terminal backend (accepted on 2026-11-23, not started).
- [chan-drives-ghostty-web-from-outside-through-its-private-internals](done/chan-drives-ghostty-web-from-outside-through-its-private-internals.md) - chan drives ghostty-web from outside, through its private internals (moved to v0.134.0 on 2026-11-20, partly built).
- [copy-as-html-the-link-preview-survey-bodies-and-the-table-widget-show-wikilinks-as-typed](done/copy-as-html-the-link-preview-survey-bodies-and-the-table-widget-show-wikilinks-as-typed.md) - Copy as HTML, the link preview, survey bodies and the table widget show wikilinks as typed (moved to v0.134.0 on 2026-11-20, partly built).
- [host-programs-started-from-the-appimage-get-the-bundles-environment-and-its-cli-searches-the-current-directory-for-libraries](done/host-programs-started-from-the-appimage-get-the-bundles-environment-and-its-cli-searches-the-current-directory-for-libraries.md) - Host programs started from the AppImage get the bundle's environment and its CLI searches the current directory for libraries (moved to v0.134.0 on 2026-11-20, built and not merged).
- [messages-queued-for-a-muse-agent-arrive-one-per-turn](done/messages-queued-for-a-muse-agent-arrive-one-per-turn.md) - Messages queued for a Muse agent arrive one per turn.
- [the-appimages-environment-fixes-are-unread-in-fuse-mode](done/the-appimages-environment-fixes-are-unread-in-fuse-mode.md) - The AppImage's environment fixes are unread in FUSE mode (moved to v0.134.0 on 2026-11-20, not started).
- [the-attach-prelude-re-asserts-every-mouse-mode-a-program-set-where-a-terminal-keeps-only-the-last](done/the-attach-prelude-re-asserts-every-mouse-mode-a-program-set-where-a-terminal-keeps-only-the-last.md) - The attach prelude re-asserts every mouse mode a program set, where a terminal keeps only the last (moved to v0.134.0 on 2026-11-20, withdrawn by the owner on 2026-11-23 on the core's mouse-state reading).
- [the-computers-badge-graph-sits-off-centre-and-moves-in-steps](done/the-computers-badge-graph-sits-off-centre-and-moves-in-steps.md) - The Computers badge graph sits off centre and moves in steps.
- [the-computers-keys-move-to-a-bar-at-the-bottom](done/the-computers-keys-move-to-a-bar-at-the-bottom.md) - The Computers keys move to a bar at the bottom.
- [the-graph-walks-a-workspace-over-the-listing-cap-three-times-per-load-and-shows-no-folder-layer](done/the-graph-walks-a-workspace-over-the-listing-cap-three-times-per-load-and-shows-no-folder-layer.md) - The graph walks a workspace over the listing cap three times per load and shows no folder layer (moved to v0.134.0 on 2026-11-20, not started).
- [the-half-scale-wake-fix-is-unread-on-macos](done/the-half-scale-wake-fix-is-unread-on-macos.md) - The half-scale wake fix is unread on macOS (moved to v0.134.0 on 2026-11-20, not started).
- [the-index-status-pill-covers-a-terminal-notices-dismiss-button](done/the-index-status-pill-covers-a-terminal-notices-dismiss-button.md) - The index status pill covers a terminal notice's Dismiss button (moved to v0.134.0 on 2026-11-20, built and not merged).
- [the-minimized-window-raise-is-unread-on-windows](done/the-minimized-window-raise-is-unread-on-windows.md) - The minimized-window raise is unread on Windows (moved to v0.134.0 on 2026-11-20, read in part).
- [the-rich-prompt-says-to-try-again-over-a-terminal-that-has-exited](done/the-rich-prompt-says-to-try-again-over-a-terminal-that-has-exited.md) - The Rich Prompt says to try again over a terminal that has exited (moved to v0.134.0 on 2026-11-20, built and not merged).
- [the-screen-lock-lets-keys-focus-and-viewers-through-to-the-window-under-it](done/the-screen-lock-lets-keys-focus-and-viewers-through-to-the-window-under-it.md) - The screen lock lets keys, focus and viewers through to the window under it (shipped; its WKWebView walk open for the owner).
- [the-terminal-regression-browser-checks-red-proofs](done/the-terminal-regression-browser-checks-red-proofs.md) - The terminal regression browser checks' red proofs (moved to v0.134.0 on 2026-11-20, its kit drafted).
- [the-tls-rows-windows-trust-readings](done/the-tls-rows-windows-trust-readings.md) - The TLS rows' Windows trust readings (moved to v0.134.0 on 2026-11-20, its kit ready).
- [the-windows-claims-two-account-and-compatibility-readings](v0.138.0/the-windows-claims-two-account-and-compatibility-readings.md) - The Windows claim's two-account and compatibility readings (moved to v0.134.0 on 2026-11-20, its kit ready).
- [the-workspace-details-command-clears-the-selection-of-the-file-browser-focused-last](done/the-workspace-details-command-clears-the-selection-of-the-file-browser-focused-last.md) - The Workspace details command clears the selection of the file browser focused last, not the tab that shows the details (moved to v0.134.0 on 2026-11-20, built and not merged).

### v0.132.0

Shipped 2026-11-19; see [release-v0.132.0](../release/release-v0.132.0.md). A no-rc release by the owner's word ("move them and cut"): twenty-six `--no-ff` merges to `0ab2122d7`, twenty-five from twenty-three branches and one of `main` at the v0.131.0 publication record (`0fef0c8c7`, merged as `3b1f6c863`), into the integration branch `v0132/int` over the v0.131.0 release commit `91f2c91e0`, with the integrator's twenty-one roadmap and documents commits and two test and build fixes between them; then the roadmap housekeeping (merged as `b0bf23e9a`), `main` at `6bf78c6a5` (merged as `396b05326`) and the desktop test fix on `v0132/transfer-port` (`a413e0eba`, merged as `1aa93c730`), under twenty-seven rows. Seven Muse seats built until the owner paused the round on 2026-11-18; Opus builders under unanchored Fable readers built the rest. Thirteen shipped and are in [`done/`](done/), the wake fix with its macOS reading carried as a v0.133.0 row. Fourteen moved to v0.133.0: the FUSE-mode AppImage reading and the attach prelude's mouse modes on 2026-11-18, and twelve at the cut on 2026-11-19. Shipped without a row: the manual's connection health pages; the ghostty input handler's test net; the terminal suite's hygiene; the agy seats' Writes paragraph and Paste refactor; the download test server's blocking sockets; the desktop transfer test's port race; and the gateway lock's `ring` line.

- [a-fresh-shell-after-a-dead-full-screen-program-keeps-some-of-its-input-modes](done/a-fresh-shell-after-a-dead-full-screen-program-keeps-some-of-its-input-modes.md) - A fresh shell after a dead full-screen program keeps some of its input modes.
- [a-ghostty-terminal-on-a-windows-pty-pulls-history-into-the-screen-when-it-grows-taller](done/a-ghostty-terminal-on-a-windows-pty-pulls-history-into-the-screen-when-it-grows-taller.md) - A ghostty terminal on a Windows PTY pulls history into the screen when it grows taller (moved to v0.133.0 at the cut on 2026-11-19, its client half not merged and its VM kit unsealed).
- [a-terminal-that-falls-behind-a-fast-stream-loses-part-of-it](done/a-terminal-that-falls-behind-a-fast-stream-loses-part-of-it.md) - A terminal that falls behind a fast stream loses part of it (moved to v0.133.0 at the cut on 2026-11-19, its server stage and client half built and not merged).
- [a-window-on-a-lossy-link-freezes-with-no-sign-until-its-socket-is-retired](done/a-window-on-a-lossy-link-freezes-with-no-sign-until-its-socket-is-retired.md) - A window on a lossy link freezes with no sign until its socket is retired.
- [a-workspace-over-the-listing-cap-locks-its-windows-and-a-deep-graph-freezes-the-page](done/a-workspace-over-the-listing-cap-locks-its-windows-and-a-deep-graph-freezes-the-page.md) - A workspace over the listing cap locks its windows, and a deep graph freezes the page.
- [chan-drives-ghostty-web-from-outside-through-its-private-internals](done/chan-drives-ghostty-web-from-outside-through-its-private-internals.md) - chan drives ghostty-web from outside, through its private internals (part 6's test net shipped; moved to v0.133.0 at the cut on 2026-11-19 with part 4's task 2 stage A built and not merged).
- [connection-health-shows-in-each-window-not-on-its-devservers-computers-badge](done/connection-health-shows-in-each-window-not-on-its-devservers-computers-badge.md) - Connection health shows in each window, not on its devserver's Computers badge.
- [copy-as-html-the-link-preview-survey-bodies-and-the-table-widget-show-wikilinks-as-typed](done/copy-as-html-the-link-preview-survey-bodies-and-the-table-widget-show-wikilinks-as-typed.md) - Copy as HTML, the link preview, survey bodies and the table widget show wikilinks as typed (moved to v0.133.0 at the cut on 2026-11-19, its first stage built and not merged).
- [host-programs-started-from-the-appimage-get-the-bundles-environment-and-its-cli-searches-the-current-directory-for-libraries](done/host-programs-started-from-the-appimage-get-the-bundles-environment-and-its-cli-searches-the-current-directory-for-libraries.md) - Host programs started from the AppImage get the bundle's environment and its CLI searches the current directory for libraries (moved to v0.133.0 at the cut on 2026-11-19, built and not merged).
- [links-to-files-in-a-workspace-over-the-listing-cap-draw-as-missing-in-the-graph](done/links-to-files-in-a-workspace-over-the-listing-cap-draw-as-missing-in-the-graph.md) - Links to files in a workspace over the listing cap drop out of the graph.
- [terminals-come-back-at-half-scale-in-their-old-grid-after-a-sleep-on-macos](done/terminals-come-back-at-half-scale-in-their-old-grid-after-a-sleep-on-macos.md) - Terminals come back at half scale in their old grid after a sleep on macOS (shipped; its macOS reading carried as a v0.133.0 row).
- [the-appimages-environment-fixes-are-unread-in-fuse-mode](done/the-appimages-environment-fixes-are-unread-in-fuse-mode.md) - The AppImage's environment fixes are unread in FUSE mode (moved to v0.133.0 by the owner on 2026-11-18, not started).
- [the-attach-prelude-re-asserts-every-mouse-mode-a-program-set-where-a-terminal-keeps-only-the-last](done/the-attach-prelude-re-asserts-every-mouse-mode-a-program-set-where-a-terminal-keeps-only-the-last.md) - The attach prelude re-asserts every mouse mode a program set, where a terminal keeps only the last (moved to v0.133.0 by the owner on 2026-11-18, not started).
- [the-desktop-makefiles-local-tauri-fallback-fails-on-windows](done/the-desktop-makefiles-local-tauri-fallback-fails-on-windows.md) - The desktop Makefile's local tauri fallback fails on Windows.
- [the-file-browser-menus-paste-lands-in-the-selections-folder-not-the-right-clicked-folder](done/the-file-browser-menus-paste-lands-in-the-selections-folder-not-the-right-clicked-folder.md) - The file browser menu's Paste lands in the selection's folder, not the right-clicked folder.
- [the-graph-tab-cuts-off-root-files-below-the-bottom-edge-in-a-workspace-whose-root-holds-many-entries](done/the-graph-tab-cuts-off-root-files-below-the-bottom-edge-in-a-workspace-whose-root-holds-many-entries.md) - The Graph tab cuts off root files below the bottom edge in a workspace whose root holds many entries.
- [the-index-status-pill-covers-a-terminal-notices-dismiss-button](done/the-index-status-pill-covers-a-terminal-notices-dismiss-button.md) - The index status pill covers a terminal notice's Dismiss button (moved to v0.133.0 at the cut on 2026-11-19, built and not merged).
- [the-launchers-file-commands-lose-their-target-when-the-dock-that-held-it-closes](done/the-launchers-file-commands-lose-their-target-when-the-dock-that-held-it-closes.md) - The launcher's file commands lose their target when the dock that held it closes.
- [the-minimized-window-raise-is-unread-on-windows](done/the-minimized-window-raise-is-unread-on-windows.md) - The minimized-window raise is unread on Windows (moved to v0.133.0 at the cut on 2026-11-19, read in part).
- [the-model-download-trusts-only-bundled-roots](done/the-model-download-trusts-only-bundled-roots.md) - The model download trusts only bundled roots.
- [the-rich-prompt-says-to-try-again-over-a-terminal-that-has-exited](done/the-rich-prompt-says-to-try-again-over-a-terminal-that-has-exited.md) - The Rich Prompt says to try again over a terminal that has exited (moved to v0.133.0 at the cut on 2026-11-19, built and not merged).
- [the-rich-prompt-takes-the-keyboard-from-a-survey-a-dialog-an-overlay-or-the-launcher](done/the-rich-prompt-takes-the-keyboard-from-a-survey-a-dialog-an-overlay-or-the-launcher.md) - The Rich Prompt takes the keyboard from a survey, a dialog, an overlay or the launcher.
- [the-terminal-regression-browser-checks-red-proofs](done/the-terminal-regression-browser-checks-red-proofs.md) - The terminal regression browser checks' red proofs (moved to v0.133.0 at the cut on 2026-11-19, not run).
- [the-tls-rows-windows-trust-readings](done/the-tls-rows-windows-trust-readings.md) - The TLS rows' Windows trust readings (moved to v0.133.0 at the cut on 2026-11-19, not read).
- [the-windows-claims-two-account-and-compatibility-readings](v0.138.0/the-windows-claims-two-account-and-compatibility-readings.md) - The Windows claim's two-account and compatibility readings (moved to v0.133.0 at the cut on 2026-11-19, not read).
- [the-workspace-details-command-clears-the-selection-of-the-file-browser-focused-last](done/the-workspace-details-command-clears-the-selection-of-the-file-browser-focused-last.md) - The Workspace details command clears the selection of the file browser focused last, not the tab that shows the details (moved to v0.133.0 at the cut on 2026-11-19, built and not merged).
- [writers-that-publish-through-tempfile-persist-cannot-replace-an-open-file-on-windows](done/writers-that-publish-through-tempfile-persist-cannot-replace-an-open-file-on-windows.md) - Writers that publish through tempfile's persist cannot replace an open file on Windows.

### v0.131.0

Shipped 2026-11-17; see [release-v0.131.0](../release/release-v0.131.0.md). A no-rc release by the owner's word ("ok let's cut to ga at m3 and move the rest to v0.132"), cut at its third milestone: seventy-four `--no-ff` merges, seventy-two from fifty-three branches, one of `main` at the v0.130.0 tag (`826adee91`, merged as `38e092012`) and one of the v0.130.0 publication record (`9e4e11b03`), into the integration branch `v0131/int` over `v0130/int` at `d0feaf292` (the v0.130.0 tag's parent) and the GitHub documents lane's three commits to `f7457becb`, with the integrator's sixty-six roadmap documents commits and two Nix re-pins between them, under thirty-seven rows. Thirty shipped and are in [`done/`](done/); the PDF text layer, withdrawn by the owner on 2026-11-14, is in `done/` with the gap page fix that shipped under it; and six moved to v0.132.0: the fast stream, the AppImage environment and its FUSE reading at the cut on 2026-11-15, the ghostty-web fork after its part 3 and part 4's first task shipped, the ConPTY row after the session frame's PTY metadata shipped, and the model download's trust row, unmerged, on 2026-11-16. Shipped without a row: the owner's Dashboard Search slide that draws its spine a level at a time, with two bounds from its review; the `systemd-report` source named `app.chan.Devserver`, with the install steps restarting the socket; the Rich Prompt's message for a submission to a disconnected terminal; the site's home page tour of the layers; the GitHub documents; the documentation passes; and the terminal regression tests and the browser suite's own fixes.

- [a-bracketing-submit-override-sends-a-gemini-or-muse-body-uncleaned](done/a-bracketing-submit-override-sends-a-gemini-or-muse-body-uncleaned.md) - A bracketing submit override sends a gemini or muse body uncleaned.
- [a-devserver-close-test-holds-a-tenth-of-the-production-release-budget-and-fails-a-loaded-gate](done/a-devserver-close-test-holds-a-tenth-of-the-production-release-budget-and-fails-a-loaded-gate.md) - A devserver close test holds a tenth of the production release budget and fails a loaded gate.
- [a-diagrams-clicks-land-off-to-the-side-of-the-pointer](done/a-diagrams-clicks-land-off-to-the-side-of-the-pointer.md) - A diagram's clicks land off to the side of the pointer.
- [a-gateway-page-may-delete-a-saved-layout](done/a-gateway-page-may-delete-a-saved-layout.md) - A gateway page may delete a saved layout.
- [a-ghostty-terminal-on-a-windows-pty-pulls-history-into-the-screen-when-it-grows-taller](done/a-ghostty-terminal-on-a-windows-pty-pulls-history-into-the-screen-when-it-grows-taller.md) - A ghostty terminal on a Windows PTY pulls history into the screen when it grows taller (the session frame's PTY metadata shipped; its client half moved to v0.132.0 on 2026-11-16).
- [a-graph-tab-keeps-a-directorys-old-files-after-another-directory-takes-its-name](done/a-graph-tab-keeps-a-directorys-old-files-after-another-directory-takes-its-name.md) - A graph tab keeps a directory's old files after another directory takes its name.
- [a-heading-the-editors-parse-reaches-late-has-no-fold-chevron-until-an-edit](done/a-heading-the-editors-parse-reaches-late-has-no-fold-chevron-until-an-edit.md) - A heading the editor's parse reaches late has no fold chevron until an edit.
- [a-minimized-window-stays-minimized-when-cs-window-open-a-window-lists-focus-or-about-brings-it-back](done/a-minimized-window-stays-minimized-when-cs-window-open-a-window-lists-focus-or-about-brings-it-back.md) - A minimized window stays minimized when cs window open, a window list's Focus or About brings it back.
- [a-reattach-replays-the-normal-screen-into-a-full-screen-program-and-drops-its-mouse-modes](done/a-reattach-replays-the-normal-screen-into-a-full-screen-program-and-drops-its-mouse-modes.md) - A reattach replays the normal screen into a full-screen program and drops its mouse modes.
- [a-reloaded-window-can-come-back-focused-on-another-pane-than-it-saved](done/a-reloaded-window-can-come-back-focused-on-another-pane-than-it-saved.md) - A reloaded window can come back focused on another pane than it saved.
- [a-second-launch-from-a-terminal-gets-no-focus-where-the-window-manager-prevents-focus-stealing](done/a-second-launch-from-a-terminal-gets-no-focus-where-the-window-manager-prevents-focus-stealing.md) - A second launch from a terminal gets no focus where the window manager prevents focus stealing.
- [a-stale-workspace-read-reverts-a-preference-the-user-just-set](done/a-stale-workspace-read-reverts-a-preference-the-user-just-set.md) - A stale workspace read reverts a preference the user just set.
- [a-terminal-that-falls-behind-a-fast-stream-loses-part-of-it](done/a-terminal-that-falls-behind-a-fast-stream-loses-part-of-it.md) - A terminal that falls behind a fast stream loses part of it (moved to v0.132.0 at the cut on 2026-11-15, its server stage built and not merged).
- [a-terminals-survey-takes-the-keyboard-from-another-pane](done/a-terminals-survey-takes-the-keyboard-from-another-pane.md) - A terminal's survey takes the keyboard from another pane.
- [a-warm-chan-term-launch-opens-its-window-without-chan-coming-forward-on-macos](done/a-warm-chan-term-launch-opens-its-window-without-chan-coming-forward-on-macos.md) - A warm chan-term launch opens its window without Chan coming forward on macOS.
- [a-window-that-edits-a-shortcut-erases-the-shortcuts-another-window-saved](done/a-window-that-edits-a-shortcut-erases-the-shortcuts-another-window-saved.md) - A window that edits a shortcut erases the shortcuts another window saved.
- [an-accessibility-press-on-a-tab-also-closes-it](done/an-accessibility-press-on-a-tab-also-closes-it.md) - An accessibility press on a tab also closes it.
- [an-exported-pdf-holds-each-page-as-one-image-with-no-text-to-select-or-search](done/an-exported-pdf-holds-each-page-as-one-image-with-no-text-to-select-or-search.md) - An exported PDF holds each page as one image, with no text to select or search (withdrawn by the owner on 2026-11-14; its gap page fix shipped).
- [chan-drives-ghostty-web-from-outside-through-its-private-internals](done/chan-drives-ghostty-web-from-outside-through-its-private-internals.md) - chan drives ghostty-web from outside, through its private internals (part 3 and part 4's first task shipped; carried to v0.132.0 for part 4's tasks 2 to 6 and parts 5 and 6).
- [cs-terminal-team-load-script-overwrites-a-hand-edited-team-config](done/cs-terminal-team-load-script-overwrites-a-hand-edited-team-config.md) - cs terminal team load --script overwrites a hand-edited team config.
- [cs-window-new-prints-an-id-the-window-verbs-refuse](done/cs-window-new-prints-an-id-the-window-verbs-refuse.md) - cs window new prints an id the window verbs refuse.
- [cs-window-new-returns-before-the-window-can-take-commands](done/cs-window-new-returns-before-the-window-can-take-commands.md) - cs window new returns before the window can take commands.
- [directory-downloads-and-copies-carry-chans-write-temporaries](done/directory-downloads-and-copies-carry-chans-write-temporaries.md) - Directory downloads and copies carry chan's write temporaries.
- [host-programs-started-from-the-appimage-get-the-bundles-environment-and-its-cli-searches-the-current-directory-for-libraries](done/host-programs-started-from-the-appimage-get-the-bundles-environment-and-its-cli-searches-the-current-directory-for-libraries.md) - Host programs started from the AppImage get the bundle's environment and its CLI searches the current directory for libraries (moved to v0.132.0 at the cut on 2026-11-15, built in part and not merged).
- [one-timed-out-directory-read-fails-a-graph-tabs-first-load](done/one-timed-out-directory-read-fails-a-graph-tabs-first-load.md) - One timed-out directory read fails a graph tab's first load.
- [slides-and-pdf-export-show-wikilinks-as-raw-text](done/slides-and-pdf-export-show-wikilinks-as-raw-text.md) - Slides and PDF export show wikilinks as raw text.
- [the-appimages-environment-fixes-are-unread-in-fuse-mode](done/the-appimages-environment-fixes-are-unread-in-fuse-mode.md) - The AppImage's environment fixes are unread in FUSE mode (moved to v0.132.0 at the cut on 2026-11-15 with the environment row, not started).
- [the-clis-self-update-trusts-only-reqwests-bundled-roots](done/the-clis-self-update-trusts-only-reqwests-bundled-roots.md) - The CLI's self-update trusts only reqwest's bundled roots.
- [the-file-browsers-new-and-paste-rows-and-the-launchers-commands-choose-different-folders](done/the-file-browsers-new-and-paste-rows-and-the-launchers-commands-choose-different-folders.md) - The file browser's New and Paste rows and the launcher's commands of those titles choose different folders.
- [the-gateways-authorization-page-says-this-computer](done/the-gateways-authorization-page-says-this-computer.md) - The gateway's authorization page says "this computer".
- [the-launchers-file-commands-act-on-the-file-browser-focused-last-not-the-tab-just-made-active](done/the-launchers-file-commands-act-on-the-file-browser-focused-last-not-the-tab-just-made-active.md) - The launcher's file commands act on the file browser focused last, not the tab just made active.
- [the-model-download-trusts-only-bundled-roots](done/the-model-download-trusts-only-bundled-roots.md) - The model download trusts only bundled roots (built and moved to v0.132.0 on 2026-11-16, unmerged; shipped in v0.132.0).
- [the-team-dialogs-load-rewrites-a-hand-edited-config](done/the-team-dialogs-load-rewrites-a-hand-edited-config.md) - The team dialog's Load rewrites a hand-edited config.
- [the-window-stalls-for-seconds-while-a-large-workspaces-graph-streams-in](done/the-window-stalls-for-seconds-while-a-large-workspaces-graph-streams-in.md) - The window stalls for seconds while a large workspace's graph streams in.
- [the-windows-claim-is-a-name-another-account-can-hold](done/the-windows-claim-is-a-name-another-account-can-hold.md) - The Windows claim is a name another account can hold.
- [the-windows-target-clippy-of-chan-desktops-whole-dependency-graph-is-red-in-the-chan-crate](done/the-windows-target-clippy-of-chan-desktops-whole-dependency-graph-is-red-in-the-chan-crate.md) - The Windows-target clippy of chan-desktop's whole dependency graph is red in the chan crate.
- [typing-into-a-ghostty-terminal-leaves-a-scrolled-back-view-where-it-is](done/typing-into-a-ghostty-terminal-leaves-a-scrolled-back-view-where-it-is.md) - Typing into a ghostty terminal leaves a scrolled-back view where it is.

### v0.130.0

Shipped 2026-11-14; see [release-v0.130.0](../release/release-v0.130.0.md). A no-rc release by the owner's word ("the ones pending we move to v0.131 and once the ones inflight complete we move to ga/tag"): sixteen `--no-ff` merges, fourteen from twelve branches and two of `main`, into the integration branch `v0130/int` over `main` at `8f427abce` (the v0.129.0 tag and the systemd-report row), with the integrator's thirteen documents commits between them, under fourteen rows; nine shipped and are in [`done/`](done/), and the five not started moved to v0.131.0 on 2026-11-14. The manual, rewritten as short pages with the product changes the owner ordered in that lane, and two fixes from its follow-ups shipped without a row.

- [a-ghostty-terminal-leaves-a-pure-black-background-unpainted](done/a-ghostty-terminal-leaves-a-pure-black-background-unpainted.md) - A ghostty terminal leaves a pure black background unpainted.
- [a-ghostty-terminal-on-a-windows-pty-pulls-history-into-the-screen-when-it-grows-taller](done/a-ghostty-terminal-on-a-windows-pty-pulls-history-into-the-screen-when-it-grows-taller.md) - A ghostty terminal on a Windows PTY pulls history into the screen when it grows taller (moved to v0.131.0 on 2026-11-14, not started).
- [a-ghostty-terminal-opening-in-a-background-pane-takes-the-keyboard-for-a-moment](done/a-ghostty-terminal-opening-in-a-background-pane-takes-the-keyboard-for-a-moment.md) - A ghostty terminal opening in a background pane takes the keyboard for a moment.
- [a-pane-keeps-its-margin-and-rounded-corners-on-the-windows-own-edges](done/a-pane-keeps-its-margin-and-rounded-corners-on-the-windows-own-edges.md) - A pane keeps its margin and rounded corners on the window's own edges.
- [a-pasted-or-delivered-text-holding-esc-201-ends-its-bracketed-paste-early](done/a-pasted-or-delivered-text-holding-esc-201-ends-its-bracketed-paste-early.md) - A pasted or delivered text holding `ESC[201~` ends its bracketed paste early.
- [a-standalone-terminal-window-loads-no-saved-shortcut-overrides](done/a-standalone-terminal-window-loads-no-saved-shortcut-overrides.md) - A standalone terminal window loads no saved shortcut overrides.
- [a-terminal-that-falls-behind-a-fast-stream-loses-part-of-it](done/a-terminal-that-falls-behind-a-fast-stream-loses-part-of-it.md) - A terminal that falls behind a fast stream loses part of it (moved to v0.131.0 on 2026-11-14, not started).
- [every-underline-style-in-a-ghostty-terminal-draws-one-straight-line](done/every-underline-style-in-a-ghostty-terminal-draws-one-straight-line.md) - Every underline style in a ghostty terminal draws one straight line.
- [host-programs-started-from-the-appimage-get-the-bundles-environment-and-its-cli-searches-the-current-directory-for-libraries](done/host-programs-started-from-the-appimage-get-the-bundles-environment-and-its-cli-searches-the-current-directory-for-libraries.md) - Host programs started from the AppImage get the bundle's environment and its CLI searches the current directory for libraries (moved to v0.131.0 on 2026-11-14, not started).
- [moving-pane-focus-to-a-file-browser-leaves-the-keyboard-in-the-terminal](done/moving-pane-focus-to-a-file-browser-leaves-the-keyboard-in-the-terminal.md) - Moving pane focus to a file browser leaves the keyboard in the terminal.
- [selected-text-in-a-ghostty-terminal-loses-its-colour-to-a-fixed-dark-grey](done/selected-text-in-a-ghostty-terminal-loses-its-colour-to-a-fixed-dark-grey.md) - Selected text in a ghostty terminal loses its colour to a fixed dark grey.
- [systemd-report-cannot-read-the-devservers-metrics](done/systemd-report-cannot-read-the-devservers-metrics.md) - systemd-report cannot read the devserver's metrics.
- [the-windows-claim-is-a-name-another-account-can-hold](done/the-windows-claim-is-a-name-another-account-can-hold.md) - The Windows claim is a name another account can hold (moved to v0.131.0 on 2026-11-14, not started).
- [typing-into-a-ghostty-terminal-leaves-a-scrolled-back-view-where-it-is](done/typing-into-a-ghostty-terminal-leaves-a-scrolled-back-view-where-it-is.md) - Typing into a ghostty terminal leaves a scrolled-back view where it is (moved to v0.131.0 on 2026-11-14, not started).

### v0.129.0

Shipped 2026-11-13; see [release-v0.129.0](../release/release-v0.129.0.md). A no-rc release by the owner's word ("let's go"): twenty-eight `--no-ff` merges from seventeen branches into the integration branch `v0129/int` over `main` at `8ded1bda9` (the v0.128.0 tag), with a merge of `main` for the v0.128.0 record (`8b7a54f18`), documents commits and one fix between them, under five rows; four shipped and are in [`done/`](done/), the raise row with its hidden-app case fixed the day the owner's Mac walk found it. The fifth, the ghostty-web fork, shipped its part 2, re-seating the core, and moves to v0.130.0 for parts 3 to 6. Two of the owner's requests shipped without a row, a remote window's title led by an up arrow and the tmux titles, and so did the Arch snapshot downgrade the v0.128.0 record promised as this release's first merge, which came in near its end.

- [chan-drives-ghostty-web-from-outside-through-its-private-internals](done/chan-drives-ghostty-web-from-outside-through-its-private-internals.md) - chan drives ghostty-web from outside, through its private internals (part 2, re-seating the core, shipped; carried to v0.130.0 for parts 3 to 6).
- [coming-forward-to-a-minimized-window-may-not-activate-the-app](done/coming-forward-to-a-minimized-window-may-not-activate-the-app.md) - Coming forward to a minimized window may not activate the app.
- [the-command-launcher-is-one-flat-list-behind-dead-keys](done/the-command-launcher-is-one-flat-list-behind-dead-keys.md) - The command launcher is one flat list behind dead keys, and an action has up to five names across the deck, the menus and Settings.
- [the-default-terminal-is-chan-desktop-under-flags-of-its-own](done/the-default-terminal-is-chan-desktop-under-flags-of-its-own.md) - The default terminal is chan-desktop under flags of its own.
- [the-graph-tab-draws-a-different-graph-for-each-way-it-is-opened](done/the-graph-tab-draws-a-different-graph-for-each-way-it-is-opened.md) - The graph tab draws a different graph for each way it is opened.

### v0.128.0

Shipped 2026-11-12; see [release-v0.128.0](../release/release-v0.128.0.md). A no-rc release by the owner's word ("let's carry on and release, ga and tag"): seventy-three `--no-ff` merges from fifty-one branches into the integration branch `v0128/int` over `main` at `8e41a9264` (the v0.127.0 record `fcb9388c8` and the owner's Dashboard slides row), with the lead's documents commits and two Nix re-pins between them, under thirty-two rows, thirty shipped; those rows are in [`done/`](done/). The thirty-first, the ghostty-web fork, shipped its part 1, the import, and moves to v0.129.0 for parts 2 to 6; the thirty-second, coming forward to a minimized window, was not started and moves to v0.129.0 with its first step, the owner's reading on macOS.

- [a-chan-window-comes-back-as-traffic-lights-alone-after-a-display-sleep-and-a-space-switch-on-macos](done/a-chan-window-comes-back-as-traffic-lights-alone-after-a-display-sleep-and-a-space-switch-on-macos.md) - A chan window comes back as traffic lights alone after a display sleep and a Space switch on macOS.
- [a-desktop-reaches-every-proxy-node-through-one-wireguard-ingress](done/a-desktop-reaches-every-proxy-node-through-one-wireguard-ingress.md) - A desktop reaches every proxy node through one WireGuard ingress.
- [a-desktop-uploads-cancel-and-error-paths-leave-traces-and-name-local-paths](done/a-desktop-uploads-cancel-and-error-paths-leave-traces-and-name-local-paths.md) - A desktop upload's cancel and error paths leave traces and name local paths.
- [a-file-dropped-on-the-linux-desktop-hands-the-page-a-uri-not-a-file](done/a-file-dropped-on-the-linux-desktop-hands-the-page-a-uri-not-a-file.md) - A file dropped on the Linux desktop hands the page a URI, not a file.
- [a-ghostty-find-frame-runs-long-while-output-streams-at-the-largest-scrollback](done/a-ghostty-find-frame-runs-long-while-output-streams-at-the-largest-scrollback.md) - A ghostty find frame runs long while output streams at the largest scrollback.
- [a-ghostty-find-loses-its-match-on-a-resize](done/a-ghostty-find-loses-its-match-on-a-resize.md) - A ghostty find loses its match on a resize.
- [a-ghostty-terminal-keeps-its-old-colours-after-a-theme-switch](done/a-ghostty-terminal-keeps-its-old-colours-after-a-theme-switch.md) - A ghostty terminal keeps its old colours after a theme switch.
- [a-launch-beside-a-desktop-that-does-not-answer-shows-nothing](done/a-launch-beside-a-desktop-that-does-not-answer-shows-nothing.md) - A launch beside a desktop that does not answer shows nothing.
- [a-local-close-outlasts-its-cli-reply-window](done/a-local-close-outlasts-its-cli-reply-window.md) - A local close outlasts its CLI reply window.
- [an-image-pasted-by-chord-into-the-editor-on-the-linux-desktop-lands-nothing](done/an-image-pasted-by-chord-into-the-editor-on-the-linux-desktop-lands-nothing.md) - An image pasted by chord into the editor on the Linux desktop lands nothing.
- [a-save-that-meets-its-file-gone-opens-the-external-edit-dialog](done/a-save-that-meets-its-file-gone-opens-the-external-edit-dialog.md) - A save that meets its file gone opens the external edit dialog.
- [a-tmux-connections-windows-are-missing-from-their-machines-card](done/a-tmux-connections-windows-are-missing-from-their-machines-card.md) - A tmux connection's windows are missing from their machine's card.
- [a-used-tokens-cut-is-lost-when-the-client-hangs-up-before-the-spawn](done/a-used-tokens-cut-is-lost-when-the-client-hangs-up-before-the-spawn.md) - A used token's cut is lost when the client hangs up between the commit and the spawn.
- [basic-flows-break-with-no-end-to-end-check-to-catch-them](done/basic-flows-break-with-no-end-to-end-check-to-catch-them.md) - Basic flows break with no end-to-end check to catch them.
- [chan-cannot-be-opened-as-a-file-browser-or-markdown-editor](done/chan-cannot-be-opened-as-a-file-browser-or-markdown-editor.md) - chan cannot be opened as a file browser or Markdown editor.
- [chan-drives-ghostty-web-from-outside-through-its-private-internals](done/chan-drives-ghostty-web-from-outside-through-its-private-internals.md) - chan drives ghostty-web from outside, through its private internals (part 1, the fork, shipped; carried to v0.129.0 for parts 2 to 6).
- [coming-forward-to-a-minimized-window-may-not-activate-the-app](done/coming-forward-to-a-minimized-window-may-not-activate-the-app.md) - Coming forward to a minimized window may not activate the app (carried to v0.129.0, not started).
- [copying-a-wrapped-command-from-a-ghostty-terminal-pastes-it-broken](done/copying-a-wrapped-command-from-a-ghostty-terminal-pastes-it-broken.md) - Copying a wrapped command from a ghostty terminal pastes it broken.
- [ghostty-sends-a-pasted-line-break-as-lf](done/ghostty-sends-a-pasted-line-break-as-lf.md) - ghostty sends a pasted line break as LF where xterm.js sends CR.
- [make-clean-leaves-the-gateways-node-modules-and-the-build-tools-behind](done/make-clean-leaves-the-gateways-node-modules-and-the-build-tools-behind.md) - make clean leaves the gateway's node_modules and the build tools behind.
- [moving-a-tmux-window-to-another-index-may-close-its-chan-window](done/moving-a-tmux-window-to-another-index-may-close-its-chan-window.md) - Moving a tmux window to another index may close its chan window.
- [new-window-in-a-devservers-tmux-window-opens-a-plain-window](done/new-window-in-a-devservers-tmux-window-opens-a-plain-window.md) - New Window in a devserver's tmux window opens a plain window.
- [small-findings-of-the-v0127-second-reading-are-still-open](done/small-findings-of-the-v0127-second-reading-are-still-open.md) - Small findings of the v0.127.0 second reading are still open.
- [some-tests-still-go-red-under-the-heaviest-cpu-load](done/some-tests-still-go-red-under-the-heaviest-cpu-load.md) - Some tests still go red under the heaviest CPU load.
- [the-clis-local-devserver-calls-go-through-a-proxy](done/the-clis-local-devserver-calls-go-through-a-proxy.md) - The CLI's local devserver calls go through a proxy.
- [the-dashboards-about-workspace-and-search-slides-sit-at-the-top-of-a-large-tab](done/the-dashboards-about-workspace-and-search-slides-sit-at-the-top-of-a-large-tab.md) - The Dashboard's About, Workspace and Search slides sit at the top of a large tab.
- [the-pane-tree-does-not-show-what-a-terminal-is-running](done/the-pane-tree-does-not-show-what-a-terminal-is-running.md) - The pane tree does not show what a terminal is running.
- [the-rust-tls-clients-ignore-the-systems-ca-store](done/the-rust-tls-clients-ignore-the-systems-ca-store.md) - The Rust TLS clients ignore the system's CA store.
- [the-tag-scoped-graph-never-refits-its-nodes](done/the-tag-scoped-graph-never-refits-its-nodes.md) - The tag-scoped graph never refits its nodes.
- [the-unused-token-test-reads-its-counters-before-a-cut-could-run](done/the-unused-token-test-reads-its-counters-before-a-cut-could-run.md) - The unused-token test reads its counters before a wrongly started cut could run.
- [the-windows-handoff-pipe-takes-clients-early-and-collides-across-accounts](done/the-windows-handoff-pipe-takes-clients-early-and-collides-across-accounts.md) - The Windows handoff pipe takes clients before it is served and collides across like-named accounts.
- [the-window-title-moves-back-into-the-title-bar](done/the-window-title-moves-back-into-the-title-bar.md) - The window title moves back into the title bar in title-bar-tabs mode and reads like a devserver's.

### v0.127.0

Shipped 2026-11-10; see [release-v0.127.0](../release/release-v0.127.0.md). A no-rc release by the owner's word ("if these all work (including the Window menu fixes), and no items pending any decision, we should mark this as ga v127"): twenty-nine `--no-ff` merges from twenty-six branches into the integration branch `v0127/int` over the v0.126.0 release commit `028f179b7`, with the lead's documents commits between them, under sixteen rows, fifteen shipped; the rows are in [`done/`](done/). The sixteenth, the wake-visibility reading, was closed by the owner without its reading or a fix, and nothing shipped for it.

- [a-computers-label-on-a-tmux-window-lasts-until-tmux-renames-it](done/a-computers-label-on-a-tmux-window-lasts-until-tmux-renames-it.md) - A Computers label on a tmux window lasts until tmux renames it.
- [a-desktop-uploads-transfer-row-reads-uploading-upload](done/a-desktop-uploads-transfer-row-reads-uploading-upload.md) - A desktop upload's transfer row reads "Uploading Upload".
- [a-pat-minted-by-the-redeem-is-orphaned-when-the-desktop-refuses-the-answer](done/a-pat-minted-by-the-redeem-is-orphaned-when-the-desktop-refuses-the-answer.md) - A PAT minted by the redeem is orphaned when the desktop refuses the answer.
- [a-running-chan-shows-no-live-process-metrics](done/a-running-chan-shows-no-live-process-metrics.md) - A running chan shows no live process metrics.
- [a-second-desktop-launch-runs-beside-the-first](done/a-second-desktop-launch-runs-beside-the-first.md) - A second desktop launch runs beside the first.
- [a-second-reading-of-the-releases-merged-code-finds-small-defects](done/a-second-reading-of-the-releases-merged-code-finds-small-defects.md) - A second reading of the release's merged code finds small defects.
- [a-shared-devservers-root-link-refuses-the-people-it-is-shared-with](done/a-shared-devservers-root-link-refuses-the-people-it-is-shared-with.md) - A shared devserver's root link refuses the people it is shared with.
- [a-tmux-windows-title-bar-is-empty-when-tabs-sit-in-it](done/a-tmux-windows-title-bar-is-empty-when-tabs-sit-in-it.md) - A tmux window's title bar is empty when tabs sit in it.
- [a-window-with-tabs-in-its-title-bar-shows-its-name-nowhere](done/a-window-with-tabs-in-its-title-bar-shows-its-name-nowhere.md) - A window with tabs in its title bar shows its name nowhere.
- [every-pane-of-a-tmux-window-takes-the-active-panes-name](done/every-pane-of-a-tmux-window-takes-the-active-panes-name.md) - Every pane of a tmux window takes the active pane's name.
- [no-ci-job-runs-the-gateway-packaging-and-roles-suites](done/no-ci-job-runs-the-gateway-packaging-and-roles-suites.md) - No CI job runs the gateway packaging and roles suites.
- [the-dashboards-metrics-slide-sits-at-the-top-left-of-a-wide-window](done/the-dashboards-metrics-slide-sits-at-the-top-left-of-a-wide-window.md) - The Dashboard's Metrics slide sits at the top left of a wide window.
- [the-ghostty-terminals-run-on-a-pre-1-0-libghostty-vt-build](done/the-ghostty-terminals-run-on-a-pre-1-0-libghostty-vt-build.md) - The ghostty terminals run on a pre-1.0 libghostty-vt build.
- [the-macos-window-menu-piles-up-stale-sections](done/the-macos-window-menu-piles-up-stale-sections.md) - The macOS Window menu piles up stale sections.
- [the-terminal-tab-assumes-wkwebview-fires-no-visibilitychange-across-a-sleep](done/the-terminal-tab-assumes-wkwebview-fires-no-visibilitychange-across-a-sleep.md) - The terminal tab assumes WKWebView fires no visibilitychange across a sleep (closed without a change).
- [time-bound-tests-go-red-on-a-loaded-host](done/time-bound-tests-go-red-on-a-loaded-host.md) - Time-bound tests go red on a loaded host.

### v0.126.0

Shipped 2026-11-08; see [release-v0.126.0](../release/release-v0.126.0.md). A no-rc release by the owner's word ("GA from here, if all green"): twelve `--no-ff` merges of reviewed tips from thirteen branches into the integration branch `v0126/int` over `main` at the v0.125.0 record `fa08475b3`, with the lead's five documents commits and one composition fix, under thirteen rows, twelve shipped; those rows are in [`done/`](done/). The thirteenth, the wake-visibility reading, moves to v0.127.0 with its procedure shipped.

- [a-windows-tabs-sit-below-the-title-bar-on-macos](done/a-windows-tabs-sit-below-the-title-bar-on-macos.md) - A window's tabs sit below the title bar on macOS.
- [a-windows-tabs-sit-below-the-title-bar-on-windows](done/a-windows-tabs-sit-below-the-title-bar-on-windows.md) - A window's tabs sit below the title bar on Windows.
- [chan-close-reports-a-standalone-serve-closed-while-it-keeps-running](done/chan-close-reports-a-standalone-serve-closed-while-it-keeps-running.md) - chan close reports a standalone serve closed while it keeps running.
- [chan-serve-help-names-cmd-p-as-team-work](done/chan-serve-help-names-cmd-p-as-team-work.md) - chan serve --help names Cmd+P as Team Work.
- [configure-sh-points-the-admin-cli-at-identitys-public-port](done/configure-sh-points-the-admin-cli-at-identitys-public-port.md) - configure.sh points the admin CLI at identity's public port.
- [the-account-pages-devserver-hint-gives-a-tunnel-command-without-its-url](done/the-account-pages-devserver-hint-gives-a-tunnel-command-without-its-url.md) - The account page's devserver hint gives a tunnel command without its URL.
- [the-computers-screen-forgets-its-badge-on-a-reload-and-does-not-mark-this-window](done/the-computers-screen-forgets-its-badge-on-a-reload-and-does-not-mark-this-window.md) - The Computers screen forgets its badge on a reload and does not mark this window.
- [the-computers-screen-shows-every-address-and-token-while-the-screen-is-shared](done/the-computers-screen-shows-every-address-and-token-while-the-screen-is-shared.md) - The Computers screen shows every address and token while the screen is shared.
- [the-gateway-setup-defaults-name-the-maintainers-deployment](done/the-gateway-setup-defaults-name-the-maintainers-deployment.md) - The gateway setup defaults name the maintainer's deployment.
- [the-launcher-chord-does-nothing-over-a-reconnecting-window](done/the-launcher-chord-does-nothing-over-a-reconnecting-window.md) - The launcher chord does nothing over a reconnecting window.
- [the-manual-and-design-docs-describe-behavior-chan-does-not-have](done/the-manual-and-design-docs-describe-behavior-chan-does-not-have.md) - The manual and design docs describe behavior chan does not have.
- [the-windows-kernel-suite-reads-the-rustup-targets-outside-the-checkout](done/the-windows-kernel-suite-reads-the-rustup-targets-outside-the-checkout.md) - The Windows kernel suite reads the rustup targets outside the checkout.

### v0.125.0

Shipped 2026-11-07; see [release-v0.125.0](../release/release-v0.125.0.md). A three-candidate release by the owner's word: twenty-nine `--no-ff` merges of verified tips from nineteen branches into the integration branch `v0125/int` over `main` at the v0.124.0 tag `279ce66f8`, under sixteen rows, all shipped; those rows are in [`done/`](done/). One fix shipped with no row of its own: two test-only repairs of the chan-wireguard resolution tests.

- [a-right-click-on-the-pane-strips-empty-stretch-leaves-focus-on-the-body](done/a-right-click-on-the-pane-strips-empty-stretch-leaves-focus-on-the-body.md) - A right-click on the pane strip's empty stretch leaves focus on the body.
- [a-wireguard-file-set-after-start-waits-for-a-restart](done/a-wireguard-file-set-after-start-waits-for-a-restart.md) - A WireGuard file set after start waits for a restart.
- [a-wireguard-handshake-that-expires-logs-at-error](done/a-wireguard-handshake-that-expires-logs-at-error.md) - A WireGuard handshake that expires logs at ERROR.
- [a-wrong-wireguard-peer-key-reads-as-a-generic-gateway-discovery-error](done/a-wrong-wireguard-peer-key-reads-as-a-generic-gateway-discovery-error.md) - A wrong WireGuard peer key reads as a generic gateway discovery error.
- [chans-homebrew-packages-move-from-fiorix-chan-to-fiorix-tap](done/chans-homebrew-packages-move-from-fiorix-chan-to-fiorix-tap.md) - chan's Homebrew packages move from fiorix/chan to fiorix/tap.
- [cmd-c-does-not-copy-selected-text-in-a-terminal-survey](done/cmd-c-does-not-copy-selected-text-in-a-terminal-survey.md) - Cmd+C does not copy selected text in a terminal survey.
- [the-add-gateway-form-enrolls-a-wireguard-key-with-the-gateway-at-sign-in](done/the-add-gateway-form-enrolls-a-wireguard-key-with-the-gateway-at-sign-in.md) - The Add Gateway form enrolls a WireGuard key with the gateway at sign-in.
- [the-gateway-identity-role-cannot-take-the-row-locks-pat-minting-holds](done/the-gateway-identity-role-cannot-take-the-row-locks-pat-minting-holds.md) - The gateway identity role cannot take the row locks PAT minting holds.
- [the-graph-tab-menu-and-the-inspector-action-pill-take-escape-in-the-bubble-phase](done/the-graph-tab-menu-and-the-inspector-action-pill-take-escape-in-the-bubble-phase.md) - The graph tab menu and the inspector action pill take Escape in the bubble phase.
- [the-ppa-has-built-no-binaries-since-v0116-because-a-dependency-needs-rust-195](done/the-ppa-has-built-no-binaries-since-v0116-because-a-dependency-needs-rust-195.md) - The PPA has built no binaries since v0.116.0 because a dependency needs Rust 1.95.
- [the-sdme-build-drivers-rootfs-checks-race-their-own-listing-under-pipefail](done/the-sdme-build-drivers-rootfs-checks-race-their-own-listing-under-pipefail.md) - The sdme build drivers' rootfs checks race their own listing under pipefail.
- [the-windows-uninstaller-leaves-chans-shims-path-entry-and-state-behind](done/the-windows-uninstaller-leaves-chans-shims-path-entry-and-state-behind.md) - The Windows uninstaller leaves chan's shims, Path entry and state behind.
- [the-wireguard-endpoint-rules-probes-miss-a-late-cutover-and-churn-on-a-rotating-name](done/the-wireguard-endpoint-rules-probes-miss-a-late-cutover-and-churn-on-a-rotating-name.md) - The WireGuard endpoint rule's probes miss a late cutover and churn on a rotating name.
- [two-wireguard-e2e-suites-reach-past-their-isolation](done/two-wireguard-e2e-suites-reach-past-their-isolation.md) - Two WireGuard e2e suites reach past their isolation.
- [webview2-shows-edges-504-page-after-30-s-on-a-dead-wireguard-tunnel](done/webview2-shows-edges-504-page-after-30-s-on-a-dead-wireguard-tunnel.md) - WebView2 shows Edge's 504 page after 30 s on a dead WireGuard tunnel.
- [windows-come-back-see-through-after-a-display-sleep](done/windows-come-back-see-through-after-a-display-sleep.md) - Windows come back see-through after a display sleep.

### v0.124.0

Shipped 2026-11-05; see [release-v0.124.0](../release/release-v0.124.0.md). A no-rc release by the owner's decision: seventeen `--no-ff` merges of verified tips from fourteen branches (a fifteenth, the pane centre drop, through the menus branch) into the round's integration branch `v0124/int` over `main` at `720b543c0`, under fifteen rows, all shipped; those rows are in [`done/`](done/). None was in the Active table before the GA: the round tracked its work in the lead's notes and in work orders under `dev/`, and each row was written at the cut from them. The WireGuard endpoint resolution, found by reading the WireGuard branch before it shipped, is part of that row rather than one of its own.

- [a-command-launcher-run-that-opens-nothing-leaves-the-terminal-deaf](done/a-command-launcher-run-that-opens-nothing-leaves-the-terminal-deaf.md) - A command launcher run that opens nothing leaves the terminal deaf.
- [a-ghostty-terminal-comes-back-blank-after-its-window-sits-off-screen](done/a-ghostty-terminal-comes-back-blank-after-its-window-sits-off-screen.md) - A ghostty terminal comes back blank after its window sits off-screen.
- [a-pane-under-a-hidden-strip-has-nowhere-to-drop-a-tab-or-a-file](done/a-pane-under-a-hidden-strip-has-nowhere-to-drop-a-tab-or-a-file.md) - A pane under a hidden strip has nowhere to drop a tab or a file.
- [a-panes-tab-strip-shows-over-a-lone-tab-with-nothing-to-switch-to](done/a-panes-tab-strip-shows-over-a-lone-tab-with-nothing-to-switch-to.md) - A pane's tab strip shows over a lone tab with nothing to switch to.
- [a-shown-computers-launcher-goes-deaf-when-its-host-page-reloads-or-opens-a-terminal](done/a-shown-computers-launcher-goes-deaf-when-its-host-page-reloads-or-opens-a-terminal.md) - A shown Computers launcher goes deaf when its host page reloads or opens a terminal.
- [browser-checks-60-125-and-134-test-what-the-product-no-longer-does](done/browser-checks-60-125-and-134-test-what-the-product-no-longer-does.md) - Browser checks 60, 125 and 134 test what the product no longer does.
- [chan-desktop-needs-macos-14-for-its-webview-proxy-and-its-updater-checks-no-floor](done/chan-desktop-needs-macos-14-for-its-webview-proxy-and-its-updater-checks-no-floor.md) - chan-desktop needs macOS 14 for its webview proxy and its updater checks no floor.
- [chan-reaches-a-gateway-behind-wireguard-only-through-a-vpn-client-on-the-host](done/chan-reaches-a-gateway-behind-wireguard-only-through-a-vpn-client-on-the-host.md) - chan reaches a gateway behind WireGuard only through a VPN client on the host.
- [escape-does-not-close-a-terminals-right-click-menu](done/escape-does-not-close-a-terminals-right-click-menu.md) - Escape does not close a terminal's right-click menu.
- [group-broadcast-cannot-be-turned-off-while-a-member-sits-in-a-window-no-page-holds](done/group-broadcast-cannot-be-turned-off-while-a-member-sits-in-a-window-no-page-holds.md) - Group broadcast cannot be turned off while a member sits in a window no page holds.
- [the-browser-suite-starts-its-devservers-beside-the-users-own](done/the-browser-suite-starts-its-devservers-beside-the-users-own.md) - The browser suite starts its devservers beside the user's own.
- [the-gateway-admin-help-prints-the-admin-tokens-it-read-from-the-environment](done/the-gateway-admin-help-prints-the-admin-tokens-it-read-from-the-environment.md) - The gateway admin help prints the admin tokens it read from the environment.
- [the-gateway-identity-counts-an-empty-oauth-pair-as-a-configured-provider](done/the-gateway-identity-counts-an-empty-oauth-pair-as-a-configured-provider.md) - The gateway identity counts an empty OAuth pair as a configured provider.
- [the-pane-and-terminal-menus-offer-no-way-to-the-command-launcher](done/the-pane-and-terminal-menus-offer-no-way-to-the-command-launcher.md) - The pane and terminal menus offer no way to the command launcher.
- [the-windows-chan-exe-does-not-start-without-the-visual-c-runtime](done/the-windows-chan-exe-does-not-start-without-the-visual-c-runtime.md) - The Windows chan.exe does not start without the Visual C++ runtime.

### v0.123.0

Shipped 2026-11-03; see [release-v0.123.0](../release/release-v0.123.0.md). A no-rc release by the owner's word: the five Hybrid Nav commits from the owner's local branch, rebased onto `main`, under three rows, all shipped; those rows are in [`done/`](done/). `chan-desktop-bin`, from another of the owner's sessions, was folded in during the cut by the owner's word and shipped with no row before the GA; its item is in [`done/`](done/) too.

- [a-terminal-staged-in-hybrid-nav-turns-the-draft-stale-on-a-name-another-window-holds](done/a-terminal-staged-in-hybrid-nav-turns-the-draft-stale-on-a-name-another-window-holds.md) - A terminal staged in Hybrid Nav turns the draft stale on a name another window holds.
- [chan-desktop-on-the-aur-builds-from-source](done/chan-desktop-on-the-aur-builds-from-source.md) - chan-desktop on the AUR builds from source.
- [hybrid-nav-fights-tmux-in-a-tmux-window](done/hybrid-nav-fights-tmux-in-a-tmux-window.md) - Hybrid Nav fights tmux in a tmux window.
- [hybrid-navs-shift-resize-step-does-not-fire-on-a-us-layout](done/hybrid-navs-shift-resize-step-does-not-fire-on-a-us-layout.md) - Hybrid Nav's Shift resize step does not fire on a US layout.

### v0.122.0

Shipped 2026-11-02; see [release-v0.122.0](../release/release-v0.122.0.md). A no-rc release by the owner's word: the documents sweep rebased onto the website redesign, and the launcher keys fix from the Mac seat on top with a fix the merger's review added; that row is in [`done/`](done/). The see-through terminal bodies row closed as withdrawn by the owner, who found that the bug he had seen was the launcher's keyboard.

- [terminal-bodies-turn-see-through-after-an-app-switch](done/terminal-bodies-turn-see-through-after-an-app-switch.md) - withdrawn, did not ship: Terminal bodies turn see-through after an app switch.
- [the-computers-launcher-takes-no-keys-after-an-app-switch](done/the-computers-launcher-takes-no-keys-after-an-app-switch.md) - The Computers launcher takes no keys after an app switch.

### v0.121.0

Shipped 2026-11-02; see [release-v0.121.0](../release/release-v0.121.0.md). Nine of the version's eleven rows shipped with no release candidate, by the owner's word, each built on its own branch, reviewed against its item with its tests replayed red on the old code, and merged after the full gate; those rows are in [`done/`](done/). The Cmd+` row closed with no code change on the owner's reading, and the see-through terminal bodies row moved to v0.122.0 for its reading on macOS.

- [a-tmux-divider-between-nested-splits-cannot-be-resized-from-chan](done/a-tmux-divider-between-nested-splits-cannot-be-resized-from-chan.md) - A tmux divider between nested splits cannot be resized from chan.
- [a-window-stops-showing-drop-highlights-until-it-is-hidden-and-shown](done/a-window-stops-showing-drop-highlights-until-it-is-hidden-and-shown.md) - A window stops showing drop highlights until it is hidden and shown.
- [chan-close-can-answer-before-the-devserver-records-the-workspace-off](done/chan-close-can-answer-before-the-devserver-records-the-workspace-off.md) - chan close can answer before the devserver records the workspace off.
- [cmd-backquote-does-not-switch-chan-windows-on-macos](done/cmd-backquote-does-not-switch-chan-windows-on-macos.md) - closed with no code change, read working on macOS: Cmd+` does not switch chan windows on macOS.
- [copy-scrollback-of-a-long-ghostty-history-blocks-the-page](done/copy-scrollback-of-a-long-ghostty-history-blocks-the-page.md) - Copy scrollback of a long ghostty history blocks the page.
- [delete-stops-working-in-a-ghostty-terminal-while-typing-still-works](done/delete-stops-working-in-a-ghostty-terminal-while-typing-still-works.md) - Delete stops working in a ghostty terminal while typing still works.
- [hiding-the-last-shown-window-quits-chan-and-kills-the-hidden-windows-terminals](done/hiding-the-last-shown-window-quits-chan-and-kills-the-hidden-windows-terminals.md) - Hiding the last shown window quits chan and kills the hidden windows' terminals.
- [keys-pass-under-an-open-confirm-so-one-enter-answers-it-and-commits-hybrid-nav](done/keys-pass-under-an-open-confirm-so-one-enter-answers-it-and-commits-hybrid-nav.md) - Keys pass under an open confirm, so one Enter answers it and commits Hybrid Nav.
- [the-cachix-publication-keeps-every-releases-pins-and-fills-the-cache](done/the-cachix-publication-keeps-every-releases-pins-and-fills-the-cache.md) - The Cachix publication keeps every release's pins and fills the cache.
- [the-editors-url-bubble-overlaps-its-label-and-outlives-its-tab](done/the-editors-url-bubble-overlaps-its-label-and-outlives-its-tab.md) - The editor's URL bubble overlaps its label and outlives its tab.

### v0.120.1

Shipped 2026-11-01; see [release-v0.120.1](../release/release-v0.120.1.md). Both rows the patch held shipped: the Computers card's mouse scroll and last-row margin, and the tmux pane drag that no longer fights tmux.

- [a-tmux-pane-drag-starts-a-fight-between-chan-and-tmux](done/a-tmux-pane-drag-starts-a-fight-between-chan-and-tmux.md) - A tmux pane drag starts a fight between chan and tmux.
- [on-windows-enter-after-a-dead-key-drops-its-character-and-an-alt-code-sends-word-motions](done/on-windows-enter-after-a-dead-key-drops-its-character-and-an-alt-code-sends-word-motions.md) - On Windows, Enter after a dead key drops its character and an Alt code sends word motions.
- [the-computers-card-does-not-scroll-with-the-mouse-and-cuts-its-last-workspace](done/the-computers-card-does-not-scroll-with-the-mouse-and-cuts-its-last-workspace.md) - The Computers card does not scroll with the mouse and cuts its last workspace.

### v0.120.0

Shipped 2026-11-01; see [release-v0.120.0](../release/release-v0.120.0.md). All seven rows the version held shipped with no release candidate, by the owner's word, each built on its own lane with tests red before the change and merged after the lead's review and the full gate; those rows are in [`done/`](done/). The ghostty row's Copy scrollback speed finding and the nested tmux divider moved to v0.121.0 as items of their own.

- [a-click-on-a-url-in-the-editor-opens-it-instead-of-editing-the-link](done/a-click-on-a-url-in-the-editor-opens-it-instead-of-editing-the-link.md) - A click on a URL in the editor opens it instead of editing the link.
- [a-date-followed-by-a-full-stop-shows-no-badge-in-the-editor](done/a-date-followed-by-a-full-stop-shows-no-badge-in-the-editor.md) - A date followed by a full stop shows no badge in the editor.
- [a-hash-at-the-start-of-a-list-item-or-quote-styles-the-line-as-a-heading](done/a-hash-at-the-start-of-a-list-item-or-quote-styles-the-line-as-a-heading.md) - A hash at the start of a list item or a quote styles the line as a heading.
- [a-tmux-windows-panes-cannot-be-resized-from-chan](done/a-tmux-windows-panes-cannot-be-resized-from-chan.md) - A tmux window's panes cannot be resized from chan.
- [ghostty-defects-the-v0119-review-left-open](done/ghostty-defects-the-v0119-review-left-open.md) - Ghostty defects the v0.119.0 review left open.
- [hybrid-nav-stage-keys-miss-their-mnemonics-and-cmd-backquote-does-not-switch-chan-windows-on-macos](done/hybrid-nav-stage-keys-miss-their-mnemonics-and-cmd-backquote-does-not-switch-chan-windows-on-macos.md) - Hybrid Nav's stage keys miss their mnemonics, and Cmd+` does not switch chan windows on macOS.
- [the-computers-keys-turn-no-workspace-on-or-off-and-open-no-terminal-in-a-workspace](done/the-computers-keys-turn-no-workspace-on-or-off-and-open-no-terminal-in-a-workspace.md) - The Computers keys turn no workspace on or off and open no terminal in a workspace.

### v0.119.0

Shipped 2026-10-31; see [release-v0.119.0](../release/release-v0.119.0.md). All four rows the version held shipped with no release candidate, by the owner's word: the ghostty core switch, the idle-keys repair and the key parity from the owner's agents' branch, and the devserver tmux card title, merged at the opening and fixed after the review the owner asked for; those four are in [`done/`](done/). The review's minor findings went to v0.120.0.

- [a-devservers-tmux-card-says-it-runs-on-this-machine](done/a-devservers-tmux-card-says-it-runs-on-this-machine.md) - A devserver's tmux card says it runs on this machine.
- [a-ghostty-terminal-runs-a-patched-ghostty-snapshot-and-keeps-one-page-of-scrollback](done/a-ghostty-terminal-runs-a-patched-ghostty-snapshot-and-keeps-one-page-of-scrollback.md) - A ghostty terminal runs a patched Ghostty snapshot and keeps one page of scrollback.
- [a-ghostty-terminal-sends-different-key-bytes-than-xterm-js](done/a-ghostty-terminal-sends-different-key-bytes-than-xterm-js.md) - A ghostty terminal sends different key bytes than an xterm.js terminal.
- [a-ghostty-terminal-stops-taking-keys-after-idle](done/a-ghostty-terminal-stops-taking-keys-after-idle.md) - A ghostty terminal stops taking keys after idle.

### v0.118.0

Shipped 2026-10-31; see [release-v0.118.0](../release/release-v0.118.0.md). Of the eight rows the version held, seven shipped with no release candidate: the tmux feed card and the extension-tab drag from the owner's agents' branches read and merged at the opening, tmux control mode off by default built by the lead on the owner's words, and the local `cs tunnel` refusal, the Files-tree check migration with check 95, and the browser's tmux control tab from two Codex lanes; those seven are in [`done/`](done/). The ghostty idle-keys row moved to v0.119.0 unbuilt by the owner's word.

- [a-browser-client-cannot-open-a-tmux-connections-control-window](done/a-browser-client-cannot-open-a-tmux-connections-control-window.md) - A browser client cannot open a tmux connection's control window.
- [a-tab-dragged-over-an-extension-tab-finds-no-split-edge](done/a-tab-dragged-over-an-extension-tab-finds-no-split-edge.md) - A tab dragged over an extension tab finds no split edge.
- [a-tmux-card-from-a-devserver-feed-has-no-record-and-no-actions](done/a-tmux-card-from-a-devserver-feed-has-no-record-and-no-actions.md) - A tmux card from a devserver feed has no record and no actions.
- [browser-check-95-clicks-a-launcher-card-the-carousel-keeps-inert](done/browser-check-95-clicks-a-launcher-card-the-carousel-keeps-inert.md) - Browser check 95 clicks a launcher card the carousel keeps inert.
- [browser-checks-drive-the-files-tree-the-directory-view-replaced](done/browser-checks-drive-the-files-tree-the-directory-view-replaced.md) - Browser checks drive the Files tree the directory view replaced.
- [cs-tunnel-in-a-local-desktop-terminal-shows-its-reason-only-in-a-toast-and-times-out](done/cs-tunnel-in-a-local-desktop-terminal-shows-its-reason-only-in-a-toast-and-times-out.md) - cs tunnel in a local desktop terminal shows its reason only in a toast and times out.
- [tmux-control-mode-is-on-by-default-though-few-use-it](done/tmux-control-mode-is-on-by-default-though-few-use-it.md) - tmux control mode is on by default though few use it.

### v0.117.1

Shipped 2026-10-31; see [release-v0.117.1](../release/release-v0.117.1.md). A patch over v0.117.0 cut the same day from the bugs the owner found in the release's first hours: of its two rows, the Files tab's overflow of its pane card shipped, in [`done/`](done/), and the tmux card from a devserver feed moved to v0.118.0 unbuilt by the owner's word.

- [the-files-tab-overflows-its-pane-and-hides-the-tab-strip](done/the-files-tab-overflows-its-pane-and-hides-the-tab-strip.md) - The Files tab overflows its pane and hides the tab strip.

### v0.117.0

Shipped 2026-10-31; see [release-v0.117.0](../release/release-v0.117.0.md). Of the nine rows the version held, six shipped with no release candidate, from the `v0117/tmux-card` branch (which carries `v0117/terminal-opacity`) and the `v0117/file-browser-ui` branch merged for the GA: the terminal opacity on every window's terminal tabs, ghostty as the default backend on every platform, the ghostty image paste and Ctrl+V, the select popups' colour scheme off macOS, the `tmux -CC` client as a card in the launcher's Computers carousel, and the Files tab's directory navigation with desktop and Vim keymaps; those six are in [`done/`](done/). Browser check 95, the local `cs tunnel` toast row and the ghostty idle-keys row moved to v0.118.0 unbuilt by the owner's word.

- [ghostty-drops-an-image-paste-and-swallows-control-v](done/ghostty-drops-an-image-paste-and-swallows-control-v.md) - ghostty drops an image paste and swallows Ctrl+V.
- [ghostty-is-not-the-default-terminal-backend](done/ghostty-is-not-the-default-terminal-backend.md) - ghostty is not the default terminal backend.
- [select-popups-paint-light-in-the-dark-theme-off-macos](done/select-popups-paint-light-in-the-dark-theme-off-macos.md) - Select popups paint light in the dark theme off macOS.
- [terminal-opacity-applies-only-to-standalone-terminal-windows](done/terminal-opacity-applies-only-to-standalone-terminal-windows.md) - Terminal opacity applies only to standalone terminal windows.
- [the-file-browser-shows-a-tree-with-no-directory-navigation-or-keyboard-model](done/the-file-browser-shows-a-tree-with-no-directory-navigation-or-keyboard-model.md) - The File Browser shows a tree with no directory navigation or keyboard model.
- [tmux-control-mode-has-no-chan-client](done/tmux-control-mode-has-no-chan-client.md) - tmux control mode (`tmux -CC`) has no chan client.

### v0.116.0

Shipped 2026-10-30; see [release-v0.116.0](../release/release-v0.116.0.md). Of the six rows the version held, four shipped with no release candidate, from the `desktop/terminal-prototypes` branch merged for the GA: a see-through terminal background for the desktop's local terminal windows, the default-terminal handoff to a running chan-desktop, `cs terminal list` reporting a standalone terminal's directory, and secret masking on the ghostty backend; those four are in [`done/`](done/). Browser check 95 moved to v0.117.0 unbuilt for the second time, and the local `cs tunnel` toast row moved with it, not started.

- [a-default-terminal-launch-beside-a-running-chan-desktop-boots-a-second-launcher](done/a-default-terminal-launch-beside-a-running-chan-desktop-boots-a-second-launcher.md) - A default-terminal launch beside a running chan-desktop boots a second launcher.
- [a-local-terminal-window-cannot-show-the-desktop-behind-it](done/a-local-terminal-window-cannot-show-the-desktop-behind-it.md) - A local terminal window cannot show the desktop behind it.
- [cs-terminal-list-hides-the-directory-of-a-standalone-terminal-outside-the-home](done/cs-terminal-list-hides-the-directory-of-a-standalone-terminal-outside-the-home.md) - cs terminal list hides the directory of a standalone terminal outside the home.
- [secret-masking-does-nothing-under-the-ghostty-backend](done/secret-masking-does-nothing-under-the-ghostty-backend.md) - Secret masking does nothing under the ghostty backend.

### v0.115.0

Shipped 2026-10-29; see [release-v0.115.0](../release/release-v0.115.0.md). Of the four rows the version held, three closed with no release candidate: the Super row by the owner's decision (not supported on the Linux and FreeBSD desktop, said in the manual), and the pane and split chords and the `cs tunnel` groups shipped from their own branches merged for the GA; those three are in [`done/`](done/). Browser check 95 moved to v0.116.0 unbuilt: the owner asked for the GA before it was started.

- [cs-tunnel-takes-one-spec-per-invocation](done/cs-tunnel-takes-one-spec-per-invocation.md) - cs tunnel takes one spec per invocation.
- [pane-navigation-stops-at-a-focused-terminal-on-the-linux-and-windows-desktop](done/pane-navigation-stops-at-a-focused-terminal-on-the-linux-and-windows-desktop.md) - Pane navigation stops at a focused terminal on the Linux and Windows desktop.
- [super-has-no-tested-path-as-a-shortcut-modifier-on-linux](done/super-has-no-tested-path-as-a-shortcut-modifier-on-linux.md) - Super has no tested path as a shortcut modifier on Linux.

### v0.114.0

Shipped 2026-10-28; see [release-v0.114.0](../release/release-v0.114.0.md). All seven of the version's rows shipped with no release candidate, from three branches merged for the GA: the FreeBSD desktop build on the owner's `v0114/bsddsk` (tao 0.37.2, read on macOS by the owner), and on `v0114/launcher-docs-and-keys` the two keyboard rows raised while the manual's Computers screen pages were rewritten (the Rich Prompt chord and AltGr on Windows) and the four launcher and manual mock rows built in parallel by agents in their own worktrees; those seven are in [`done/`](done/). The Super row moved to v0.115.0 by the owner's word before the GA.

- [chan-desktop-has-no-freebsd-build-though-its-toolkit-supports-freebsd](done/chan-desktop-has-no-freebsd-build-though-its-toolkit-supports-freebsd.md) - chan-desktop has no FreeBSD build though its toolkit supports FreeBSD.
- [ctrl-alt-chords-may-be-refused-as-altgr-typing-on-windows](done/ctrl-alt-chords-may-be-refused-as-altgr-typing-on-windows.md) - Ctrl+Alt chords may be refused as AltGr typing on Windows.
- [the-add-devserver-demo-opens-a-dialog-where-the-desktop-flips-the-card](done/the-add-devserver-demo-opens-a-dialog-where-the-desktop-flips-the-card.md) - The Add devserver demo opens a dialog where the desktop flips the card.
- [the-computers-command-launcher-chord-opens-the-same-deck-as-the-command-launcher](done/the-computers-command-launcher-chord-opens-the-same-deck-as-the-command-launcher.md) - The Computers command launcher chord opens the same deck as the command launcher.
- [the-launchers-window-counters-are-collapse-toggles](done/the-launchers-window-counters-are-collapse-toggles.md) - The launcher's window counters are collapse toggles.
- [the-manuals-launcher-mocks-size-their-cards-by-the-readers-window](done/the-manuals-launcher-mocks-size-their-cards-by-the-readers-window.md) - The manual's launcher mocks size their cards by the reader's window.
- [the-rich-prompts-ctrl-shift-p-never-fires-on-the-linux-and-windows-desktop](done/the-rich-prompts-ctrl-shift-p-never-fires-on-the-linux-and-windows-desktop.md) - The Rich Prompt's Ctrl+Shift+P never fires on the Linux and Windows desktop.

### v0.113.0

Shipped 2026-10-27; see [release-v0.113.0](../release/release-v0.113.0.md). Of the six rows the version held, raised at its opening the day v0.112.0 shipped, five shipped from three lane branches merged for the GA with no release candidate: the cover keyboard, Command launcher and launcher letter key rows on one, the FreeBSD watcher row on another and the apt mirror row on the third; those five are in [`done/`](done/). The FreeBSD desktop row moved to v0.114.0: its build needs tao 0.37.2, which the owner held back at the GA.

- [a-disconnected-windows-reconnect-and-abandon-do-not-answer-the-keyboard](done/a-disconnected-windows-reconnect-and-abandon-do-not-answer-the-keyboard.md) - A disconnected window's Reconnect and Abandon do not answer the keyboard.
- [a-freebsd-devserver-runs-out-of-descriptors-watching-a-large-workspace-and-stops-answering](done/a-freebsd-devserver-runs-out-of-descriptors-watching-a-large-workspace-and-stops-answering.md) - A FreeBSD devserver runs out of descriptors watching a large workspace and stops answering.
- [the-command-launcher-opens-on-five-commands-of-the-active-tab-and-hides-the-rest-until-a-scope-is-picked](done/the-command-launcher-opens-on-five-commands-of-the-active-tab-and-hides-the-rest-until-a-scope-is-picked.md) - The Command launcher opens on five commands of the active tab and hides the rest until a scope is picked.
- [the-launcher-has-no-letter-keys-for-its-screens-and-its-machine-and-workspace-actions](done/the-launcher-has-no-letter-keys-for-its-screens-and-its-machine-and-workspace-actions.md) - The launcher has no letter keys for its screens and its machine and workspace actions.
- [the-release-workflows-linux-deps-step-times-out-on-a-crawling-apt-mirror-before-its-fallback-runs](done/the-release-workflows-linux-deps-step-times-out-on-a-crawling-apt-mirror-before-its-fallback-runs.md) - The release workflow's Linux deps step times out on a crawling apt mirror before its fallback runs.

### v0.112.0

Shipped 2026-10-27; see [release-v0.112.0](../release/release-v0.112.0.md). All six rows the version held, the four raised at its opening and the two the owner raised during the build, shipped: four on the team's lane branches and two, the background and the deck centering, through the owner's own launcher branch, merged for the GA with no release candidate; all six are in [`done/`](done/), and none is carried.

- [a-launcher-notice-bubble-shows-no-time-so-nobody-knows-when-it-happened](done/a-launcher-notice-bubble-shows-no-time-so-nobody-knows-when-it-happened.md) - A launcher notice bubble shows no time, so nobody knows when it happened.
- [the-command-launcher-over-a-terminal-has-no-toggle-details-though-the-tab-menu-opens-details](done/the-command-launcher-over-a-terminal-has-no-toggle-details-though-the-tab-menu-opens-details.md) - The Command launcher over a terminal has no Toggle details, though the tab menu opens Details.
- [the-devserver-help-prints-the-tunnel-token-it-read-from-the-environment](done/the-devserver-help-prints-the-tunnel-token-it-read-from-the-environment.md) - The devserver help prints the tunnel token it read from the environment.
- [the-launcher-carousel-sits-at-the-top-of-a-tall-window-instead-of-its-vertical-center](done/the-launcher-carousel-sits-at-the-top-of-a-tall-window-instead-of-its-vertical-center.md) - The launcher carousel sits at the top of a tall window instead of its vertical center.
- [the-launcher-has-a-flat-background-where-a-slow-particle-wave-should-move](done/the-launcher-has-a-flat-background-where-a-slow-particle-wave-should-move.md) - The launcher has a flat background where a slow particle wave should move.
- [the-public-surfaces-say-chan-serve-where-chan-open-is-the-command-to-open-a-workspace](done/the-public-surfaces-say-chan-serve-where-chan-open-is-the-command-to-open-a-workspace.md) - The public surfaces say chan serve where chan open is the command to open a workspace.

### v0.111.0

Shipped 2026-10-26; see [release-v0.111.0](../release/release-v0.111.0.md). Both rows the version held, the in-window launcher raised at the version's opening and the default terminal raised during its build, shipped on their own branches from the one candidate `0.111.0-rc1`; both are in [`done/`](done/), and none is carried.

- [chan-desktop-cannot-be-selected-as-the-default-terminal-through-xdg-terminal-exec](done/chan-desktop-cannot-be-selected-as-the-default-terminal-through-xdg-terminal-exec.md) - chan-desktop cannot be selected as the default terminal through xdg-terminal-exec.
- [chan-desktop-toggles-the-launcher-inside-every-window](done/chan-desktop-toggles-the-launcher-inside-every-window.md) - chan-desktop toggles the launcher inside every window.

### v0.110.0

Shipped 2026-10-25; see [release-v0.110.0](../release/release-v0.110.0.md). All six rows the version held, the two raised during v0.109.0's cut and the four raised the day after, shipped on their own branches and were merged for the GA; all six are in [`done/`](done/), and none is carried.

- [an-excalidraw-tab-opens-an-empty-outline-offers-a-style-toolbar-and-has-no-details-in-a-standalone-window](done/an-excalidraw-tab-opens-an-empty-outline-offers-a-style-toolbar-and-has-no-details-in-a-standalone-window.md) - An Excalidraw tab opens an empty Outline, offers a style toolbar, and has no Details in a standalone window.
- [chan-desktop-has-a-setting-for-its-client-session-name](done/chan-desktop-has-a-setting-for-its-client-session-name.md) - chan-desktop has a setting for its client session name.
- [renaming-a-terminal-window-in-the-launcher-leaves-the-desktop-window-title-unchanged](done/renaming-a-terminal-window-in-the-launcher-leaves-the-desktop-window-title-unchanged.md) - Renaming a terminal window in the launcher leaves the desktop window's title unchanged.
- [the-launchers-new-file-in-a-standalone-window-creates-at-the-filesystem-root](done/the-launchers-new-file-in-a-standalone-window-creates-at-the-filesystem-root.md) - The launcher's New file in a standalone window creates at the filesystem root.
- [the-launchers-open-refuses-a-path-outside-the-workspace-that-cs-open-routes](done/the-launchers-open-refuses-a-path-outside-the-workspace-that-cs-open-routes.md) - The launcher's Open refuses a path outside the workspace that cs open routes.
- [the-whole-body-disconnect-test-peeks-for-eof-before-the-server-has-read-the-terminating-chunk](done/the-whole-body-disconnect-test-peeks-for-eof-before-the-server-has-read-the-terminating-chunk.md) - The whole-body disconnect test peeks for EOF before the server has read the terminating chunk.

### v0.109.0

Shipped 2026-10-24; see [release-v0.109.0](../release/release-v0.109.0.md). Of the fifty-four rows the version held, the twenty-four accepted at its opening and the thirty raised during its build, fifty-one shipped, two closed by a reading that needed no product change, and one was withdrawn by the owner's word; all fifty-four are in [`done/`](done/), and none is carried.

- [a-candidates-release-dry-run-cannot-bundle-the-linux-desktop-packages-under-the-unpinned-tauri-cli](done/a-candidates-release-dry-run-cannot-bundle-the-linux-desktop-packages-under-the-unpinned-tauri-cli.md) - A candidate's release dry run cannot bundle the Linux desktop packages under the unpinned Tauri CLI.
- [a-command-that-exits-before-its-terminal-socket-subscribes-never-reports-its-exit](done/a-command-that-exits-before-its-terminal-socket-subscribes-never-reports-its-exit.md) - A command that exits before its terminal socket subscribes never reports its exit.
- [a-diagram-fence-inside-a-blockquote-never-renders](done/a-diagram-fence-inside-a-blockquote-never-renders.md) - A diagram fence inside a blockquote never renders.
- [a-download-whose-client-stops-reading-ends-after-its-200-header-with-a-classification-nobody-has-read](done/a-download-whose-client-stops-reading-ends-after-its-200-header-with-a-classification-nobody-has-read.md) - A download whose client stops reading ends after its 200 header with a classification nobody has read.
- [a-drafts-save-to-workspace-during-its-autosave-returns-silently](done/a-drafts-save-to-workspace-during-its-autosave-returns-silently.md) - A draft's Save to Workspace during its autosave returns silently.
- [a-failed-vector-orphan-prune-lets-a-rebuild-commit-bm25-deletions-whose-shards-outlive-them](done/a-failed-vector-orphan-prune-lets-a-rebuild-commit-bm25-deletions-whose-shards-outlive-them.md) - A failed vector orphan prune lets a rebuild commit BM25 deletions whose vector shards outlive them.
- [a-files-details-keep-the-size-and-modified-time-from-before-the-sessions-saves](done/a-files-details-keep-the-size-and-modified-time-from-before-the-sessions-saves.md) - A file's Details keep the size and modified time from before the session's saves.
- [a-focus-colour-chosen-just-before-a-reload-is-lost](done/a-focus-colour-chosen-just-before-a-reload-is-lost.md) - A focus colour chosen just before a reload is lost.
- [a-graph-refresh-after-a-burst-of-events-reads-the-graph-before-the-indexer-applies-the-burst](done/a-graph-refresh-after-a-burst-of-events-reads-the-graph-before-the-indexer-applies-the-burst.md) - A graph refresh after a burst of events reads the graph before the indexer applies the burst.
- [a-keyboard-reader-entering-the-embedded-demo-meets-the-launcher-controls-behind-its-dialog](done/a-keyboard-reader-entering-the-embedded-demo-meets-the-launcher-controls-behind-its-dialog.md) - A keyboard reader entering the embedded demo meets the launcher controls behind its dialog.
- [a-new-editor-tab-opens-with-the-outline-and-details-closed-on-a-wide-screen](done/a-new-editor-tab-opens-with-the-outline-and-details-closed-on-a-wide-screen.md) - A new editor tab opens with the Outline and Details closed on a wide screen.
- [a-page-whose-mutation-completes-after-its-own-abort-reports-a-timeout-for-a-stored-mutation](done/a-page-whose-mutation-completes-after-its-own-abort-reports-a-timeout-for-a-stored-mutation.md) - A page whose mutation completes after its own abort reports a timeout for a stored mutation.
- [a-press-on-a-rendered-table-cell-shows-its-source-and-a-pixel-of-motion-selects-a-range](done/a-press-on-a-rendered-table-cell-shows-its-source-and-a-pixel-of-motion-selects-a-range.md) - A press on a rendered table cell shows its source and a pixel of motion selects a range.
- [a-queued-upload-whose-client-gave-up-holds-its-waiting-slot-until-a-worker-reaches-it](done/a-queued-upload-whose-client-gave-up-holds-its-waiting-slot-until-a-worker-reaches-it.md) - A queued upload whose client gave up holds its waiting slot until a worker reaches it.
- [a-raw-body-text-write-whose-client-goes-silent-holds-its-thread-and-workspace-with-no-bound](done/a-raw-body-text-write-whose-client-goes-silent-holds-its-thread-and-workspace-with-no-bound.md) - A raw-body text write whose client goes silent holds its thread and workspace with no bound.
- [a-rich-prompt-reopened-before-its-closing-write-lands-shows-and-keeps-the-older-draft](done/a-rich-prompt-reopened-before-its-closing-write-lands-shows-and-keeps-the-older-draft.md) - A Rich Prompt reopened before its closing write lands shows and keeps the older draft.
- [a-save-in-chans-editor-sends-three-watch-frames-for-its-temporary-files](done/a-save-in-chans-editor-sends-three-watch-frames-for-its-temporary-files.md) - A save in chan's editor sends three watch frames for its temporary files.
- [a-survey-closed-before-a-recovery-sync-shows-again-until-its-close-frame-lands](done/a-survey-closed-before-a-recovery-sync-shows-again-until-its-close-frame-lands.md) - A survey closed before a recovery sync shows again until its close frame lands.
- [a-terminal-shown-in-two-clients-keeps-the-size-of-the-client-that-fitted-last](done/a-terminal-shown-in-two-clients-keeps-the-size-of-the-client-that-fitted-last.md) - A terminal shown in two clients keeps the size of the client that fitted last.
- [a-terminal-with-no-session-moved-to-another-window-arrives-as-a-bare-terminal](done/a-terminal-with-no-session-moved-to-another-window-arrives-as-a-bare-terminal.md) - A terminal with no session moved to another window arrives as a bare terminal.
- [check-103-reads-the-outlines-first-slide-thumbnail-instead-of-the-overlay](done/check-103-reads-the-outlines-first-slide-thumbnail-instead-of-the-overlay.md) - Check 103 reads the Outline's first slide thumbnail instead of the overlay.
- [check-163-judges-a-late-frame-of-an-ended-step-as-its-last-and-bounds-the-setups-drain-at-30-s](done/check-163-judges-a-late-frame-of-an-ended-step-as-its-last-and-bounds-the-setups-drain-at-30-s.md) - Check 163 judges a late frame of an ended step as its last and bounds the setup's drain at 30 s.
- [check-173-reads-the-current-slide-before-a-keys-effect-lands](done/check-173-reads-the-current-slide-before-a-keys-effect-lands.md) - Check 173 reads the current slide before a key's effect lands.
- [check-178-asserts-the-windows-whole-terminal-roster-as-the-broadcast-group](done/check-178-asserts-the-windows-whole-terminal-roster-as-the-broadcast-group.md) - Check 178 asserts the menu's whole terminal list as the broadcast group.
- [check-22-samples-playback-once-at-a-fixed-600-ms-after-play](done/check-22-samples-playback-once-at-a-fixed-600-ms-after-play.md) - Check 22 samples playback once at a fixed 600 ms after play.
- [checks-165-and-170-assume-a-state-the-app-replaces-under-them](done/checks-165-and-170-assume-a-state-the-app-replaces-under-them.md) - Checks 165 and 170 assume a state the app replaces under them.
- [closing-an-ended-terminal-asks-whether-to-close-a-running-process](done/closing-an-ended-terminal-asks-whether-to-close-a-running-process.md) - Closing an ended terminal asks whether to close a running process.
- [cs-session-lists-the-clients-of-a-library-and-detaches-one](done/cs-session-lists-the-clients-of-a-library-and-detaches-one.md) - cs session lists the clients of a library and detaches one.
- [no-gate-runs-the-browser-suites-node-tests](done/no-gate-runs-the-browser-suites-node-tests.md) - No gate runs the browser suite's node tests.
- [tab-does-not-move-focus-in-the-draft-close-dialog](done/tab-does-not-move-focus-in-the-draft-close-dialog.md) - Tab does not move focus in the draft close dialog.
- [the-browser-suites-runner-keeps-a-stale-install-over-a-moved-lockfile](done/the-browser-suites-runner-keeps-a-stale-install-over-a-moved-lockfile.md) - The browser suite's runner keeps a stale install over a moved lockfile.
- [the-core-web-dependencies-trail-their-releases-and-carry-fixed-advisories](done/the-core-web-dependencies-trail-their-releases-and-carry-fixed-advisories.md) - The core web dependencies trail their releases and carry fixed advisories.
- [the-dashboards-slot-back-component-is-mounted-by-no-surface](done/the-dashboards-slot-back-component-is-mounted-by-no-surface.md) - The dashboard's slot-back component is mounted by no surface.
- [the-desktop-welcomes-webgl-animations-burn-the-cpu-on-a-machine-without-a-gpu](done/the-desktop-welcomes-webgl-animations-burn-the-cpu-on-a-machine-without-a-gpu.md) - The desktop welcome's WebGL animations burn the CPU on a machine without a GPU.
- [the-drag-and-drop-highlights-and-the-card-resize-bars-ignore-the-pane-focus-colour](done/the-drag-and-drop-highlights-and-the-card-resize-bars-ignore-the-pane-focus-colour.md) - The drag-and-drop highlights and the card resize bars ignore the pane focus colour.
- [the-image-hold-pin-fails-in-a-whole-suite-run-on-a-throttled-host](done/the-image-hold-pin-fails-in-a-whole-suite-run-on-a-throttled-host.md) - The image hold pin fails in a whole-suite run on a throttled host.
- [the-index-status-poller-reloads-the-shared-graph-after-every-observed-apply](done/the-index-status-poller-reloads-the-shared-graph-after-every-observed-apply.md) - The index-status poller reloads the shared graph after every observed apply.
- [the-indexer-sends-an-apply-frame-per-file-so-a-bursts-graph-refresh-follows-the-streams-pace](done/the-indexer-sends-an-apply-frame-per-file-so-a-bursts-graph-refresh-follows-the-streams-pace.md) - The indexer sends an apply frame per file, so a burst's graph refresh follows the stream's pace.
- [the-inspectors-loading-line-is-unreachable-during-any-first-load](done/the-inspectors-loading-line-is-unreachable-during-any-first-load.md) - The inspectors' loading line is unreachable during any first load.
- [the-live-record-s-unix-corroboration-reads-a-held-flock-and-a-live-pid-not-the-pid-holding-the-flock](done/the-live-record-s-unix-corroboration-reads-a-held-flock-and-a-live-pid-not-the-pid-holding-the-flock.md) - The live record's Unix corroboration reads a held flock and a live pid, not the pid holding the flock.
- [the-manual-does-not-show-how-to-try-each-program-status](done/the-manual-does-not-show-how-to-try-each-program-status.md) - The manual does not show how to try each program status.
- [the-multipart-text-fields-wait-without-a-bound-on-the-async-task](done/the-multipart-text-fields-wait-without-a-bound-on-the-async-task.md) - The multipart text fields wait without a bound on the async task.
- [the-outline-marks-the-last-slide-current-after-a-jump-that-scrolls-the-editor-to-its-bottom](done/the-outline-marks-the-last-slide-current-after-a-jump-that-scrolls-the-editor-to-its-bottom.md) - The Outline marks the last slide current after a jump that scrolls the editor to its bottom.
- [the-preflight-overlays-tests-pass-only-in-their-written-order](done/the-preflight-overlays-tests-pass-only-in-their-written-order.md) - The preflight overlay's tests pass only in their written order.
- [the-rich-prompt-has-no-close-button-and-no-style-toolbar](done/the-rich-prompt-has-no-close-button-and-no-style-toolbar.md) - The rich prompt has no close button and no style toolbar.
- [the-sdme-build-drivers-have-no-measured-defaults](done/the-sdme-build-drivers-have-no-measured-defaults.md) - The sdme build drivers have no measured defaults.
- [the-status-bar-s-broken-draft-warning-outlives-the-condition-it-reports](done/the-status-bar-s-broken-draft-warning-outlives-the-condition-it-reports.md) - The status bar's broken-draft warning outlives the condition it reports.
- [the-terminal-size-repair-has-no-native-reading](done/the-terminal-size-repair-has-no-native-reading.md) - The terminal size repair has no native reading.
- [three-graph-readers-show-a-failed-first-load-s-partial-view-as-the-whole-graph](done/three-graph-readers-show-a-failed-first-load-s-partial-view-as-the-whole-graph.md) - Three graph readers show a failed first load's partial view as the whole graph.
- [typed-input-during-a-live-write-is-not-broadcast-on-the-ghostty-renderer](done/typed-input-during-a-live-write-is-not-broadcast-on-the-ghostty-renderer.md) - withdrawn, did not ship: Typed input during a live write is not broadcast on the ghostty renderer.
- [typed-input-made-while-a-live-write-is-pending-is-not-broadcast](done/typed-input-made-while-a-live-write-is-pending-is-not-broadcast.md) - Typed input made while a live write is pending is not broadcast.
- [x10-encoded-mouse-reports-never-reach-the-terminals-pty](done/x10-encoded-mouse-reports-never-reach-the-terminals-pty.md) - X10-encoded mouse reports from the xterm.js renderer never reach the terminal's PTY.
- [x10-mouse-reports-on-the-ghostty-renderer-reach-the-pty-as-text](done/x10-mouse-reports-on-the-ghostty-renderer-reach-the-pty-as-text.md) - X10 mouse reports on the ghostty renderer reach the PTY as text.
- [xterm-js-is-the-default-terminal-renderer-on-every-platform](done/xterm-js-is-the-default-terminal-renderer-on-every-platform.md) - xterm.js is the default terminal renderer on every platform.

### v0.108.0

Shipped 2026-10-21; see [release-v0.108.0](../release/release-v0.108.0.md). Of the twenty-three rows the version held, four closed in [`done/`](done/), each built and landed after the owner saw it on a test server, and nineteen are carried to v0.109.0 by the owner's word at the cut, each at its step.

- [program-status-is-on-by-default-and-its-marks-get-a-reviewed-icon-set](done/program-status-is-on-by-default-and-its-marks-get-a-reviewed-icon-set.md) - Program status is on by default and its marks get a reviewed icon set.
- [seven-processing-sketches-join-the-empty-pane-animations](done/seven-processing-sketches-join-the-empty-pane-animations.md) - Seven Processing sketches join the empty-pane animations.
- [the-editor-outline-and-the-details-panel-take-a-floating-design](done/the-editor-outline-and-the-details-panel-take-a-floating-design.md) - The editor outline and the Details panel take a floating design.
- [the-status-pill-and-request-cards-sit-over-pane-controls-and-cannot-be-moved](done/the-status-pill-and-request-cards-sit-over-pane-controls-and-cannot-be-moved.md) - The status pill and request cards sit over pane controls and cannot be moved.

### v0.107.0

Shipped 2026-10-17; see [release-v0.107.0](../release/release-v0.107.0.md). Of the forty-one rows the version held, thirty-one closed in [`done/`](done/): thirty built and landed (one of them a kept cost with its constructed case pinned) and one closed on a measurement, and ten are carried to v0.108.0 by the owner's word at the cut, each at its step, beside eight rows raised at the cut from findings outside the version's items.

- [a-client-that-goes-silent-mid-upload-is-answered-503-with-an-error-line-at-the-stall-bound](done/a-client-that-goes-silent-mid-upload-is-answered-503-with-an-error-line-at-the-stall-bound.md) - A client that goes silent mid-upload is answered 503 with an error line when the stall bound ends it.
- [a-control-socket-bound-under-a-non-utf-8-path-leaves-no-socket-no-report-and-no-log-line](done/a-control-socket-bound-under-a-non-utf-8-path-leaves-no-socket-no-report-and-no-log-line.md) - A control socket bound under a non-UTF-8 path leaves no socket, no report and no log line.
- [a-draft-being-created-is-listed-as-broken-until-its-creation-finishes](done/a-draft-being-created-is-listed-as-broken-until-its-creation-finishes.md) - A draft being created is listed as broken until its creation finishes.
- [a-full-rebuild-keeps-an-unreadable-files-old-search-rows-and-drops-its-own-error-list](done/a-full-rebuild-keeps-an-unreadable-files-old-search-rows-and-drops-its-own-error-list.md) - A full rebuild keeps an unreadable file's old search rows and drops its own error list.
- [a-list-items-first-caret-position-is-before-its-marker](done/a-list-items-first-caret-position-is-before-its-marker.md) - A list item's first caret position is before its marker.
- [a-metadata-import-test-assumes-no-cached-embedding-model](done/a-metadata-import-test-assumes-no-cached-embedding-model.md) - A metadata import test assumes no cached embedding model.
- [a-removed-or-renamed-loaded-directory-keeps-showing-in-the-file-tree-with-its-cached-rows](done/a-removed-or-renamed-loaded-directory-keeps-showing-in-the-file-tree-with-its-cached-rows.md) - A removed or renamed loaded directory keeps showing in the file tree with its cached rows.
- [a-second-page-loading-into-a-window-drops-a-tab-the-first-page-was-just-given](done/a-second-page-loading-into-a-window-drops-a-tab-the-first-page-was-just-given.md) - A second page loading into a window drops a tab the first page was just given.
- [a-superseded-mount-attempt-holds-its-attempt-lock-across-a-join-with-no-bound](done/a-superseded-mount-attempt-holds-its-attempt-lock-across-a-join-with-no-bound.md) - A superseded mount attempt holds its attempt lock across a join with no bound.
- [an-automatic-registry-row-drop-keeps-unsaved-sidecar-state-with-no-end](done/an-automatic-registry-row-drop-keeps-unsaved-sidecar-state-with-no-end.md) - An automatic registry row drop keeps unsaved sidecar state with no end.
- [an-mcp-bridge-socket-bound-under-a-non-utf-8-path-exports-no-descriptor-and-logs-nothing](done/an-mcp-bridge-socket-bound-under-a-non-utf-8-path-exports-no-descriptor-and-logs-nothing.md) - An MCP bridge socket bound under a non-UTF-8 path exports no descriptor and logs nothing.
- [an-unreadable-workspace-file-locks-every-window-that-boots-behind-the-preflight-cover](done/an-unreadable-workspace-file-locks-every-window-that-boots-behind-the-preflight-cover.md) - An unreadable workspace file locks every window that boots behind the preflight cover.
- [an-upload-of-many-files-lists-its-directory-once-per-file](done/an-upload-of-many-files-lists-its-directory-once-per-file.md) - An upload of many files lists its directory once per file.
- [backspace-at-an-items-text-start-removes-its-indent-with-the-marker](done/backspace-at-an-items-text-start-removes-its-indent-with-the-marker.md) - Backspace at an item's text start removes its indent with the marker.
- [browser-check-64-fails-when-it-runs-directly-after-check-59](done/browser-check-64-fails-when-it-runs-directly-after-check-59.md) - Browser check 64 fails when it runs directly after check 59.
- [check-105s-red-in-ten-is-not-counted-twenty-times](done/check-105s-red-in-ten-is-not-counted-twenty-times.md) - Check 105's red in ten is not counted twenty times.
- [check-62-logs-three-server-500-lines-in-every-run-that-nobody-has-named](done/check-62-logs-three-server-500-lines-in-every-run-that-nobody-has-named.md) - Check 62 logs three server 500 lines in every run that nobody has named.
- [fourteen-more-test-fixtures-time-product-work-against-a-bound-of-their-own](done/fourteen-more-test-fixtures-time-product-work-against-a-bound-of-their-own.md) - Fourteen more test fixtures time product work against a bound of their own.
- [fourteen-route-handlers-announce-a-stored-mutation-after-an-await-a-clients-early-close-can-cancel](done/fourteen-route-handlers-announce-a-stored-mutation-after-an-await-a-clients-early-close-can-cancel.md) - Fourteen route handlers announce a stored mutation after an await a client's early close can cancel.
- [older-tests-that-re-execute-the-test-binary-may-pass-on-a-child-that-ran-nothing](done/older-tests-that-re-execute-the-test-binary-may-pass-on-a-child-that-ran-nothing.md) - Older tests that re-execute the test binary may pass on a child that ran nothing.
- [server-timing-tests-go-red-under-load](done/server-timing-tests-go-red-under-load.md) - Server timing tests go red under load.
- [session-saves-are-not-serialized-against-each-other-or-against-a-peers-frame](done/session-saves-are-not-serialized-against-each-other-or-against-a-peers-frame.md) - Session saves are not serialized against each other or against a peer's frame.
- [the-devserver-restarts-stop-returns-before-the-daemon-releases-its-lock](done/the-devserver-restarts-stop-returns-before-the-daemon-releases-its-lock.md) - The devserver restart's stop returns before the daemon releases its lock.
- [the-drafts-browser-search-reads-no-form-value-alt-text-or-placeholder](done/the-drafts-browser-search-reads-no-form-value-alt-text-or-placeholder.md) - The drafts browser search reads no form value, alt text or placeholder.
- [the-embedded-port-reuse-test-races-other-port-binders](done/the-embedded-port-reuse-test-races-other-port-binders.md) - The embedded port reuse test races other port binders.
- [the-empty-panes-mark-flashes-over-the-animation-instead-of-filling-the-start-delay](done/the-empty-panes-mark-flashes-over-the-animation-instead-of-filling-the-start-delay.md) - The empty pane's mark flashes over the animation instead of filling the start delay.
- [the-exit-flush-skips-a-change-whose-save-was-sent-and-not-answered](done/the-exit-flush-skips-a-change-whose-save-was-sent-and-not-answered.md) - The exit flush skips a change whose save was sent and not answered.
- [the-screen-locks-pin-field-takes-no-typing-and-a-test-lock-has-no-exit](done/the-screen-locks-pin-field-takes-no-typing-and-a-test-lock-has-no-exit.md) - The screen lock's PIN field takes no typing and a test lock has no exit.
- [the-watch-tail-refetches-the-graph-on-every-frame-while-a-browser-or-graph-tab-is-open](done/the-watch-tail-refetches-the-graph-on-every-frame-while-a-browser-or-graph-tab-is-open.md) - The watch tail refetches the graph on every frame while a browser or graph tab is open.
- [two-desktop-tests-bind-a-port-the-product-just-released-and-race-other-binders](done/two-desktop-tests-bind-a-port-the-product-just-released-and-race-other-binders.md) - Two desktop tests bind a port the product just released and race other binders.
- [typing-beside-a-bullets-marker-can-run-right-to-left-reproduced](done/typing-beside-a-bullets-marker-can-run-right-to-left-reproduced.md) - Typing beside a bullet's marker can run right to left.

### v0.106.0

Shipped 2026-10-15; see [release-v0.106.0](../release/release-v0.106.0.md). Of the seventy-three items the version held, fifty-one closed in [`done/`](done/), thirty-nine built and landed and twelve closed on a measurement, an observation, the owner's word or a withdrawal, and twenty-two were carried to v0.107.0.

- [a-cli-opened-terminal-reloaded-before-its-socket-opens-restores-a-plain-shell](done/a-cli-opened-terminal-reloaded-before-its-socket-opens-restores-a-plain-shell.md) - A CLI-opened terminal reloaded before its socket opens restores a plain shell under the name.
- [a-click-at-the-end-of-bold-or-italic-text-lands-the-caret-inside-the-marks](done/a-click-at-the-end-of-bold-or-italic-text-lands-the-caret-inside-the-marks.md) - A click at the end of bold or italic text lands the caret inside the marks.
- [a-gateway-connect-waiting-on-its-browser-sign-in-cannot-be-cancelled](done/a-gateway-connect-waiting-on-its-browser-sign-in-cannot-be-cancelled.md) - A gateway connect waiting on its browser sign-in cannot be cancelled.
- [a-gateway-connections-windows-across-a-devserver-restart-are-unobserved](done/a-gateway-connections-windows-across-a-devserver-restart-are-unobserved.md) - withdrawn, did not ship: A gateway connection's windows across a devserver restart are unobserved.
- [a-session-write-whose-client-has-gone-is-stored-and-not-announced](done/a-session-write-whose-client-has-gone-is-stored-and-not-announced.md) - A session write whose client has gone is stored and not announced.
- [a-stale-list-decision-does-not-compare-the-answer-time-clock](done/a-stale-list-decision-does-not-compare-the-answer-time-clock.md) - A stale-list decision does not compare the answer-time clock.
- [a-terminal-from-before-the-socket-directory-moved-cannot-reach-its-server](done/a-terminal-from-before-the-socket-directory-moved-cannot-reach-its-server.md) - withdrawn, did not ship: A terminal from before the socket directory moved cannot reach its server.
- [a-terminal-moved-to-another-window-can-come-back-into-its-source-window](done/a-terminal-moved-to-another-window-can-come-back-into-its-source-window.md) - A terminal moved to another window can come back into its source window.
- [a-workspace-whose-startup-mount-fails-still-loses-its-native-windows](done/a-workspace-whose-startup-mount-fails-still-loses-its-native-windows.md) - withdrawn, did not ship: A workspace whose startup mount fails still loses its native windows.
- [an-agents-terminal-renders-at-the-wrong-size-after-pane-splits-and-tab-moves](done/an-agents-terminal-renders-at-the-wrong-size-after-pane-splits-and-tab-moves.md) - An agent's terminal renders at the wrong size after pane splits and tab moves.
- [an-open-by-an-alias-of-a-relinked-root-is-refused-as-locked-by-another-process](done/an-open-by-an-alias-of-a-relinked-root-is-refused-as-locked-by-another-process.md) - An open by an alias of a relinked root is refused as locked by another process.
- [an-over-long-control-socket-path-leaves-no-socket-and-no-visible-diagnostic](done/an-over-long-control-socket-path-leaves-no-socket-and-no-visible-diagnostic.md) - An over-long control socket path leaves no socket and no visible diagnostic.
- [an-xtermjs-focus-report-is-typed-into-the-terminals-broadcast-group](done/an-xtermjs-focus-report-is-typed-into-the-terminals-broadcast-group.md) - An xterm.js focus report is typed into the terminal's broadcast group.
- [another-local-user-can-take-the-fallback-control-socket-directory-first](done/another-local-user-can-take-the-fallback-control-socket-directory-first.md) - Another local user can take the fallback control socket directory first.
- [browser-check-105-times-out-on-its-custom-colours-write-after-other-checks](done/browser-check-105-times-out-on-its-custom-colours-write-after-other-checks.md) - Browser check 105 times out on its custom colours write after other checks.
- [browser-check-107-assumes-which-of-two-sockets-renames-arrives-first](done/browser-check-107-assumes-which-of-two-sockets-renames-arrives-first.md) - Browser check 107 assumes which of two sockets' renames arrives first.
- [browser-check-150-selects-a-terminal-tab-by-a-press-alone](done/browser-check-150-selects-a-terminal-tab-by-a-press-alone.md) - Browser check 150 selects a terminal tab by a press alone.
- [browser-check-163-leaves-the-left-dock-open-for-the-check-after-it](done/browser-check-163-leaves-the-left-dock-open-for-the-check-after-it.md) - Browser check 163 leaves the left dock open for the check after it.
- [browser-check-90-opens-the-manuals-index-for-a-demo-the-reorganization-moved](done/browser-check-90-opens-the-manuals-index-for-a-demo-the-reorganization-moved.md) - Browser check 90 opens the manual's index for a demo the reorganization moved.
- [check-131-timed-out-once-waiting-for-a-new-draft-beside-an-indexer-warning](done/check-131-timed-out-once-waiting-for-a-new-draft-beside-an-indexer-warning.md) - Check 131 timed out once waiting for a new draft beside an indexer warning.
- [check-163-scroll-guard-reds-alone-at-the-second-candidate](done/check-163-scroll-guard-reds-alone-at-the-second-candidate.md) - Check 163's scroll guard goes red alone at the second candidate.
- [check-62-has-no-green-run-in-the-slow-mode-with-its-chooser-repair](done/check-62-has-no-green-run-in-the-slow-mode-with-its-chooser-repair.md) - withdrawn, did not ship: Check 62 has no green run in the slow mode with its chooser repair.
- [cosmic-bell-and-segmented-torus-have-no-frame-rate-measurement-on-a-hardware-gpu](done/cosmic-bell-and-segmented-torus-have-no-frame-rate-measurement-on-a-hardware-gpu.md) - withdrawn, did not ship: Cosmic Bell and Segmented Torus have no frame-rate measurement on a hardware GPU.
- [cs-alias-tests-pin-a-childs-stderr-under-the-callers-backtrace-variables](done/cs-alias-tests-pin-a-childs-stderr-under-the-callers-backtrace-variables.md) - cs alias tests pin a child's stderr under the caller's backtrace variables.
- [cs-terminal-status-returns-at-once-so-a-reported-state-cannot-be-watched](done/cs-terminal-status-returns-at-once-so-a-reported-state-cannot-be-watched.md) - `cs terminal status` returns at once, so a reported state cannot be watched on its tab.
- [drafts-have-no-live-co-editing-and-no-server-side-crash-recovery](done/drafts-have-no-live-co-editing-and-no-server-side-crash-recovery.md) - withdrawn, did not ship: Drafts have no live co-editing and no server-side crash recovery.
- [escape-dense-terminal-output-runs-at-two-thirds-of-the-base-with-program-status-on](done/escape-dense-terminal-output-runs-at-two-thirds-of-the-base-with-program-status-on.md) - withdrawn, did not ship: Escape-dense terminal output runs at two thirds of the base with program status on.
- [every-click-to-a-terminal-tab-sends-focus-in-focus-out-focus-in](done/every-click-to-a-terminal-tab-sends-focus-in-focus-out-focus-in.md) - Every click to a terminal tab sends focus-in, focus-out, focus-in.
- [every-modified-draft-makes-each-open-window-refetch-a-list-the-server-scans](done/every-modified-draft-makes-each-open-window-refetch-a-list-the-server-scans.md) - withdrawn, did not ship: Every modified draft makes each open window refetch a list the server scans.
- [no-bounded-guest-route-harvests-the-nix-fixed-output-hashes](done/no-bounded-guest-route-harvests-the-nix-fixed-output-hashes.md) - No bounded guest route harvests the Nix fixed-output hashes.
- [no-contract-says-what-a-client-does-at-a-real-devserver-stop](done/no-contract-says-what-a-client-does-at-a-real-devserver-stop.md) - withdrawn, did not ship: No contract says what a client does at a real devserver stop.
- [root-rows-of-the-file-tree-fall-outside-the-selected-directorys-refresh-scope](done/root-rows-of-the-file-tree-fall-outside-the-selected-directorys-refresh-scope.md) - Root rows of the file tree fall outside the selected directory's refresh scope.
- [sibling-sdme-build-drivers-set-no-cpu-memory-or-time-limit](done/sibling-sdme-build-drivers-set-no-cpu-memory-or-time-limit.md) - Sibling sdme build drivers set no CPU, memory or time limit.
- [suite-tests-go-red-under-load-and-green-in-a-quiet-window](done/suite-tests-go-red-under-load-and-green-in-a-quiet-window.md) - Suite tests go red under load and green in a quiet window.
- [the-browser-suites-stalls-have-no-established-cause-and-no-built-instrument](done/the-browser-suites-stalls-have-no-established-cause-and-no-built-instrument.md) - The browser suite's stalls have no established cause and no built instrument.
- [the-connecting-page-hide-driver-creates-its-output-directory-before-it-measures-the-path](done/the-connecting-page-hide-driver-creates-its-output-directory-before-it-measures-the-path.md) - The connecting-page hide driver creates its output directory before it measures the path.
- [the-fdstore-check-blames-its-execstartpre-when-systemds-start-limit-refuses-a-restart](done/the-fdstore-check-blames-its-execstartpre-when-systemds-start-limit-refuses-a-restart.md) - The fdstore check blames its ExecStartPre when systemd's start limit refuses a restart.
- [the-launchers-test-storage-setup-lacks-the-node-26-repair-and-its-pin](done/the-launchers-test-storage-setup-lacks-the-node-26-repair-and-its-pin.md) - The launcher's test storage setup lacks the Node 26 repair and its pin.
- [the-manuals-devserver-page-opens-scrolled-to-its-embedded-demo](done/the-manuals-devserver-page-opens-scrolled-to-its-embedded-demo.md) - The manual's Devserver page opens scrolled to its embedded demo.
- [the-one-cpu-test-series-helper-refuses-a-guest-outside-the-default-sdme-state-directory](done/the-one-cpu-test-series-helper-refuses-a-guest-outside-the-default-sdme-state-directory.md) - The one-CPU test series helper refuses a guest outside the default sdme state directory.
- [the-owners-ten-display-readings-are-not-taken-and-two-have-no-team-fixture](done/the-owners-ten-display-readings-are-not-taken-and-two-have-no-team-fixture.md) - withdrawn, did not ship: The owner's ten display readings are not taken and two have no team fixture.
- [the-release-procedure-is-silent-on-a-seat-refused-the-push-of-main-and-the-tag](done/the-release-procedure-is-silent-on-a-seat-refused-the-push-of-main-and-the-tag.md) - The release procedure is silent on a seat refused the push of main and the tag.
- [the-release-procedure-names-no-ciyml-run-on-a-candidates-branch](done/the-release-procedure-names-no-ciyml-run-on-a-candidates-branch.md) - The release procedure names no ci.yml run on a candidate's branch.
- [the-sign-in-callback-listener-is-handed-to-the-runtime-blocking-and-a-debug-build-panics](done/the-sign-in-callback-listener-is-handed-to-the-runtime-blocking-and-a-debug-build-panics.md) - The sign-in callback listener is handed to the runtime blocking, and a debug build panics.
- [the-standalone-folder-prompt-for-a-draft-with-attachments-has-no-test](done/the-standalone-folder-prompt-for-a-draft-with-attachments-has-no-test.md) - The standalone folder prompt for a draft with attachments has no test.
- [the-windows-cross-check-relies-on-rustups-deprecated-toolchain-auto-install](done/the-windows-cross-check-relies-on-rustups-deprecated-toolchain-auto-install.md) - The Windows cross-check relies on rustup's deprecated toolchain auto-install.
- [three-limits-remain-on-the-workspace-hosts-release-at-a-stop](done/three-limits-remain-on-the-workspace-hosts-release-at-a-stop.md) - Three limits remain on the workspace host's release at a stop.
- [two-control-socket-diagnostics-tests-assume-a-linux-filesystem](done/two-control-socket-diagnostics-tests-assume-a-linux-filesystem.md) - Two control-socket diagnostics tests assume a Linux filesystem.
- [typing-beside-a-bullets-marker-can-run-right-to-left](done/typing-beside-a-bullets-marker-can-run-right-to-left.md) - withdrawn, did not ship: Typing beside a bullet's marker can run right to left; raised again for v0.107.0 on 2026-10-15 with the owner's reproduction.
- [watch-relists-of-one-directory-are-not-serialized-and-skip-a-listing-in-flight](done/watch-relists-of-one-directory-are-not-serialized-and-skip-a-listing-in-flight.md) - Watch relists of one directory are not serialized and skip a listing in flight.
- [wrapped-lines-of-a-bullet-do-not-align-with-the-bullets-first-line-of-text](done/wrapped-lines-of-a-bullet-do-not-align-with-the-bullets-first-line-of-text.md) - Wrapped lines of a bullet do not align with the bullet's first line of text.

### v0.105.0

Shipped 2026-10-11; see [release-v0.105.0](../release/release-v0.105.0.md). Of the thirty-three items the version held, one closed in [`done/`](done/) as shipped, the Program Status Protocol (OSC 7501), and thirty-two were carried to v0.106.0 at the owner's word that v0.105.0 ships with that item alone.

- [a-program-in-a-chan-terminal-cannot-report-its-status-osc-7501](done/a-program-in-a-chan-terminal-cannot-report-its-status-osc-7501.md) - A program in a chan terminal cannot report its status (OSC 7501).

### v0.104.0

Shipped 2026-10-09; see [release-v0.104.0](../release/release-v0.104.0.md). Of the fourteen items the version held, thirteen closed in [`done/`](done/) as shipped, three of them in part, and one as withdrawn: the fix first found only on a deleted branch, whose triage found the same web patch already on `main`, so no repair was needed. The three shipped in part are native windows across a devserver restart, whose direct-connection repair shipped while the gateway path and the macOS and Windows engines stay unobserved; the six Low findings of the v0.102 Rust review, each with a disposition, one of them a recorded cost and one a guard series run under a stand-in for the one-CPU helper; and the owner's display checklist, whose fixtures and steps exist while two readings have no team fixture and no reading was taken. Nothing moved to a later version. Each closed item is named here by the behaviour it raised; what changed for a user is in the changelog:

- [a-command-triggered-upload-with-no-gesture-opens-no-chooser](done/a-command-triggered-upload-with-no-gesture-opens-no-chooser.md) - A command-triggered upload with no gesture opens no chooser and says so only in the console.
- [a-fix-that-existed-only-on-a-deleted-branch](done/a-fix-that-existed-only-on-a-deleted-branch.md) - withdrawn, did not ship: A fix that existed only on a deleted branch.
- [drafts-and-attachments-live-inside-the-workspace](done/drafts-and-attachments-live-inside-the-workspace.md) - Drafts and pasted attachments live inside the workspace tree.
- [editor-recovery-records-live-inside-the-workspace](done/editor-recovery-records-live-inside-the-workspace.md) - Editor recovery records live inside the workspace tree.
- [eight-empty-pane-animations-wait-on-the-chan-anim-branch](done/eight-empty-pane-animations-wait-on-the-chan-anim-branch.md) - Eight empty-pane animations and a tuner page wait on the chan-anim branch.
- [ghostty-web-sends-no-focus-report](done/ghostty-web-sends-no-focus-report.md) - ghostty-web sends no focus report to the pty.
- [native-windows-across-a-devserver-restart-the-open-half](done/native-windows-across-a-devserver-restart-the-open-half.md) - Native windows across a devserver restart, the open half.
- [six-low-findings-of-the-v0102-rust-review-are-open](done/six-low-findings-of-the-v0102-rust-review-are-open.md) - Six Low findings of the v0.102 Rust review are open.
- [tests-that-fail-off-the-gates-path](done/tests-that-fail-off-the-gates-path.md) - Tests that fail off the gate's path.
- [the-owners-display-readings-need-a-checklist](done/the-owners-display-readings-need-a-checklist.md) - The owner's display readings need one checklist.
- [the-welcome-runs-webgl-on-a-software-context](done/the-welcome-runs-webgl-on-a-software-context.md) - The welcome runs a WebGL2 animation on a software WebGL context.
- [three-holds-keep-the-workspace-host-alive](done/three-holds-keep-the-workspace-host-alive.md) - Three holds keep the workspace host alive past its last owner.
- [two-more-empty-pane-animations-wait-on-the-night-sky-branch](done/two-more-empty-pane-animations-wait-on-the-night-sky-branch.md) - Two more empty-pane animations and tuned defaults wait on the night-sky branch.
- [windows-cross-check-omits-resource-and-build-user-limits](done/windows-cross-check-omits-resource-and-build-user-limits.md) - The Windows cross-check omits resource and build-user limits.

### v0.103.0

Shipped 2026-10-07; see [release-v0.103.0](../release/release-v0.103.0.md). Of the twenty-two items the version held, seventeen closed in [`done/`](done/) as shipped, one of them in part, and five as withdrawn, by the owner's ruling of 2026-10-07 that no row that can close in this version is carried: the five are observations or partial measurements that selected no repair (pending edits at a desktop hide, a drawing's picture in an exported PDF, `cs export` where the UI's export completes, the browser suite's stalls, and what a real stop of a devserver answers a client), and the one shipped in part is native windows across a devserver restart, whose shutdown half shipped. Nothing moved to a later version. Each closed item is named here by the behaviour it raised; what changed for a user is in the changelog:

- [a-dirty-tabs-first-sync-attach-overwrites-what-changed-under-it](done/a-dirty-tabs-first-sync-attach-overwrites-what-changed-under-it.md) - A dirty tab's first sync attach overwrites what changed under it.
- [a-drawings-picture-waits-on-the-engine-in-a-pdf](done/a-drawings-picture-waits-on-the-engine-in-a-pdf.md) - withdrawn, did not ship: A picture inside a drawing is still painted at the engine's timing in an exported PDF.
- [a-host-side-hide-commits-no-waiting-stroke](done/a-host-side-hide-commits-no-waiting-stroke.md) - withdrawn, did not ship: A desktop hide requests no flush of a waiting stroke before destroying the webview.
- [a-raw-devserver-restart-may-close-desktop-windows](done/a-raw-devserver-restart-may-close-desktop-windows.md) - A graceful restart of a raw devserver may close desktop windows that it should keep.
- [a-removal-does-not-hold-the-row-it-selected](done/a-removal-does-not-hold-the-row-it-selected.md) - A removal does not hold the row it selected from its selection to its lock.
- [a-root-relinked-while-mounted-cannot-be-handed-off](done/a-root-relinked-while-mounted-cannot-be-handed-off.md) - A root relinked while it is mounted cannot be handed off when no devserver record of it reads mounted.
- [a-survey-is-refused-while-a-page-reconnects-after-a-wake-gap](done/a-survey-is-refused-while-a-page-reconnects-after-a-wake-gap.md) - A survey is refused while a page reconnects after a wake gap.
- [a-window-misses-a-layout-saved-while-its-socket-was-down](done/a-window-misses-a-layout-saved-while-its-socket-was-down.md) - A window misses a layout a co-viewer saved while its socket was down.
- [a-windows-first-save-can-swallow-a-peers-unsent-split](done/a-windows-first-save-can-swallow-a-peers-unsent-split.md) - A window's first save can swallow a peer's unsent split.
- [a-workspace-dropped-mid-restore-is-mounted-again](done/a-workspace-dropped-mid-restore-is-mounted-again.md) - A workspace whose folder left the registry while a start was restoring it is registered and mounted again at the next start.
- [an-idle-codex-tab-raises-the-unseen-output-dot-on-every-switch](done/an-idle-codex-tab-raises-the-unseen-output-dot-on-every-switch.md) - An idle Codex tab raises the unseen-output dot on every switch.
- [chan-serve-serves-alone-after-an-overtaken-start](done/chan-serve-serves-alone-after-an-overtaken-start.md) - `chan serve` serves a folder alone after a devserver refused its handoff in a race with a turn-off or a forget.
- [check-62-asks-for-a-file-chooser-without-a-user-gesture](done/check-62-asks-for-a-file-chooser-without-a-user-gesture.md) - Check 62 asks for a file chooser without a user gesture.
- [cs-export-hangs-where-the-ui-export-completes](done/cs-export-hangs-where-the-ui-export-completes.md) - withdrawn, did not ship: `cs export` hangs where the same export from the UI completes.
- [focus-and-open-take-a-window-for-any-record](done/focus-and-open-take-a-window-for-any-record.md) - The launcher's Focus and Open, and the workspace app's deck, take a window for any record.
- [no-client-reads-the-devserver-stopping-code](done/no-client-reads-the-devserver-stopping-code.md) - withdrawn, did not ship: No client reads the code that a stopping devserver answers.
- [the-browser-smoke-suite-is-red-at-the-base](done/the-browser-smoke-suite-is-red-at-the-base.md) - The browser smoke suite is red before any change.
- [the-browser-suite-stalls-on-a-different-check](done/the-browser-suite-stalls-on-a-different-check.md) - withdrawn, did not ship: The browser suite stalls for ten to thirty-five seconds on a different check in every run.
- [the-chan-server-suite-holds-a-thread-plateau-the-macos-runner-refuses](done/the-chan-server-suite-holds-a-thread-plateau-the-macos-runner-refuses.md) - The chan-server suite holds a thread plateau the macOS runner refuses.
- [the-desktop-handoff-registration-takes-no-permit](done/the-desktop-handoff-registration-takes-no-permit.md) - The desktop's handoff registration holds a thread of the blocking pool with no permit.
- [the-file-browser-keeps-a-tree-whose-root-is-gone](done/the-file-browser-keeps-a-tree-whose-root-is-gone.md) - The File Browser keeps a tree whose root is gone.
- [three-browser-checks-cannot-say-why-they-failed](done/three-browser-checks-cannot-say-why-they-failed.md) - Three browser checks cannot say why they failed.

### v0.102.0

Shipped 2026-10-05; see [release-v0.102.0](../release/release-v0.102.0.md). Of the 100 items the version held, 84 closed in [`done/`](done/) as shipped and two as withdrawn, and fourteen moved to v0.103.0: nine on 2026-10-05 before the GA, two of them accepted and seven raised for a decision, and five at it, four whose remaining work carries over and one accepted measurement not taken. Each closed item is named here by the behaviour it raised; what changed for a user is in the changelog:

- [a-background-the-authority-never-took-turns-back](done/a-background-the-authority-never-took-turns-back.md) - A grid or background change that the authority never took turns back at a reattach, and the tab reads saved.
- [a-close-answered-through-another-teardown-keeps-its-closing-mark](done/a-close-answered-through-another-teardown-keeps-its-closing-mark.md) - A close answered through another teardown keeps its closing mark.
- [a-close-answers-before-the-writer-lock-is-free](done/a-close-answers-before-the-writer-lock-is-free.md) - A close or a removal beside a call whose caller left answers before the workspace is let go.
- [a-connected-record-does-not-say-whose-socket](done/a-connected-record-does-not-say-whose-socket.md) - A window's record says that a socket is live for it, not whose.
- [a-connecting-page-hide-lives-in-memory-alone](done/a-connecting-page-hide-lives-in-memory-alone.md) - A window hidden on the connecting page is hidden in the desktop's memory alone.
- [a-control-socket-close-outlives-its-client](done/a-control-socket-close-outlives-its-client.md) - A close or a removal over the control socket runs to its end whatever its client does.
- [a-desktop-recovery-entry-ends-with-its-run](done/a-desktop-recovery-entry-ends-with-its-run.md) - A local desktop window's recovery entry can become unreachable after a restart.
- [a-directory-seed-scans-the-catalog-per-node](done/a-directory-seed-scans-the-catalog-per-node.md) - A search with directory nodes scans the whole catalog once for each of them.
- [a-draft-that-does-not-parse-cannot-be-discarded](done/a-draft-that-does-not-parse-cannot-be-discarded.md) - Whether a draft drawing that does not parse may be discarded from its own dialog without a save first.
- [a-fence-in-view-decorates-every-row-of-its-block](done/a-fence-in-view-decorates-every-row-of-its-block.md) - A fence in view decorates every row of its block at each recompute.
- [a-force-closed-draft-reopens-as-a-new-draft](done/a-force-closed-draft-reopens-as-a-new-draft.md) - A draft reopened after a forced close comes back as a new draft, seeded with what its tab held.
- [a-forced-pane-close-pushes-a-waiting-stroke](done/a-forced-pane-close-pushes-a-waiting-stroke.md) - A forced pane close on a live board can push a waiting stroke that a forced tab close drops.
- [a-forget-finds-its-host-by-the-lock-record-alone](done/a-forget-finds-its-host-by-the-lock-record-alone.md) - A forget finds its host by the lock record alone.
- [a-forgets-tombstone-outlasts-its-answer](done/a-forgets-tombstone-outlasts-its-answer.md) - A devserver forget's tombstone outlasts the answer the forget gives.
- [a-gate-refusal-lists-the-routes-methods](done/a-gate-refusal-lists-the-routes-methods.md) - A gate's refusal of a wrong method lists the route's methods.
- [a-hardlink-pair-split-across-pages-is-not-joined](done/a-hardlink-pair-split-across-pages-is-not-joined.md) - A hardlink pair split across two pages of the filesystem graph is not joined.
- [a-hung-root-keeps-restored-tenants-at-503](done/a-hung-root-keeps-restored-tenants-at-503.md) - A restored root that does not answer keeps every restored tenant at 503 until its bound ends.
- [a-hung-root-takes-a-thread-per-expired-caller](done/a-hung-root-takes-a-thread-per-expired-caller.md) - A root that answers its key and then hangs takes one blocking thread per caller that gives up.
- [a-keystroke-in-a-long-paragraph-takes-200-ms](done/a-keystroke-in-a-long-paragraph-takes-200-ms.md) - A keystroke in a very long paragraph takes about 200 milliseconds.
- [a-late-off-row-outlives-a-removal](done/a-late-off-row-outlives-a-removal.md) - An off that a close writes beside a removal's unregister outlives the registry's row.
- [a-launch-urls-token-escapes-the-terminal-masker](done/a-launch-urls-token-escapes-the-terminal-masker.md) - A launch URL's token escapes the terminal's secret masker.
- [a-launcher-delete-leaves-a-devserver-record-on](done/a-launcher-delete-leaves-a-devserver-record-on.md) - A launcher delete on a devserver that the host answers still releasing leaves the devserver's record desired on.
- [a-live-drawing-save-answers-before-the-write](done/a-live-drawing-save-answers-before-the-write.md) - A save of a live drawing answers before the authority writes the file.
- [a-lock-probe-can-refuse-a-concurrent-acquire](done/a-lock-probe-can-refuse-a-concurrent-acquire.md) - A lock probe's own hold can refuse a concurrent acquire, and the daemon lock's publication still releases by a close.
- [a-missing-file-check-commits-no-waiting-stroke](done/a-missing-file-check-commits-no-waiting-stroke.md) - The missing-file check commits no waiting stroke before it reloads.
- [a-mounted-close-awaits-a-teardown-with-no-deadline](done/a-mounted-close-awaits-a-teardown-with-no-deadline.md) - A close of a mounted root awaits a teardown that has no deadline.
- [a-pick-made-before-a-board-adopts-the-scene-is-dropped](done/a-pick-made-before-a-board-adopts-the-scene-is-dropped.md) - A pick made before a board has adopted the scene is dropped.
- [a-refused-add-registers-late-and-an-on-is-not-kept](done/a-refused-add-registers-late-and-an-on-is-not-kept.md) - withdrawn, did not ship: An add refused at the bound can register later, and a launcher's on alone is restored off.
- [a-rejected-json-body-names-its-rust-struct](done/a-rejected-json-body-names-its-rust-struct.md) - A rejected JSON body's refusal repeats the deserializer's message, which names the request's Rust type.
- [a-released-commands-success-paints-over-the-deck](done/a-released-commands-success-paints-over-the-deck.md) - A released command that succeeds paints its success over what the deck shows by then.
- [a-relinked-off-row-outlives-a-devserver-restart](done/a-relinked-off-row-outlives-a-devserver-restart.md) - A relinked root's off row outlives a devserver restart as a record no list shows.
- [a-removal-forgets-its-rows-before-its-unregister-answers](done/a-removal-forgets-its-rows-before-its-unregister-answers.md) - A removal forgets its rows before its unregister answers.
- [a-reopened-broken-drawing-comes-back-clean](done/a-reopened-broken-drawing-comes-back-clean.md) - A reopened broken drawing comes back clean.
- [a-repeated-element-id-gets-a-new-id-at-every-seed](done/a-repeated-element-id-gets-a-new-id-at-every-seed.md) - An element whose id repeats in a drawing gets a new id at every seed.
- [a-reset-counts-a-reference-another-can-upgrade](done/a-reset-counts-a-reference-another-can-upgrade.md) - The reset and the import count their own reference down to one and take its drop for the lock's release.
- [a-save-fallback-writes-an-unseeded-boards-buffer](done/a-save-fallback-writes-an-unseeded-boards-buffer.md) - A save's fallback can write the buffer of a live drawing whose board never seeded over a peer's edit.
- [a-shown-browser-window-keeps-its-hidden-overlay](done/a-shown-browser-window-keeps-its-hidden-overlay.md) - A shown browser window keeps its hidden overlay.
- [a-slide-decks-pdf-lacks-the-images-it-shows](done/a-slide-decks-pdf-lacks-the-images-it-shows.md) - A slide deck's PDF lacks the images the deck shows.
- [a-stale-files-token-can-equal-the-current-one](done/a-stale-files-token-can-equal-the-current-one.md) - A standalone Files write is not shown to be refused when a change kept the file's mtime token.
- [a-stopping-devservers-report-left-four-findings](done/a-stopping-devservers-report-left-four-findings.md) - The report of the stopping devserver's order left four findings outside its items.
- [a-sync-socket-closed-before-a-frame-stays-off](done/a-sync-socket-closed-before-a-frame-stays-off.md) - Document sync and scene sync stay off for a page's life when their first connection closes before a frame.
- [a-window-close-does-not-save-first](done/a-window-close-does-not-save-first.md) - A window's close does not save first, so a drawing's last stroke waits in the recovery buffer.
- [a-workspace-search-stops-only-between-seeds](done/a-workspace-search-stops-only-between-seeds.md) - A cancelled workspace search stops between seeds and not inside one.
- [after-the-hello-a-tab-waits-for-its-snapshot-without-a-bound](done/after-the-hello-a-tab-waits-for-its-snapshot-without-a-bound.md) - After the hello a tab waits for its snapshot without a bound.
- [an-abandoned-open-recreates-removed-metadata](done/an-abandoned-open-recreates-removed-metadata.md) - withdrawn, did not ship: An open dispatched before a removal can recreate the removed workspace's metadata directories.
- [an-empty-window-deletes-a-peers-layout-it-cannot-attach](done/an-empty-window-deletes-a-peers-layout-it-cannot-attach.md) - An empty window deletes a peer's layout it cannot attach.
- [an-idle-devserver-record-is-taken-by-a-re-added-path](done/an-idle-devserver-record-is-taken-by-a-re-added-path.md) - An idle devserver record is taken by a workspace added again at the same path.
- [an-mcp-text-read-cannot-reach-past-its-cap](done/an-mcp-text-read-cannot-reach-past-its-cap.md) - An MCP text read cannot reach past its cap.
- [an-off-and-the-cli-forget-name-another-workspace](done/an-off-and-the-cli-forget-name-another-workspace.md) - The launcher's off and `chan workspace forget` can still act on another workspace after the removal's repair.
- [an-ordinary-close-or-off-lies-outside-the-row-claim](done/an-ordinary-close-or-off-lies-outside-the-row-claim.md) - An ordinary close or off lies outside what a removal's row claim guarantees.
- [an-unreceived-open-result-blocks-a-runtime-worker](done/an-unreceived-open-result-blocks-a-runtime-worker.md) - An open's result that nobody received is dropped on a runtime worker, which joins its recovery.
- [an-upload-cuts-a-name-at-its-backslash](done/an-upload-cuts-a-name-at-its-backslash.md) - An upload cuts a file's name at its backslash, and the desktop refuses an upload into a directory whose name holds one.
- [any-later-write-retires-a-recovery-entry](done/any-later-write-retires-a-recovery-entry.md) - Any later write of a file retires its recovery entry, and a live board's close causes one.
- [chan-serve-falls-back-to-a-standalone-server-the-same-lock-refuses](done/chan-serve-falls-back-to-a-standalone-server-the-same-lock-refuses.md) - `chan serve` falls back to a standalone server that the same lock refuses.
- [chan-workspace-forget-ignores-the-hosts-answer](done/chan-workspace-forget-ignores-the-hosts-answer.md) - `chan workspace forget` prints none of the host's answer and unregisters locally whatever it was.
- [forgetting-a-relinked-root-waits-four-lookups](done/forgetting-a-relinked-root-waits-four-lookups.md) - A forget of a relinked root waits on a hung root once per registry lookup.
- [four-gaps-lie-outside-a-removals-row-claim](done/four-gaps-lie-outside-a-removals-row-claim.md) - Four gaps lie outside what the design of a removal's row claim guarantees.
- [frontend-comments-narrate-history](done/frontend-comments-narrate-history.md) - Frontend comments narrate history, and dead code sits beside them.
- [how-mcp-servers-cap-a-read-is-unsurveyed](done/how-mcp-servers-cap-a-read-is-unsurveyed.md) - How other MCP servers answer a read of a file over their cap is not surveyed.
- [hybrid-nav-leaves-a-live-drawing-unsaved](done/hybrid-nav-leaves-a-live-drawing-unsaved.md) - A Hybrid Nav commit leaves a live drawing that a peer edited reading unsaved.
- [no-printed-line-opens-the-devserver-in-a-browser](done/no-printed-line-opens-the-devserver-in-a-browser.md) - No printed line opens the devserver in a browser.
- [one-question-is-answered-in-many-places](done/one-question-is-answered-in-many-places.md) - One question is answered independently in three to eight places.
- [restore-on-a-live-board-pushes-an-older-scene](done/restore-on-a-live-board-pushes-an-older-scene.md) - Restore on a live board puts an older scene on the board and pushes its appState over a peer's.
- [the-add-and-on-answer-a-foreign-lock-two-ways](done/the-add-and-on-answer-a-foreign-lock-two-ways.md) - The launcher's add and on answer another process's lock with two statuses and two sentences.
- [the-casefold-pins-run-in-no-gate](done/the-casefold-pins-run-in-no-gate.md) - The pins of a case-only rename run in no gate.
- [the-chan-crate-exports-a-test-only-module](done/the-chan-crate-exports-a-test-only-module.md) - The `chan` crate exports a module that only tests call.
- [the-control-socket-identity-names-no-library](done/the-control-socket-identity-names-no-library.md) - The control socket's identity and a terminal's environment name no library, so `cs` can reach another devserver's tenant.
- [the-deck-offers-close-on-another-hosts-window](done/the-deck-offers-close-on-another-hosts-window.md) - The deck offers Hide and Close on a window of another host's feed, and this host answers that it has no such window.
- [the-decks-close-row-keeps-the-window-session](done/the-decks-close-row-keeps-the-window-session.md) - The command deck's Close window does not discard the window's session, where the close command does.
- [the-decks-computers-orb-lights-during-each-poll](done/the-decks-computers-orb-lights-during-each-poll.md) - The deck's Computers orb lights during each poll in a window with no library.
- [the-desktop-cuts-a-download-name-at-its-backslash](done/the-desktop-cuts-a-download-name-at-its-backslash.md) - chan-desktop saves a download under the part of its name after the last backslash, on every platform.
- [the-desktop-handoff-registration-has-no-bound](done/the-desktop-handoff-registration-has-no-bound.md) - The desktop's `chan serve` handoff registers a path with no time limit.
- [the-desktop-probe-takes-a-gateway-404-as-ready](done/the-desktop-probe-takes-a-gateway-404-as-ready.md) - The desktop's probe takes a gateway's 404 as ready, so a window can load the gateway's not-found page during a tunnel's gap.
- [the-desktops-boot-restore-re-serves-its-rows-one-at-a-time](done/the-desktops-boot-restore-re-serves-its-rows-one-at-a-time.md) - The desktop's boot restore re-serves its rows one at a time.
- [the-desktops-menu-copies-a-window-outside-its-row](done/the-desktops-menu-copies-a-window-outside-its-row.md) - The desktop's New Window and Open in Browser copy the path a window stores, so a copy of a window stored outside its row stays outside it.
- [the-fdstore-e2e-prints-the-devservers-token](done/the-fdstore-e2e-prints-the-devservers-token.md) - The fd-store e2e suite prints the devserver's token into its log.
- [the-frontend-review-remainder-has-no-owner](done/the-frontend-review-remainder-has-no-owner.md) - The rest of the frontend review has no owner.
- [the-inspector-keeps-an-empty-graph-after-a-reindex](done/the-inspector-keeps-an-empty-graph-after-a-reindex.md) - The inspector keeps an empty graph after a reindex.
- [the-manifest-writer-asks-every-root-under-a-lock](done/the-manifest-writer-asks-every-root-under-a-lock.md) - The restart manifest's writer asks every workspace root's filesystem while it holds the host's routing lock.
- [the-submit-agents-name-no-muse](done/the-submit-agents-name-no-muse.md) - The submit agents name no muse.
- [the-symlinked-temp-gate-runs-no-workspace-test](done/the-symlinked-temp-gate-runs-no-workspace-test.md) - The symlinked-temp gate runs no workspace test.
- [the-terminal-pruner-saves-on-a-runtime-worker](done/the-terminal-pruner-saves-on-a-runtime-worker.md) - The terminal pruner saves the window registry under the chan home on a runtime worker.
- [the-workspace-deck-names-a-windows-root-whole](done/the-workspace-deck-names-a-windows-root-whole.md) - The workspace app's command deck names a window on a Windows host by its whole root.
- [two-registry-rows-can-name-one-directory](done/two-registry-rows-can-name-one-directory.md) - Two registry rows can name one directory, and the devserver's on route then refuses one of them.
- [two-views-disagree-on-a-windows-first-terminal](done/two-views-disagree-on-a-windows-first-terminal.md) - Two views disagree on a window's first terminal.
- [typed-and-dropped-names-disagree-on-a-backslash](done/typed-and-dropped-names-disagree-on-a-backslash.md) - The surfaces that take a typed or dropped name disagree on a backslash.

### v0.101.0

Shipped 2026-10-02; see [release-v0.101.0](../release/release-v0.101.0.md). Of its 142 items, 133 closed in [`done/`](done/) as shipped and three as withdrawn, and six moved to v0.102.0: four whose remaining work carries over and two still raised for a decision. Each closed item is named here by the behaviour it raised; what changed for a user is in the changelog:

- [a-backslash-in-a-name-reads-two-ways-on-the-wire](done/a-backslash-in-a-name-reads-two-ways-on-the-wire.md) - A backslash in a file name reads two ways on the wire.
- [a-blocking-pool-pin-passes-without-proof](done/a-blocking-pool-pin-passes-without-proof.md) - The blocking-pool pin passes for a handler that does its work on the runtime thread.
- [a-browser-show-opens-a-twin-of-a-native-window](done/a-browser-show-opens-a-twin-of-a-native-window.md) - A browser's Show opens a second window for a record that a desktop owns.
- [a-case-only-rename-leaves-a-phantom-row](done/a-case-only-rename-leaves-a-phantom-row.md) - A case-only rename leaves a phantom row on a case-insensitive volume.
- [a-click-beside-a-graph-node-clears-the-selection](done/a-click-beside-a-graph-node-clears-the-selection.md) - A click beside a graph node clears the selection.
- [a-closed-window-discards-a-connected-record](done/a-closed-window-discards-a-connected-record.md) - One window's close discards a record whose connection another window still holds.
- [a-connecting-page-close-discards-its-window](done/a-connecting-page-close-discards-its-window.md) - A close or a Disconnect on the connecting page discards a library window and reaps its terminals.
- [a-corrupt-devserver-config-re-mints-the-library-identity](done/a-corrupt-devserver-config-re-mints-the-library-identity.md) - A corrupt devserver config silently re-mints the library identity.
- [a-crash-restart-restores-a-stale-manifest](done/a-crash-restart-restores-a-stale-manifest.md) - A crash restart restores a stale sequence and tail from the manifest.
- [a-cut-paste-can-replace-the-first-moved-file](done/a-cut-paste-can-replace-the-first-moved-file.md) - A cut-paste can replace the first moved file.
- [a-destructive-confirm-focuses-its-confirm-button](done/a-destructive-confirm-focuses-its-confirm-button.md) - The shared confirm dialog focuses its confirm button, so Enter answers a destructive confirm.
- [a-draft-closed-during-its-load-is-trashed](done/a-draft-closed-during-its-load-is-trashed.md) - A draft closed before its content arrives is discarded to the trash.
- [a-drawing-library-crash-publishes-an-empty-scene](done/a-drawing-library-crash-publishes-an-empty-scene.md) - A drawing library that throws unmounts its board, and a seeded board then publishes an empty scene.
- [a-drawing-that-does-not-parse-loses-its-editor](done/a-drawing-that-does-not-parse-loses-its-editor.md) - A drawing in source mode whose buffer does not parse loses its editor.
- [a-dropped-indexers-driver-eats-recovery](done/a-dropped-indexers-driver-eats-recovery.md) - A dropped indexer's driver swallows a recovery wake.
- [a-failed-dial-makes-the-next-replay-from-zero](done/a-failed-dial-makes-the-next-replay-from-zero.md) - A failed dial makes the next terminal dial replay from zero.
- [a-failed-save-replaces-the-editor-with-its-error](done/a-failed-save-replaces-the-editor-with-its-error.md) - A save that fails replaces the file tab's editor with its message.
- [a-fresh-session-under-an-old-id-keeps-the-key-protocol](done/a-fresh-session-under-an-old-id-keeps-the-key-protocol.md) - A fresh session under an old tab id keeps the tab's key protocol.
- [a-graceful-restart-drops-output-past-its-snapshot](done/a-graceful-restart-drops-output-past-its-snapshot.md) - A graceful restart can drop output read after its last manifest write.
- [a-graceful-restarts-session-save-drops-the-terminals-session-id](done/a-graceful-restarts-session-save-drops-the-terminals-session-id.md) - A graceful restart's session save drops the terminal's session id.
- [a-hung-root-keeps-reading-running](done/a-hung-root-keeps-reading-running.md) - A mounted root that hangs, rather than errors, reads running for as long as it hangs.
- [a-hung-root-stalls-desktop-close-and-quit](done/a-hung-root-stalls-desktop-close-and-quit.md) - The desktop waits on every registered root to close a workspace, open a window or quit.
- [a-joining-snapshot-fails-during-reconcile](done/a-joining-snapshot-fails-during-reconcile.md) - A joining snapshot fails while a reconciliation runs.
- [a-kept-terminal-row-keeps-its-sessions-alive](done/a-kept-terminal-row-keeps-its-sessions-alive.md) - withdrawn, did not ship: A browser terminal window's kept row keeps its sessions alive until it is closed.
- [a-keychain-failure-freezes-a-connected-gateways-roster](done/a-keychain-failure-freezes-a-connected-gateways-roster.md) - A keychain failure freezes a connected gateway's roster without a trace.
- [a-late-fetch-after-teardown-reds-the-web-check](done/a-late-fetch-after-teardown-reds-the-web-check.md) - A late fetch after a test's teardown reds the web check.
- [a-late-http-mount-escapes-the-shutdown-sweep](done/a-late-http-mount-escapes-the-shutdown-sweep.md) - A management mount accepted just before stop can publish after the devserver's last shutdown sweep.
- [a-live-drawing-gains-appstate-keys-with-no-edit](done/a-live-drawing-gains-appstate-keys-with-no-edit.md) - A live drawing whose stored appState lacks the serializer's keys is written with no edit.
- [a-mirrored-value-focuses-an-unfocused-editor](done/a-mirrored-value-focuses-an-unfocused-editor.md) - A mirrored value focuses an unfocused editor.
- [a-mount-retry-test-races-a-wall-clock](done/a-mount-retry-test-races-a-wall-clock.md) - A mount-retry test races a five-second wall clock.
- [a-non-utf8-text-file-loses-its-backlinks](done/a-non-utf8-text-file-loses-its-backlinks.md) - A text file the workspace cannot decode loses its backlinks and is re-read on every reconcile.
- [a-pane-split-rebuilds-a-live-terminal-from-old-width-bytes](done/a-pane-split-rebuilds-a-live-terminal-from-old-width-bytes.md) - A pane split or tab move rebuilds a live terminal from bytes written at another width.
- [a-quit-can-hang-on-a-standalone-files-watch](done/a-quit-can-hang-on-a-standalone-files-watch.md) - A quit can still hang on a standalone Files window's watch.
- [a-reattach-replays-before-the-pty-takes-the-clients-size](done/a-reattach-replays-before-the-pty-takes-the-clients-size.md) - A reattach replays and redraws before the PTY takes the client's size.
- [a-redrawing-tui-never-lets-the-write-queue-drain](done/a-redrawing-tui-never-lets-the-write-queue-drain.md) - A TUI that redraws while idle never lets the write queue drain.
- [a-relinked-root-window-nests-outside-its-row](done/a-relinked-root-window-nests-outside-its-row.md) - A relinked root's handoff window nests outside its launcher row.
- [a-removal-unregisters-by-the-name-it-is-given](done/a-removal-unregisters-by-the-name-it-is-given.md) - The host's removal unregisters and purges by the name it is given, so no name reaches a restored row whose stored root resolves elsewhere.
- [a-resilience-transcript-is-dumped-before-its-readers-drain](done/a-resilience-transcript-is-dumped-before-its-readers-drain.md) - A resilience test dumps a child's transcript before its reader threads drain.
- [a-restart-replays-only-the-manifest-tail](done/a-restart-replays-only-the-manifest-tail.md) - A restart replays only the manifest's 128 KiB tail, so a fresh view reports missed bytes.
- [a-restored-terminals-close-signals-a-bare-pid](done/a-restored-terminals-close-signals-a-bare-pid.md) - The close of a restored terminal signals a process id and not the process its session started.
- [a-revocation-aborts-the-bridge-before-its-close](done/a-revocation-aborts-the-bridge-before-its-close.md) - A revocation aborts the bridge before its Close can go out.
- [a-save-after-the-shutdown-sweeps-turns-every-workspace-off](done/a-save-after-the-shutdown-sweeps-turns-every-workspace-off.md) - A save after the shutdown sweeps turns every other workspace off.
- [a-scene-snapshot-before-the-init-is-wiped](done/a-scene-snapshot-before-the-init-is-wiped.md) - A live drawing's scene snapshot applied before the drawing library's init is wiped.
- [a-scripted-reports-disable-exits-zero-having-changed-nothing](done/a-scripted-reports-disable-exits-zero-having-changed-nothing.md) - A scripted reports disable without --yes exits 0 having changed nothing.
- [a-sent-prompt-stays-editable-while-pending](done/a-sent-prompt-stays-editable-while-pending.md) - A sent prompt stays editable while it is pending.
- [a-service-spawned-extension-gets-a-bare-path](done/a-service-spawned-extension-gets-a-bare-path.md) - An extension spawned by the installed devserver gets a bare PATH, and the warning hides why it failed.
- [a-single-file-copy-skips-the-utf8-gate](done/a-single-file-copy-skips-the-utf8-gate.md) - A single-file copy skips the UTF-8 gate.
- [a-spawned-child-holds-a-lock-until-it-execs](done/a-spawned-child-holds-a-lock-until-it-execs.md) - A spawned child holds a duplicate of a workspace lock until it execs.
- [a-stalled-reader-parks-a-pool-thread](done/a-stalled-reader-parks-a-pool-thread.md) - A client that stops reading parks a blocking-pool thread.
- [a-started-mcp-tool-cannot-be-cancelled](done/a-started-mcp-tool-cannot-be-cancelled.md) - A started MCP tool cannot be cancelled and holds its root's writer lock until it returns.
- [a-stopping-devserver-says-it-is-restoring](done/a-stopping-devserver-says-it-is-restoring.md) - While a devserver stops, its startup gate answers every tenant request that it is restoring terminal sessions.
- [a-stroke-in-the-debounce-is-lost-to-a-load](done/a-stroke-in-the-debounce-is-lost-to-a-load.md) - A drawing's stroke still inside the canvas's debounce is lost when its tab loads again.
- [a-sweep-test-overran-its-ten-seconds-on-windows](done/a-sweep-test-overran-its-ten-seconds-on-windows.md) - A test of chan-library ran out its own ten-second bound once on a hosted Windows runner.
- [a-tab-copy-reseeds-over-a-first-stroke](done/a-tab-copy-reseeds-over-a-first-stroke.md) - A board reseeds when its tab is copied, and Hybrid Nav copies every tab with no commit first.
- [a-tab-list-duplicate-key-escapes-its-boundary](done/a-tab-list-duplicate-key-escapes-its-boundary.md) - A duplicate key in a tab list escapes the per-tab boundary.
- [a-test-reads-a-row-before-the-lock-is-released](done/a-test-reads-a-row-before-the-lock-is-released.md) - A devserver test reads a workspace's row before the lock that row probes is released.
- [a-test-waits-on-a-reference-and-not-on-the-lock](done/a-test-waits-on-a-reference-and-not-on-the-lock.md) - A test of the host waits on a reference and not on the lock's release.
- [a-watcher-loss-leaves-the-code-report-stale](done/a-watcher-loss-leaves-the-code-report-stale.md) - A watcher loss leaves the code report stale for the rest of the session.
- [an-admitted-tunnel-outlives-its-connection](done/an-admitted-tunnel-outlives-its-connection.md) - An ended tunnel keeps its connection, and a refused bridge tells the browser nothing.
- [an-adopted-sessions-recorded-size-can-lag-its-pty](done/an-adopted-sessions-recorded-size-can-lag-its-pty.md) - An adopted session's recorded size can lag its PTY after a restart.
- [an-attached-json-tab-skips-the-parse-check](done/an-attached-json-tab-skips-the-parse-check.md) - A JSON tab attached to a document session skips the save's parse check.
- [an-element-with-no-version-is-written-unedited](done/an-element-with-no-version-is-written-unedited.md) - A live drawing whose elements carry no version is written by a window that only opens it.
- [an-emptied-window-waits-without-a-bound](done/an-emptied-window-waits-without-a-bound.md) - An emptied window waits for its move-out without a bound.
- [an-expired-survey-cannot-be-dismissed](done/an-expired-survey-cannot-be-dismissed.md) - A survey whose request is gone cannot be dismissed.
- [an-inspector-effect-refetches-a-failing-graph-stream-without-bound](done/an-inspector-effect-refetches-a-failing-graph-stream-without-bound.md) - An inspector effect refetches a failing graph stream without bound.
- [an-mcp-read-loads-the-whole-file-before-its-cap](done/an-mcp-read-loads-the-whole-file-before-its-cap.md) - An MCP tool reads a whole file before its size cap applies.
- [an-open-with-no-bound-holds-a-hung-roots-lock](done/an-open-with-no-bound-holds-a-hung-roots-lock.md) - An open with no time limit of its own holds a hung root's lock, and a close of that root waits behind it.
- [an-unknown-window-kind-may-drop-every-window-row](done/an-unknown-window-kind-may-drop-every-window-row.md) - One unreadable window row may drop every window row.
- [co-viewers-of-a-window-keep-an-answered-survey](done/co-viewers-of-a-window-keep-an-answered-survey.md) - Co-viewers of one window keep an answered survey.
- [content-search-truncation-ignores-its-window](done/content-search-truncation-ignores-its-window.md) - Content search can report a truncated result as complete.
- [desktop-design-omits-the-root-health-probe](done/desktop-design-omits-the-root-health-probe.md) - The desktop design does not mention the root health probe.
- [devserver-root-probe-wiring-has-no-test](done/devserver-root-probe-wiring-has-no-test.md) - No test pins the devserver's root health probe.
- [four-tests-still-read-source-with-node-fs](done/four-tests-still-read-source-with-node-fs.md) - Four tests still read source with node:fs.
- [gateway-ci-misses-root-tunnel-crate-changes](done/gateway-ci-misses-root-tunnel-crate-changes.md) - Gateway CI does not run when the root tunnel crates change.
- [graph-bodies-have-no-mounted-test](done/graph-bodies-have-no-mounted-test.md) - Graph bodies have no mounted test.
- [hand-mirrored-contracts-have-no-gate](done/hand-mirrored-contracts-have-no-gate.md) - Contracts mirrored by hand across the seam have nothing checking the copies.
- [is-root-mounted-answers-from-the-first-tenant-the-key-finds](done/is-root-mounted-answers-from-the-first-tenant-the-key-finds.md) - The by-root mount query answers from the first tenant the key finds.
- [mcp-write-errors-follow-an-unpinned-display](done/mcp-write-errors-follow-an-unpinned-display.md) - Three MCP error texts follow an unpinned Display.
- [mounted-components-mutate-props-they-do-not-own](done/mounted-components-mutate-props-they-do-not-own.md) - Mounted components mutate props they do not own.
- [move-and-create-can-replace-a-new-file](done/move-and-create-can-replace-a-new-file.md) - A move or a create can replace a file created a moment earlier.
- [one-close-reason-covers-a-parked-and-a-killed-pty](done/one-close-reason-covers-a-parked-and-a-killed-pty.md) - One close reason covers a PTY parked for restore and a PTY that was killed.
- [one-hung-root-holds-up-the-whole-restore](done/one-hung-root-holds-up-the-whole-restore.md) - One hung root holds up every other restored workspace and the devserver's READY.
- [one-root-blocks-every-other-mount](done/one-root-blocks-every-other-mount.md) - One root's release budget blocks every other mount, close and remove.
- [page-break-scan-and-renderer-still-differ](done/page-break-scan-and-renderer-still-differ.md) - withdrawn, did not ship: Page-break line scan and renderer still differ on some inputs.
- [profile-workers-have-no-shutdown-owner](done/profile-workers-have-no-shutdown-owner.md) - Profile's background workers have no shutdown owner.
- [refusals-answer-in-four-shapes](done/refusals-answer-in-four-shapes.md) - A refusal answers in one of four shapes, and only one of them is the convention.
- [signing-has-no-early-credential-probe](done/signing-has-no-early-credential-probe.md) - Windows signing has no early credential probe.
- [source-text-tests-pin-spelling-not-behaviour](done/source-text-tests-pin-spelling-not-behaviour.md) - Two hundred frontend tests pin spelling, not behaviour.
- [stale-sentences-outlive-their-code](done/stale-sentences-outlive-their-code.md) - Five families of sentences still describe code that changed under them.
- [terminal-env-overrides-are-silently-dropped](done/terminal-env-overrides-are-silently-dropped.md) - Terminal env overrides for TERM, HOME, NO_COLOR and CI are silently dropped.
- [tests-signal-a-process-they-did-not-start](done/tests-signal-a-process-they-did-not-start.md) - Two tests of chan-library signal a process they did not start, and one of chan-server kills by command line.
- [the-apps-wake-path-outlives-its-mount](done/the-apps-wake-path-outlives-its-mount.md) - The app's wake path outlives its mount and a failed resume rejects unhandled.
- [the-attach-prelude-order-has-no-rust-test](done/the-attach-prelude-order-has-no-rust-test.md) - The terminal attach prelude order has no Rust test.
- [the-aur-check-could-ship-a-test-only-feature](done/the-aur-check-could-ship-a-test-only-feature.md) - Nothing pins the one packaging recipe whose shape could ship a test-only feature.
- [the-aur-check-is-killed-with-its-hosted-runner](done/the-aur-check-is-killed-with-its-hosted-runner.md) - The AUR check's release test build is killed with its hosted runner.
- [the-bulk-skip-note-calls-unknown-locked](done/the-bulk-skip-note-calls-unknown-locked.md) - The bulk-skip note calls an unknown row locked.
- [the-canonical-key-query-counts-the-terminal-tenant](done/the-canonical-key-query-counts-the-terminal-tenant.md) - The canonical-key mount query counts the terminal tenant as a workspace.
- [the-chan-cli-crate-is-one-13k-line-file](done/the-chan-cli-crate-is-one-13k-line-file.md) - The chan CLI crate is one 13,736-line file.
- [the-chan-home-fallback-trusts-var-tmp](done/the-chan-home-fallback-trusts-var-tmp.md) - The chan home fallback trusts a path under /var/tmp.
- [the-control-sockets-directory-is-believed-as-found](done/the-control-sockets-directory-is-believed-as-found.md) - The control socket's directory is believed as found, by the server that binds in it and by every client.
- [the-desktop-decodes-a-window-feed-all-or-nothing](done/the-desktop-decodes-a-window-feed-all-or-nothing.md) - The desktop decodes a devserver's window feed all or nothing.
- [the-desktop-handoff-keys-an-absent-root](done/the-desktop-handoff-keys-an-absent-root.md) - The desktop handoff keys an absent root before it creates it.
- [the-desktop-takes-ctrl-right-bracket-from-a-shell](done/the-desktop-takes-ctrl-right-bracket-from-a-shell.md) - The desktop takes Ctrl+] from a focused shell.
- [the-detached-daemon-keeps-the-launching-shells-directory](done/the-detached-daemon-keeps-the-launching-shells-directory.md) - The detached devserver daemon keeps the launching shell's directory.
- [the-devserver-stop-refuses-mounts-before-the-host](done/the-devserver-stop-refuses-mounts-before-the-host.md) - A stopping devserver refuses a new mount with a config error before its host is asked.
- [the-email-fold-merges-distinct-characters](done/the-email-fold-merges-distinct-characters.md) - withdrawn, did not ship: The grant-claim email fold merges distinct characters.
- [the-extension-proxy-forwards-to-an-exited-port](done/the-extension-proxy-forwards-to-an-exited-port.md) - The extension proxy forwards to an exited extension's port with the extension's token.
- [the-fdstore-manifest-splits-seq-and-tail](done/the-fdstore-manifest-splits-seq-and-tail.md) - The fd-store manifest reads the sequence apart from its replay tail.
- [the-gate-container-runs-as-root](done/the-gate-container-runs-as-root.md) - The build container runs the gate as root, so a fault that needs a user who is not root shows in no gate.
- [the-graph-indexer-drops-renames-and-lingers](done/the-graph-indexer-drops-renames-and-lingers.md) - The graph indexer drops a rename's destination and outlives its drop.
- [the-launcher-build-hint-cannot-run](done/the-launcher-build-hint-cannot-run.md) - The launcher-not-built hint names a command that cannot run.
- [the-launcher-says-off-beside-running](done/the-launcher-says-off-beside-running.md) - The launcher says Off beside a running status.
- [the-launchers-add-and-on-skip-the-stop-check](done/the-launchers-add-and-on-skip-the-stop-check.md) - The launcher's own add and on never ask a stopping devserver's coordinator.
- [the-linux-gate-has-no-windows-target-check](done/the-linux-gate-has-no-windows-target-check.md) - The Linux gate has no Windows-target check for the crates the Windows arm compiles.
- [the-linux-gate-runs-tests-under-a-canonical-tmpdir](done/the-linux-gate-runs-tests-under-a-canonical-tmpdir.md) - The Linux gate runs every test under a canonical temp directory.
- [the-memfd-ring-mirror-doubles-the-terminals-memory](done/the-memfd-ring-mirror-doubles-the-terminals-memory.md) - The memfd ring mirror doubles a terminal's memory and costs peak write throughput.
- [the-move-out-spare-covers-the-whole-window](done/the-move-out-spare-covers-the-whole-window.md) - The move-out spare covers the whole window.
- [the-nsis-uninstaller-stub-ships-unsigned](done/the-nsis-uninstaller-stub-ships-unsigned.md) - The NSIS uninstaller stub ships unsigned.
- [the-quit-drain-can-hang-on-a-recovery-pass](done/the-quit-drain-can-hang-on-a-recovery-pass.md) - The quit drain can hang on a mounted root's recovery pass.
- [the-root-stall-names-a-step-by-symbols](done/the-root-stall-names-a-step-by-symbols.md) - The root stall holds a named step only in a build that keeps its symbols.
- [the-scripted-team-drops-member-env](done/the-scripted-team-drops-member-env.md) - The scripted team form drops every member's env.
- [the-served-index-forgets-a-lone-rename](done/the-served-index-forgets-a-lone-rename.md) - The served index forgets the destination of a lone rename.
- [the-settings-date-format-never-saves](done/the-settings-date-format-never-saves.md) - The Settings date format never saves.
- [the-side-effect-and-error-lows-are-unread](done/the-side-effect-and-error-lows-are-unread.md) - The side-effect and error-handling lows were never read.
- [the-site-carries-a-workspace-mock-nobody-ships](done/the-site-carries-a-workspace-mock-nobody-ships.md) - The site carries a workspace mock nobody ships, and the graph tuner a fixture nobody uses.
- [the-team-poke-names-a-path-it-does-not-anchor](done/the-team-poke-names-a-path-it-does-not-anchor.md) - The team identity poke names a relative path and never says what it is relative to.
- [the-terminal-tenant-answers-for-a-home-workspace](done/the-terminal-tenant-answers-for-a-home-workspace.md) - The terminal tenant answers for a registered home workspace.
- [the-test-util-comments-omit-the-attach-seam](done/the-test-util-comments-omit-the-attach-seam.md) - The test-util comments do not name the attach seam.
- [the-web-bundles-still-build-on-node-20](done/the-web-bundles-still-build-on-node-20.md) - The web bundles still build on node 20 everywhere but Nix.
- [the-writer-lock-probe-waits-on-a-hung-root](done/the-writer-lock-probe-waits-on-a-hung-root.md) - The writer-lock probe resolves a root another process holds, so a hung one stalls the workspace lists.
- [three-inputs-have-no-size-cap](done/three-inputs-have-no-size-cap.md) - Three inputs have no size cap.
- [tower-sessions-lags-and-axum-has-a-dead-feature](done/tower-sessions-lags-and-axum-has-a-dead-feature.md) - tower-sessions is held a release behind, and axum carries a feature nothing uses.
- [two-closes-still-drop-a-drawings-last-stroke](done/two-closes-still-drop-a-drawings-last-stroke.md) - A pane close from the control client, and a window's close, can still drop a drawing's last stroke.
- [two-copies-to-one-free-name-can-collide](done/two-copies-to-one-free-name-can-collide.md) - Two copies to one free name can still collide.
- [two-exact-pins-hold-back-web-upgrades](done/two-exact-pins-hold-back-web-upgrades.md) - Two exact version pins hold back routine web upgrades.
- [two-warning-capture-tests-race-a-callsite-cache](done/two-warning-capture-tests-race-a-callsite-cache.md) - Two tests of chan-library that capture warnings fail now and then.

### v0.100.0

Shipped 2026-09-23; see [release-v0.100.0](../release/release-v0.100.0.md). All forty items closed in [`done/`](done/), and the carry-overs this round raised are under v0.101.0:

- [a-canvas-edit-made-during-an-outage-can-be-lost](done/a-canvas-edit-made-during-an-outage-can-be-lost.md) - a canvas change counts as sent only when it was sent, every session kind registers all five contract members, and a degraded session has exactly one writer.
- [a-checkbox-click-writes-a-read-only-document](done/a-checkbox-click-writes-a-read-only-document.md) - one predicate decides whether a widget may write, checking the read-only state and the editable facet, so a checkbox cannot write to a read-only document.
- [a-close-after-a-prompt-can-remove-the-wrong-tab](done/a-close-after-a-prompt-can-remove-the-wrong-tab.md) - a close identifies its tab by id after the last await and is a no-op if the tab is gone, so a prompt can no longer make it remove a neighbour.
- [a-dropped-indexer-strands-the-recovery-slot](done/a-dropped-indexer-strands-the-recovery-slot.md) - a coordinator that goes away mid-pass requeues its recovery claim, and a recovery action that keeps failing waits a cooldown between attempts.
- [a-duplicate-list-key-kills-its-panel](done/a-duplicate-list-key-kills-its-panel.md) - list keys are unique for every shape the server may send, and a render throw in a pane, an inspector section or the launcher's deck is contained with a retry.
- [a-failed-load-is-retried-forever](done/a-failed-load-is-retried-forever.md) - a failed load shows where the content would have been and is not retried until something that could make it succeed changes.
- [a-failed-revoke-looks-like-a-revoke](done/a-failed-revoke-looks-like-a-revoke.md) - a failed revoke says so next to what was not revoked, the token and grant lists stay current, and revocation is confirmed through the app's own modal.
- [a-file-tab-moved-mid-load-shows-loading-for-good](done/a-file-tab-moved-mid-load-shows-loading-for-good.md) - a load that stops leaves no tab claiming to be loading, and a tab that moved mid-load finishes or restarts its load where it now is.
- [a-move-onto-an-occupied-name-behaves-two-ways](done/a-move-onto-an-occupied-name-behaves-two-ways.md) - every move gesture refuses a collision and names the occupied path, and the overwrite confirm the server never honoured is gone.
- [a-prerelease-deb-is-spelled-with-a-dot](done/a-prerelease-deb-is-spelled-with-a-dot.md) - `requiredAssets` names the Debian form cargo-deb writes, and the rc2 and rc3 dry runs' downloaded artifacts matched it 25 of 25 with the gateway debs spelled with a tilde.
- [a-rejected-settings-write-looks-saved](done/a-rejected-settings-write-looks-saved.md) - a rejected settings write shows on its field, which returns to the server's value, and every settings write reports through one `SaveStatus` vocabulary.
- [a-replaced-root-still-reads-running-on-the-desktop](done/a-replaced-root-still-reads-running-on-the-desktop.md) - the root health probe is one function both embedders start, so the desktop reads a gone or replaced root as `unavailable` within one probe period and clears it when the directory returns.
- [a-restored-transfer-id-collides-with-a-new-one](done/a-restored-transfer-id-collides-with-a-new-one.md) - transfer ids are unique among every record the window holds, restored or new.
- [a-tab-reorder-drops-live-tab-state](done/a-tab-reorder-drops-live-tab-state.md) - cloning a tab keeps every field unless the code names it as a deliberate drop, with a test that fails when a new field is undecided.
- [a-terminal-chunk-arrives-twice-on-attach](done/a-terminal-chunk-arrives-twice-on-attach.md) - recording output and attaching take the ring under one lock, so a chunk that races an attach arrives once and a reconnect resumes from the true end of what was sent.
- [a-terminal-moved-to-another-window-loses-its-tab-state](done/a-terminal-moved-to-another-window-loses-its-tab-state.md) - a terminal moved to another window arrives with the state a reload would restore, and a payload from an older build still reattaches the shell.
- [a-timed-out-mount-closes-a-tenant-it-did-not-open](done/a-timed-out-mount-closes-a-tenant-it-did-not-open.md) - a devserver mount attempt whose bound expires compensates only for what it may have created, so a tenant something else mounted keeps its sessions and its row.
- [browser-smoke-reports-results-it-did-not-measure](done/browser-smoke-reports-results-it-did-not-measure.md) - the e2e harnesses fail or skip for a named reason when they cannot evaluate a check, record measured values, and always end with a verdict file.
- [bubble-triggers-fire-inside-existing-syntax](done/bubble-triggers-fire-inside-existing-syntax.md) - editor triggers stay out of existing images, links, heading markers and fenced code blocks.
- [chan-open-is-gone-and-forget-is-a-second-verb](done/chan-open-is-gone-and-forget-is-a-second-verb.md) - `chan open` is a spelling of `chan serve` and `chan close --forget` a spelling of `chan workspace forget`, with the same arguments, refusals and reach.
- [cs-terminal-close-acks-a-close-that-did-not-happen](done/cs-terminal-close-acks-a-close-that-did-not-happen.md) - `cs terminal close` waits within a shared deadline for every closed session's child to end and fails naming each survivor instead of acknowledging a close that did not happen.
- [document-pdf-export-measures-before-images-load](done/document-pdf-export-measures-before-images-load.md) - document PDF export measures only after every image has loaded or failed, inlines images once per export, and exports an embed as a printable link.
- [dump-skill-prints-more-than-an-agent-can-read](done/dump-skill-prints-more-than-an-agent-can-read.md) - `chan dump-skill` prints an index by default, topic pages split into indexed parts under an 8 KiB budget, and `--full` is the explicit unbounded export.
- [escape-closes-the-overlay-under-an-open-menu](done/escape-closes-the-overlay-under-an-open-menu.md) - the first Escape closes an open menu and nothing else, and focus returns to the control that opened it.
- [four-detectors-disagree-about-page-breaks](done/four-detectors-disagree-about-page-breaks.md) - `<hr class="chan-page-break">` is the one page break every surface detects, with near misses normalized on write and `@pagebreak` kept as an authoring macro.
- [frontend-gate-holes-let-broken-bundles-ship](done/frontend-gate-holes-let-broken-bundles-ship.md) - everything that ships or renders a verdict runs under a `make ci-*` target, and a release job that builds a bundle by hand asserts the bundle exists before compiling it in.
- [full-window-covers-do-not-block-input](done/full-window-covers-do-not-block-input.md) - every full-window cover blocks keyboard chords, the Ctrl+D capture and host commands through one registration, and the screensaver lock is a real boundary for its window.
- [image-actions-die-after-an-edit-above-the-image](done/image-actions-die-after-an-edit-above-the-image.md) - an image action resolves its source range from the live syntax tree when it runs, and its document listeners leave with their view.
- [no-test-pins-the-unavailable-mint-contract](done/no-test-pins-the-unavailable-mint-contract.md) - a test now pins that a registration for a mounted but degraded workspace mounts, mints one window and succeeds, with the degraded state on the window and the launcher row.
- [one-on-route-still-answers-204](done/one-on-route-still-answers-204.md) - every turn-on verb answers 200 with the workspace's launcher row, the connected-devserver route included, and refusals keep their codes and bodies.
- [rich-copy-puts-the-session-token-on-the-clipboard](done/rich-copy-puts-the-session-token-on-the-clipboard.md) - rich copy writes image URLs without the `t=` bearer, so the session token never leaves the app on the clipboard.
- [rich-prompt-submit-throws-on-plain-http](done/rich-prompt-submit-throws-on-plain-http.md) - ids are minted through one helper that works in every context chan is served in, so Rich Prompt submits on a devserver reached over plain http.
- [shortcuts-ignore-the-keyboard-layout](done/shortcuts-ignore-the-keyboard-layout.md) - letter and punctuation shortcuts follow the active keyboard layout on every surface, and the extension keyboard relay moved to v2 across chan, mobile-chat and Doom; the macOS Colemak, Dvorak and Option checks are pending for the contributor.
- [terminal-chords-run-twice-or-not-at-all](done/terminal-chords-run-twice-or-not-at-all.md) - each chord the terminal claims produces exactly one action through one rule all four dispatch points consult.
- [the-connecting-window-offers-retry-before-it-tried](done/the-connecting-window-offers-retry-before-it-tried.md) - the connecting window offers Retry only after the connection has failed or timed out, and announces state changes rather than the clock.
- [the-copr-probe-window-is-shorter-than-its-builds](done/the-copr-probe-window-is-shorter-than-its-builds.md) - the COPR publication probe waits 7,200 seconds, sized from the measured worst normal release, with trigger and verify as separate jobs.
- [the-desktop-reads-any-409-as-live-terminals](done/the-desktop-reads-any-409-as-live-terminals.md) - the desktop recognizes a live-terminals refusal by its `live_terminals` discriminator and shows any other 409 with its own message.
- [the-dl-pipeline-fails-open](done/the-dl-pipeline-fails-open.md) - the `/dl` pipeline errors on a missing tag, spells asset names once, and requires a signature for every updater payload it can publish.
- [the-rust-review-lows-were-never-triaged](done/the-rust-review-lows-were-never-triaged.md) - every one of the 116 defect-shaped Rust review lows ends in a disposition with a re-checked line, 21 of them fixed in this round, 11 refuted and the rest carried with a stated reason.
- [two-live-samples-of-one-lock-disagree](done/two-live-samples-of-one-lock-disagree.md) - the foreign-holder lock probe is three-state, so a transient open failure reads as `unknown` with its reason instead of another process holding the lock.

### v0.99.0

Shipped 2026-09-19; see [release-v0.99.0](../release/release-v0.99.0.md). No roadmap item closed and three carried to v0.100.0: the release was a thirty-cycle fix loop over a code review, run outside this roadmap, and its three raised items (the page-break detectors, the unavailable-mint contract, the COPR probe window) were not part of it. The release report and the changelog are the record of what shipped; items for that work may still be added to [`done/`](done/) from the round's archive.

### v0.98.0

Shipped 2026-08-25; see [release-v0.98.0](../release/release-v0.98.0.md). Closed items in [`done/`](done/):

- [an-empty-table-cell-breaks-the-editor-grid](done/an-empty-table-cell-breaks-the-editor-grid.md) - the editor's grid keeps the columns the source has, reading each row from its `TableDelimiter` positions so an empty cell is a cell, with the per-row text pinned against `renderMarkdown` so the editor and the export cannot drift apart again.
- [chan-serve-does-not-always-open-a-window](done/chan-serve-does-not-always-open-a-window.md) - `chan serve PATH` ends with a window on every route, minting after restore on an explicit open while boot restore still mints nothing, with devserver registration made conjunctive; the desktop focus checks need a display host and were not observed.
- [the-cs-link-bubble-outlived-its-automation](done/the-cs-link-bubble-outlived-its-automation.md) - the `cs` card, its route, its snapshot fields and its persisted preference are gone now that every supported install creates the alias; a real first open with no card was not observed on a display host.
- [a-new-deck-does-not-say-how-to-add-a-slide](done/a-new-deck-does-not-say-how-to-add-a-slide.md) - a new deck seeds the page-break instruction under its first heading, pinned by exact equality on both the frontmatter and the body.

Four items closed and none carried. The round also folded in a merged branch that keeps a workspace on a flapping network mount openable, and fixed the two defects that branch brought with it: an e2e script that failed `make shell-check`, and a transport-error classifier that made `chan-workspace` fail to compile for Windows. The second was caught by the mandatory Windows cross-check with the tag still unpushed, which four green full-tree gates could not see because the gate is Linux-only. Two follow-ups were raised into v0.99.0, one of them from checking a claim the deck item made about its own regex.

### v0.97.0

Shipped 2026-08-24; see [release-v0.97.0](../release/release-v0.97.0.md). Closed items in [`done/`](done/):

- [the-fd-budget-disengages-where-it-cannot-measure](done/the-fd-budget-disengages-where-it-cannot-measure.md) - FreeBSD reads the current process's descriptor count through `KERN_PROC_NFDS` without opening a probe descriptor, so pressure policy stays engaged on stock systems without `fdescfs`; the kernel path and live count were exercised on FreeBSD 15 arm64.
- [the-reindex-pacing-loop-can-wait-forever](done/the-reindex-pacing-loop-can-wait-forever.md) - the reserve scales to a quarter of small descriptor tables and every pacing call has a half-second backstop, so indexing degrades under pressure rather than waiting for impossible headroom; limits 64 through 256 completed on FreeBSD and macOS.
- [the-windows-cli-ships-but-is-unreachable](done/the-windows-cli-ships-but-is-unreachable.md) - the standalone x64 Windows CLI has a SHA-verified PowerShell installer, published metadata and self-upgrade, while a desktop companion still routes to NSIS; native Windows CI installs, refuses unsafe cases and completes a real self-replacement.
- [freebsd-devserver-has-no-default-service](done/freebsd-devserver-has-no-default-service.md) - `chan devserver start|status|stop|join` defaults to chan's portable daemon on FreeBSD while unknown systems still refuse; the no-flag lifecycle ran on a real FreeBSD box.

Four items closed and none carried. The round also fixed the remaining absent frontend build-stamp invalidation, serialized FreeBSD's process-global `openpty` allocation, and removed a wall-clock race from both disk-echo TTL tests. The Windows stable-URL fetch is post-tag acceptance because the endpoint cannot serve v0.97.0 before publication.

### v0.96.0

Shipped 2026-08-23; see [release-v0.96.0](../release/release-v0.96.0.md). Closed items in [`done/`](done/):

- [freebsd-is-not-a-published-target](done/freebsd-is-not-a-published-target.md) - chan publishes static FreeBSD amd64 and arm64 tarballs, `install.sh` selects both and falls back to base-system `fetch`, and `chan upgrade` resolves either; the port's build-side fixes ship with it, and the four defects intake found in the FreeBSD-only code were fixed in the round. arm64 was scoped out and added back at the close after a probe proved nightly `-Z build-std` builds the tier-3 target. No FreeBSD code in the release has been executed on either architecture, and the stock-host checks remain owner acceptance.
- [the-release-pipeline-builds-cold-and-serially](done/the-release-pipeline-builds-cold-and-serially.md) - release jobs restore the caches `main`'s CI writes and start from `release context` rather than behind validation, the validate jobs stop compiling `tauri-cli`, and the build scripts stop marking unchanged trees stale; acceptance 3 holds for the model bundle only and acceptance 4 cannot be observed until the first `main` run after this GA.
- [a-terminal-can-lose-keyboard-focus-after-macos-wake](done/a-terminal-can-lose-keyboard-focus-after-macos-wake.md) - a focused terminal accepts keyboard input after macOS wake without a tab switch, guarded so no overlay or external DOM owner is stolen from; the real WKWebView sleep/wake smoke remains owner acceptance.

Three items closed and none carried. All three arrived as finished branches and were taken through intake; the FreeBSD intake found four defects that four green dispatches had not, because the code is `#[cfg(target_os = "freebsd")]` and no test in the round could reach it, and the round's gate then found two more that review had not.

### v0.95.0

Shipped 2026-08-21; see [release-v0.95.0](../release/release-v0.95.0.md). Closed items in [`done/`](done/):

- [a-workspace-on-a-remote-devserver-cannot-be-managed-from-the-cli](done/a-workspace-on-a-remote-devserver-cannot-be-managed-from-the-cli.md) - `chan workspace serve|close|forget WS --on TARGET` (and the elevated spellings) manage a workspace on a registered, connected devserver through the desktop handoff, with refusal over guessing at every step and `--on` distinct from `--devserver`; proven against real processes under Xvfb, with the ssh control-terminal connect, the gateway arm, and real Windows pipes named as unproven.
- [the-linux-appimage-does-not-self-upgrade](done/the-linux-appimage-does-not-self-upgrade.md) - the AppImage self-upgrades on launch and from `chan upgrade`, with both drivers serialized; every release signs both AppImages and the `/dl` manifest carries the Linux updater entries.
- [the-windows-install-does-not-self-upgrade](done/the-windows-install-does-not-self-upgrade.md) - the NSIS install stages a verified installer on launch and installs it on restart or from `chan upgrade` through the companion `chan.exe`, with the passive reinstall unproven on real Windows 11 (the named gap).
- [the-chan-tree-does-not-speak-the-cs-prefix-grammar](done/the-chan-tree-does-not-speak-the-cs-prefix-grammar.md) - every level of `chan` resolves an unambiguous prefix and refuses an ambiguous one, pinned structurally.
- [the-appimage-cli-resolves-relative-paths-inside-the-mount](done/the-appimage-cli-resolves-relative-paths-inside-the-mount.md) - the AppImage shims restore the caller's directory, and the standalone transfer leg signals a lexically clean path that keeps a symlinked name.

Five items closed and none carried. Two arrived as pre-built branches taken through intake and three were raised or finished in the round; the round's close review over every commit since v0.94.0 landed its findings as fixes before the cut, and the Windows verbatim-prefix leak the owner remembered was found and fixed in the same pass.

### v0.94.0

Shipped 2026-08-19; see [release-v0.94.0](../release/release-v0.94.0.md). Closed items in [`done/`](done/):

- [cli-grammar-noun-families](done/cli-grammar-noun-families.md) - the CLI speaks noun families: `chan workspace serve|close|forget`, a pinned top-level serve/close elevation, and a devserver noun with server-side and new client-side verbs over the desktop handoff socket; no aliases and no deprecation cycle, with the remote workspace arms deferred pending an owner ruling.
- [a-standalone-window-cannot-create-drafts](done/a-standalone-window-cannot-create-drafts.md) - drafts and Rich Prompt work in standalone windows over a per-library `DraftStore` with a working flat trash, including the companion repair that makes a discarded workspace draft a restorable trash entry; workspace windows byte-identical.
- [host-minted-gateway-pats-bypass-the-app-layer](done/host-minted-gateway-pats-bypass-the-app-layer.md) - operator PAT mint and revoke ride the app layer with default expiry, audit-truthful `revoked_via_admin`, revoke parity with the owner's immediate cut, and the CLI 202 fix; the prod-host wrapper install and PAT rotation remain the host's deploy actions.
- [extensions-are-undiscoverable-and-have-no-authoring-guide](done/extensions-are-undiscoverable-and-have-no-authoring-guide.md) - `docs/extensions.md` is the extensions front door (design, bridge table, authoring walkthrough, the codified `chan-ext-*` packaging convention), linked from a new README Guides section beside the previously orphaned config reference.
- [the-api-files-alias-outlives-its-documented-removal](done/the-api-files-alias-outlives-its-documented-removal.md) - the alias is removed on the release its deprecation named, with live 404 refusal pins in both routers, refusal classifiers in the desktop and gateway, and a mount-literal source pin.
- [the-tunnel-namespace-says-usr-instead-of-proxy](done/the-tunnel-namespace-says-usr-instead-of-proxy.md) - the proxy plane speaks `proxy.{domain}` in every live document, fixture, and shipped configuration; history keeps the names it shipped with, and the live cutover is the operator's chan-prod-setup rollout.

Six items closed and none carried. Three arrived as pre-built branches taken through intake, three were raised and implemented in the round itself; the round's gate burned down five reds, two of them dynamically-built alias consumers invisible to a literal grep and three of them fallout the rename sweep could not see (mixed-case fixtures, rustfmt width).

### v0.93.0

Shipped 2026-08-18; see [release-v0.93.0](../release/release-v0.93.0.md). Closed items in [`done/`](done/):

- [one-filesystem-namespace-and-a-workspace-window-that-can-reach-it](done/one-filesystem-namespace-and-a-workspace-window-that-can-reach-it.md) - file content and transfers serve from one `/api/fs` namespace rooted at the serving tenant's capability root, `cs download` and `cs upload` behave identically in every window kind, and `/api/files` stays as an alias documented for removal in v0.94.0; the migration was 243 live references across 73 files against an item that estimated five.
- [the-linux-desktop-still-refuses-webgl-after-its-blocker-was-fixed](done/the-linux-desktop-still-refuses-webgl-after-its-blocker-was-fixed.md) - the renderer follows the desktop's own dma-buf decision instead of the operating system, delivered for the AppImage only, and the lane caught a shipping blocker in its own change that the lead had already cleared; all three pixel readings are unmeasured and named as a gap.
- [the-desktop-liveness-probe-test-is-load-sensitive-and-unexplained](done/the-desktop-liveness-probe-test-is-load-sensitive-and-unexplained.md) - the mechanism is fork-time descriptor inheritance, close-on-exec acting at exec rather than at fork, proven outside the flaky test and repaired structurally; the rig measured 0 red in 15 on unmodified code, so the acceptance is a deterministic 20-of-20 forced race rather than a rate.

Three items closed and none carried. The round also produced work no item asked for: a package-parameterised one-CPU reproduction rig, the first measured flake rates this project holds for that population (3 in 15 and 1 in 15 for two unrelated tests), a pre-existing transfer-ceiling disagreement between the browser-smoke checks and the product on unmodified code, and a bounded production reach for the liveness mechanism that `try_handoff` contains. Its two genuine gate reds were both in places a scoped check cannot see: the separate gateway workspace, which the root formatter never reaches, and stale in-tree guards that only the full `web-check` and `--all-targets` runs exercise.

### v0.92.0

Shipped 2026-08-17; see [release-v0.92.0](../release/release-v0.92.0.md). Closed items in [`done/`](done/):

- [the-gateway-has-no-canonical-desktop-to-devserver-design](done/the-gateway-has-no-canonical-desktop-to-devserver-design.md) - the gateway has one cross-component design with four parsed Mermaid diagrams, and the documentation set was checked against the live implementation rather than against its own stale claims.
- [a-terminal-renderer-can-cache-glyphs-before-its-font-loads](done/a-terminal-renderer-can-cache-glyphs-before-its-font-loads.md) - renderer construction waits for the selected bundled face and uses a stable fallback chain when it cannot load; the automated gates passed, while a separate cold-cache pixel reading was not recorded.
- [graph-from-here-on-a-directory-comes-up-without-its-files](done/graph-from-here-on-a-directory-comes-up-without-its-files.md) - a directory scope opens at the shallowest depth that contains a file, proven red then green in a browser check over the actual graph payload.
- [the-about-widget-bottom-row-touches-the-window-edge](done/the-about-widget-bottom-row-touches-the-window-edge.md) - the browser surface measured equal margins and the native window was confirmed on WKWebView; WebKitGTK was not exercised and remains a named evidence gap.
- [an-external-edit-intermittently-never-reaches-a-dirty-editor](done/an-external-edit-intermittently-never-reaches-a-dirty-editor.md) - closed without a behavior change after the non-converging arm was characterized as a correct retained conflict rather than a reconcile that never ran.

Five items closed and three carried into v0.93.0: the filesystem namespace remains `/api/files`, the desktop liveness probe still lacks a mechanism for its stale-socket false positive, and the Linux desktop still refuses WebGL by default.

### v0.90.0

Shipped 2026-08-14; see [release-v0.90.0](../release/release-v0.90.0.md). Closed items in [`done/`](done/):

- [windows-team-work-terminals-can-deadlock-on-a-startup-dsr](done/windows-team-work-terminals-can-deadlock-on-a-startup-dsr.md) - reproduced deterministically on real Windows 11 with the mechanism corrected: the `\x1b[6n` is ConPTY's own startup handshake gating every server-spawned Windows shell, not a pwsh prompt racing the SPA's reattach cursor; the library answers it on the controller's 25 ms tick after a grace an attached frontend's own report wins, the natural-exit tests are un-gated on the Windows arm, and the no-double-CPR acceptance is verified live against a frontend-silent control.
- [the-standalone-windows-cli-ships-untested](done/the-standalone-windows-cli-ships-untested.md) - chan.exe is executed by CI for the first time: a smoke on the Windows arm drives `--version`, the `DETACHED_PROCESS` daemon spawn, and named-pipe discovery plus an Identify round trip through `chan ps`, proven able to fail against a known-broken binary.
- [a-held-lock-hides-its-own-holder-record-on-windows](done/a-held-lock-hides-its-own-holder-record-on-windows.md) - the holder record is readable while the lock is held via a `writer.json` sidecar the body-first read order keeps honest, restoring `chan ps`/`chan close` holder resolution and the same-process idempotent reopen on Windows; found and fixed in the round that wrote the smoke, then amended at intake so a crash leftover can neither shadow a live holder nor authorize a steal.

Three items closed and four carried into v0.91.0: the external-edit stale read still deferred on its precondition, the WebGL present stall reframed and untouched, the frame-rate acceptance guards with no code shipped, and AUR publication still blocked upstream, re-checked unmet on 2026-08-14. The era's fixes without items entered from live use: the AppImage terminal environment reconstruction, the reverse tunnel surviving fd-pressure accept errors, and the darwin transient openpty retry. Writing the CLI smoke surfaced two defects its item had not predicted, the held-lock record and the debug-profile stack overflow, both fixed in the same round; the branch's intake review then caught the sidecar repair's own crash-leftover hole before it merged.

### v0.89.0

Shipped 2026-08-12; see [release-v0.89.0](../release/release-v0.89.0.md). Closed items in [`done/`](done/):

- [the-deck-chords-are-invisible-to-the-shortcut-registry](done/the-deck-chords-are-invisible-to-the-shortcut-registry.md) - the deck's present and preview chords become registry commands, rebindable while the shipped defaults stay, and the capture handler is gated on `builtInChordSuperseded` rather than widened to match by resolved chord.
- [assigning-an-already-held-chord-has-no-swap-path](done/assigning-an-already-held-chord-has-no-swap-path.md) - the assign dialog offers to swap a held chord, and the close review then narrowed the offer to a single-holder candidate whose holder dispatches through the override layer, after it was found to ship a fresh collision otherwise.
- [the-graph-palette-has-never-been-configurable](done/the-graph-palette-has-never-been-configurable.md) - the graph node hues are settable per colour scheme across SPA, Rust and CLI, the override rides the graph subtree rather than the document root, and a hand-edited invalid hue is dropped rather than poisoning the write.
- [settings-is-organised-by-concern-not-by-app](done/settings-is-organised-by-concern-not-by-app.md) - the overlay derives its sections from the command registry's own surface grouping, so each app's controls sit together, rebuilt on shared settings-field primitives.
- [ctrl-shift-w-closes-the-window-not-the-tab](done/ctrl-shift-w-closes-the-window-not-the-tab.md) - off macOS the chord closes the tab through the same `app.tab.close` path every window kind takes, window close moves to `Ctrl+Alt+W`, and an AltGr keydown falls through the key bridge so international character entry is not swallowed.
- [agy-submit-agent](done/agy-submit-agent.md) - Google Antigravity's `agy` CLI is a first-class submit agent across Rust and the Team Work TypeScript mirror, live-probed with a bracketed-paste-plus-CR chord; gemini stays supported and is marked for a later deprecation.
- [canonicalize-failure-has-four-answers-on-the-path-sandbox](done/canonicalize-failure-has-four-answers-on-the-path-sandbox.md) - the path sandbox fails closed on an uncanonicalizable path, the four inconsistent answers become one, and the symlink-blind lexical fallback is consolidated behind one method whose root comes from the walker; the server half stayed open after the headline repair and was closed after reading the acceptance against the tree.
- [a-failed-reset-wedges-the-workspace-behind-a-retryable-error](done/a-failed-reset-wedges-the-workspace-behind-a-retryable-error.md) - the workspace cell is restored on every fallible reset arm, so a failed reset leaves the previous workspace reachable rather than answering a permanent state as a retryable 503 forever; reproduced in-process against the unrepaired flow before any code changed.
- [chan-home-collapses-to-the-working-directory](done/chan-home-collapses-to-the-working-directory.md) - an absent OS home resolves to a named absolute path through a test seam rather than a relative one, so a process whose home does not resolve no longer writes the registry and every workspace's metadata into its working directory.
- [chan-home-is-mutated-process-globally-during-a-parallel-suite](done/chan-home-is-mutated-process-globally-during-a-parallel-suite.md) - the three named windows where tests mutated `CHAN_HOME` process-globally are closed, and an isolated library opened at an injected config path no longer sends its metadata to the ambient home.
- [watch-registration-lifecycle-test-is-load-sensitive](done/watch-registration-lifecycle-test-is-load-sensitive.md) - the process-global injection slot four tests clobbered is now a path-keyed map, and the two ignored-subtree tests inspect their own counter before accepting `Healthy`, making the registration claim positive rather than vacuous; measured 14/20 and 19/20 red before, 0/20 after, on the checked-in 1-CPU rig.
- [the-1-cpu-reproduction-rig-has-no-checked-in-form](done/the-1-cpu-reproduction-rig-has-no-checked-in-form.md) - the load-sensitive-failure reproducer every timing item had rebuilt from prose gets a checked-in form that fails closed when it cannot confirm the CPU cap from the host, reproduced cold by a second operator who had never built it.
- [indexer-timing-sites-have-no-lexical-signature](done/indexer-timing-sites-have-no-lexical-signature.md) - the three timing sites a shipped classification kept were reopened, examined, and kept on an evidence-led ruling, a conforming outcome recorded as such rather than as a failure to change anything; that half of the commit is comments only.
- [the-sdme-build-drivers-are-uncapped-and-mount-a-live-worktree](done/the-sdme-build-drivers-are-uncapped-and-mount-a-live-worktree.md) - the sdme build drivers are capped and stopped mounting the live worktree, merged from three drafts into one lane, with the storage half widened by ruling into a standing rule that every sdme container this repository creates uses the btrfs backend.
- [release-artifacts-are-labelled-gnu-and-contain-musl](done/release-artifacts-are-labelled-gnu-and-contain-musl.md) - the two sites that named the wrong libc on the Linux CLI artifacts are corrected, so a musl binary is no longer labelled gnu.

Fifteen items closed and four carried into v0.90.0: the external-edit stale read still deferred on its precondition, the WebGL present stall reframed after measurement, the frame-rate acceptance guard with no code yet, and AUR publication still blocked upstream. The round also produced a fable/ultracode close review that caught three defects the round itself introduced before they shipped (the chord-swap collision, the metadata-import 500, and the graph-palette silent write failure), and a Windows CI investigation that scoped the arm to chan-library and chan-desktop and surfaced two follow-ups now promoted into v0.90.0: a candidate ConPTY startup-DSR deadlock and the untested standalone Windows CLI.

### v0.88.0

Shipped 2026-08-10; see [release-v0.88.0](../release/release-v0.88.0.md). Closed items in [`done/`](done/):

- [browser-smoke-is-unrunnable-and-rate-based](done/browser-smoke-is-unrunnable-and-rate-based.md) - the suite runs from a clean project container through `make browser-smoke-deps` and 23 network-idle waits across 19 checks wait on the property each check consumes, so the editor is exercised in a browser at all; four of five acceptance lines met, the fifth reported unmet rather than rounded up, because `56-external-edit-matrix` reached nine of ten runs and was stopped by two defects this work uncovered.
- [chan-ps-cannot-answer-what-a-workspace-is-doing](done/chan-ps-cannot-answer-what-a-workspace-is-doing.md) - readiness, generation, required action, indexer status and queue depth are surfaced from the same values `/api/health` and `/api/index/status` already served, so the command cannot report a different truth than they do and a diagnosis that took a shell, two tokens and hand-read JSON is a five-second read; one acceptance line is only partly met because the stall it was to be demonstrated against is unreachable at this commit.
- [the-boot-overlay-locks-the-workspace-behind-its-own-index-rebuild](done/the-boot-overlay-locks-the-workspace-behind-its-own-index-rebuild.md) - a recovery or index pass that is progressing reports itself instead of locking the workspace, with `locked: false` under `readiness.state: recovering` in 80 of 80 samples on a 25,000-file workspace and content search saying it is paused rather than returning an empty result set; structurally correct and merged green but not validated by experiment, because the rig built for it does not reach the defect.
- [desktop-build-id-is-unknown-in-the-nix-package](done/desktop-build-id-is-unknown-in-the-nix-package.md) - the flake threads its guarded build id into both surfaces the package ships, `chan-desktop` itself and the `chan` binary symlinked at `bin/chan`, `chan-desktop --version` makes the app's own id readable without a display, and the assertion lives in the package smoke rather than in one eyeballed run.
- [release-dry-run-does-not-predict-the-tagged-run](done/release-dry-run-does-not-predict-the-tagged-run.md) - `DMG_VENV` and `TAURI_CLI_ROOT` move out of the cached `target/` tree into `.build-tools/`, so a step's behaviour can no longer depend on what a cache handed it, closing the class behind the v0.87.0 tag failing a job its dry run had passed on the identical tree; the audit also falsified the item's own premise, and the DMG path needs macOS so it is first exercised by the next dry run.
- [devserver-restart-destroys-the-tunnel-registration](done/devserver-restart-destroys-the-tunnel-registration.md) - the endpoint requirement no longer fires ahead of the code that recovers the endpoint from the installed unit, so `--restart` stops refusing a shell that holds the token and stops silently rewriting a tunnelled service as a local one, which destroyed the only copy of the PAT; exercised in both directions against a live supervised unit.
- [terminal-font-and-block-glyph-parity](done/terminal-font-and-block-glyph-parity.md) - **partial**: the bundled `@font-face` src is no longer absolute so the face decodes under a tenant slug instead of hiding behind a lookalike system font, and ghostty draws block elements from cell geometry; the xterm DOM renderer the Linux desktop ships still bands rules and blocks at 96.0% rule continuity and 95.2% block coverage, independently reproduced on a second machine, and the WebGL present stall that keeps that renderer in place stayed unmeasured for want of a GPU host with an Xorg session, so both residuals carry forward.
- [canvas-animations-are-software-rasterized-on-linux](done/canvas-animations-are-software-rasterized-on-linux.md) - the whole animation family, point cloud host included, paints through WebGL2 rather than the 2D canvas paths Linux software-rasterizes, and frames allocate nothing; closed on the owner's observation of the named animations running correctly on real Linux, Windows and macOS hardware, which is an observation and not a frame-rate measurement.
- [terminal-restart-env-test-is-load-sensitive](done/terminal-restart-env-test-is-load-sensitive.md) - one harness defect explains all three clustered tests: `collect_until` drained only `handle.rx` and never `handle.replay`, so the collector was missing half a contract production honours, with 5 of 8 cluster-red before the repair and 0 of 13 after under condition-matched arms on a calibrated cgroup rig.
- [control-socket-takeover-test-races-a-fixed-sleep](done/control-socket-takeover-test-races-a-fixed-sleep.md) - the fixed 25ms sleep is removed rather than lengthened and the holder's release is observable through a test seam, reproduced at 3 red in 30 runs under a 1-CPU rig and 0 in 30 after, with the repaired assertion proven able to go red.
- [doc-sessions-tests-stage-external-edits-on-the-filesystem-clock](done/doc-sessions-tests-stage-external-edits-on-the-filesystem-clock.md) - the hand-rolled 20ms sleep is gone and fourteen staging sites route through the settled `scene_sessions` construction, repaired as a structural hazard on the strength of the sleep and the precedent; the item states that no `doc_sessions` test was ever observed failing from the mtime collision in 60 rig runs, which is what it predicted of itself.
- [audit-the-workarounds-nobody-followed-up](done/audit-the-workarounds-nobody-followed-up.md) - 53 sites marked across `crates/chan-workspace/src/` with the sites found clean recorded alongside the rest so the pass carries a denominator, the fail-open specimen repaired, seven findings recorded and eight candidates registered; complete over the time-shaped signature population it declared and explicitly not over the fallback-on-failure axis those signatures cannot see.
- [one-stalled-workspace-may-block-the-others](done/one-stalled-workspace-may-block-the-others.md) - the unverified lead was falsified rather than built against: closes do not serialize, do not exhaust the runtime and are bounded, so no code changed, and the observation remains unexplained with two candidate mechanisms ruled out and a third named and uninvestigated.

Nothing reached this release without an item, but three of the thirteen were done unplanned and off the roadmap and registered after the fact so the release carries them as accepted scope rather than as unattributed lines: the canvas animation family, the `chan devserver --restart` tunnel-registration repair, and the terminal face and block glyph work. The release's other result has no item here at all, because it is a defect rather than a delivery: the browser smokes, runnable for the first time, found an intermittent stale read on the editor's external-edit convergence path on their first properly runnable execution, carried forward with a preserved reproducer rather than repaired here as [an-external-edit-intermittently-never-reaches-a-dirty-editor](done/an-external-edit-intermittently-never-reaches-a-dirty-editor.md); the v0.87.0 mtime CAS is not implicated and nothing is silently lost. Of the fourteen items in scope, thirteen shipped and one deferred: [aur-publication-is-suspended](done/aur-publication-is-suspended.md), still blocked upstream. The partial terminal item's residual carries forward as [the-webgl-present-stall-is-unmeasured-and-costs-linux-the-grid](done/the-webgl-present-stall-is-unmeasured-and-costs-linux-the-grid.md), and what the canvas item exposed about writing a frame-rate acceptance that a software stack can satisfy carries forward as [a-frame-rate-acceptance-needs-guards-that-can-fire](done/a-frame-rate-acceptance-needs-guards-that-can-fire.md). The seventeen drafts the round also produced were triaged on 2026-08-11 and their disposition is recorded in the v0.89.0 release report.

### v0.87.0

Shipped 2026-08-09; see [release-v0.87.0](../release/release-v0.87.0.md). Closed items in [`done/`](done/):

- [mtime-cas-silently-overwrites-external-edits](done/mtime-cas-silently-overwrites-external-edits.md) - the write CAS verifies the bytes the caller last saw instead of trusting a timestamp that does not always advance, closing a silent-overwrite data-loss path, with four limitations named.
- [scene-conflict-test-is-load-sensitive](done/scene-conflict-test-is-load-sensitive.md) - the mechanism named and demonstrated; the item was filed as a test defect and exposed the production data-loss path above.
- [gitignore-write-strands-the-workspace-in-recovering](done/gitignore-write-strands-the-workspace-in-recovering.md) - a watcher-requested reconcile has a driver, so a `.gitignore` write stops parking the workspace behind a boot overlay no worker would ever clear.
- [desktop-authorize-strands-the-browser-off-origin](done/desktop-authorize-strands-the-browser-off-origin.md) - the authorized browser lands on the gateway profile page instead of a dead-end loopback page, with the listener's neutrality invariant intact.
- [devserver-build-identity](done/devserver-build-identity.md) - `chan --version` and the health surface carry a build id, the server-side sibling of the desktop identity from v0.86.0.
- [submit-cannot-override-a-wrong-derivation](done/submit-cannot-override-a-wrong-derivation.md) - the agent named in `cs terminal write --submit` selects the chord, so an agent started by hand inside a shell session is reachable at all.
- [tab-commands-are-launcher-search-only](done/tab-commands-are-launcher-search-only.md) - a chosen launcher scope lists completely, the focused application's commands lead its Tab scope, and four unreachable actions are commands again.
- [window-list-is-verb-first](done/window-list-is-verb-first.md) - one Windows branch replaces the Focus/Hide/Show/Close quartet, listing each window once with the actions it can actually take.
- [load-sensitive-tests-keep-recurring-after-three-sweeps](done/load-sensitive-tests-keep-recurring-after-three-sweeps.md) - **partial**: all 49 chan-server timing sites classified with per-site justification, verified by set comparison; the repairs the same item asks for did not ship and the item says so.

The release also carried the WebKitGTK flip-face fix, which had no roadmap item: WebKitGTK ignores `backface-visibility` while Chrome honours it, so a hidden card face covered the entire window in the shipped app while every Chrome-driven check passed. Ten items were deferred to v0.88.0 above, none of them started.

### v0.86.0

Shipped 2026-08-08; see [release-v0.86.0](../release/release-v0.86.0.md). Closed items in [`done/`](done/):

- [extensions-unreachable-through-the-gateway](done/extensions-unreachable-through-the-gateway.md) - the gateway admits the exact extension capability path shape, so cookieless sandboxed-iframe fetches reach the devserver whose per-process capability check authorizes them; extensions boot through the gateway for the first time.
- [extension-errors-are-cors-masked](done/extension-errors-are-cors-masked.md) - every response leaving the extension namespace on both binaries carries the response policy, and the capability segment is redacted from both binaries' trace spans.
- [extension-capability-staleness-across-restart](done/extension-capability-staleness-across-restart.md) - extension tabs converge after a devserver restart via catalog re-resolution and frame reconciliation, proven live in a headless browser with the fix withheld and restored.
- [cs-terminal-new-cannot-spawn-an-agent-session](done/cs-terminal-new-cannot-spawn-an-agent-session.md) - cs terminal new and restart carry --command and --env on shared plumbing, so a single terminal derives an agent and a live shell tab can be repaired.
- [gateway-window-skew-presents-as-a-code-defect](done/gateway-window-skew-presents-as-a-code-defect.md) - a chan-desktop build is identifiable at runtime and advertises its native vocabulary to remotely-served pages.
- [editor-widget-tests-are-nondeterministic](done/editor-widget-tests-are-nondeterministic.md) - the fold walker refreshes on tree identity, closing a production staleness path behind three flaky tests, now deterministic.
- [large-transfer-ceiling-refinements](done/large-transfer-ceiling-refinements.md) - archives bounded by the ceiling on both arms with refuse-before-first-byte semantics; the Range and recovery gaps closed by ruling.
- [source-pins-bound-on-sibling-string-literals](done/source-pins-bound-on-sibling-string-literals.md) - all 24 dead end-bounds on unique definition-form needles, with a committed mutation probe.
- [gateway-tests-do-not-run-off-main](done/gateway-tests-do-not-run-off-main.md) - the gate executes the database-free gateway suites and states execute versus compile per step.
- [web-lock-check-destroys-node-modules](done/web-lock-check-destroys-node-modules.md) - environment-fixed with an npm >= 10 floor; the destructive premise was falsified in re-verification.

The release also carried the owner's team-config pane layout, the empty-pane mark flash, and two cross-branch composition fixups. The web-marketing-onboarding item was withdrawn to the chan-mkt repository during preparation ([done/web-marketing-onboarding.md](done/web-marketing-onboarding.md)), and aur-publication-is-suspended deferred to v0.87.0 still blocked upstream.

### v0.85.0

Shipped 2026-08-06; see [release-v0.85.0](../release/release-v0.85.0.md). Closed items in [`done/`](done/):

- [large-transfer-capability](done/large-transfer-capability.md) - the 50 MiB compiled-in write limit replaced by a configuration ceiling, with every transfer path on a process-wide admission lane and a queue bound that refuses before reading a body.
- [desktop-library-window-open-unavailable](done/desktop-library-window-open-unavailable.md) - chan-desktop opens and focuses library windows through capability-gated native commands, resolving the target library from the invoking window's own label.
- [standalone-terminal-appearance-settings](done/standalone-terminal-appearance-settings.md) - standalone terminals fetch preferences and receive live changes, so the full terminal preference set applies rather than only defaults.
- [hybrid-nav-mouse-split-affordances](done/hybrid-nav-mouse-split-affordances.md) - dragging a pane onto an edge zone previews and stages a 50/50 split, refusing an edge whose result would fall below the minimum pane size.
- [file-browser-context-menu-inspector-actions](done/file-browser-context-menu-inspector-actions.md) - one capability-driven classifier behind both surfaces, so they cannot drift apart by construction.
- [ghostty-live-output-scroll-stability](done/ghostty-live-output-scroll-stability.md) - ghostty writes and pixel-wheel input route through one viewport controller, with anchored output preserving its position.
- [ghostty-macos-trackpad-scroll-parity](done/ghostty-macos-trackpad-scroll-parity.md) - synchronous primary-screen trackpad scrolling with the xterm parity factor, pinned by test and calibrated by the owner.
- [settings-checked-checkbox-pill-border](done/settings-checked-checkbox-pill-border.md) - selected checkbox and radio pills keep the neutral border and are distinguished by background alone.
- [cs-terminal-list-queue-depth](done/cs-terminal-list-queue-depth.md) - a queue column reporting messages still waiting, with an unreported value rendering as `-` rather than `0`.
- [chan-config-key-coverage](done/chan-config-key-coverage.md) - the reader, writer, and dump derive from one key set, so a serialized field cannot reach the dump without reaching `get` and `set`.

The release also carried the ghostty overlay scrollbar correction and the withheld-native-command message, neither of which had its own roadmap item: the first entered as an owner acceptance finding and the second from diagnosing one. The gateway acceptance failure that reopened the round was version skew rather than a defect, and is registered forward as [gateway-window-skew-presents-as-a-code-defect](done/gateway-window-skew-presents-as-a-code-defect.md), which shipped in v0.86.0.

### v0.84.1

Shipped 2026-08-05; see [release-v0.84.1](../release/release-v0.84.1.md). Closed items in [`done/`](done/):

- [graph-large-workspace-render-cost](done/graph-large-workspace-render-cost.md) - a selection click no longer re-heats the layout and a settled graph paints nothing, with the selection-derived paint inputs memoised and the viewport culled.

The release also carried five fixes that entered from live use without their own roadmap items: live-only BM25 path enumeration, a pane split surviving a mid-teardown layout read, terminal chrome following a custom background, a devserver join detaching on non-TTY stdin EOF, and an honest chan-desktop window-open message with its refusal diagnostics. The desktop library-window repair behind that last one was deferred to v0.85.0 as [desktop-library-window-open-unavailable](done/desktop-library-window-open-unavailable.md).

### v0.84.0

Shipped 2026-08-05; see [release-v0.84.0](../release/release-v0.84.0.md). Closed items in [`done/`](done/):

- [cs-open-non-text-reveal-and-audio](done/cs-open-non-text-reveal-and-audio.md) - `cs open` reveals existing non-text files in the File Browser, and supported audio files gain inline and dedicated native players.
- [hybrid-nav-staged-editor-bubble](done/hybrid-nav-staged-editor-bubble.md) - queued draft and diagram intents render as removable chips, while shared structural layout changes make the transaction stale and fail closed.
- [terminal-tab-rename-reaches-inventory](done/terminal-tab-rename-reaches-inventory.md) - terminal name and group settle on the server and converge through the tab strip, session inventory, roster, selectors, and fdstore provenance.
- [terminal-editor-appearance-settings](done/terminal-editor-appearance-settings.md) - terminal font size and colours persist through server configuration, while editor font size persists in user preferences and updates live.
- [release-platform-verification](done/release-platform-verification.md) - a disposable Ubuntu sdme guest provides the mandatory Windows release cross-check alongside the macOS-capable workflow dry run.
- [graph-inspector-language-node-detail](done/graph-inspector-language-node-detail.md) - language nodes show delivery estimates and ranked directory detail, with direct navigation into a selected directory scope.
- [tests-inherit-ambient-chan-env](done/tests-inherit-ambient-chan-env.md) - tests clear ambient `CHAN_*` state, use isolated homes, and avoid rendering inherited credentials in failures.
- [rich-prompt-submit-button](done/rich-prompt-submit-button.md) - the Rich Prompt hint is a control strip whose primary action switches between submit and cancel while retaining the existing keymap behavior.
- [terminal-secret-masking-default-off](done/terminal-secret-masking-default-off.md) - secret masking defaults off for usable large scrollback replay, while explicit configuration and the existing ephemeral per-tab switch remain available.
- [sdme-ubuntu-nix-build](done/sdme-ubuntu-nix-build.md) - Nix evaluation, package builds, and smokes run from a tracked-source snapshot in a disposable Ubuntu guest rather than the host filesystem.
- [hybrid-nav-staged-destructive-actions](done/hybrid-nav-staged-destructive-actions.md) - withdrawn before implementation; destructive actions keep the established immediate action and confirmation flow.

### v0.83.4

Shipped 2026-08-04; see [release-v0.83.4](../release/release-v0.83.4.md). Closed items in [`done/`](done/):

- [gateway-served-surface-failures](done/gateway-served-surface-failures.md) - desktop windows served through the gateway read the CSRF token from an origin-scoped Tauri command instead of a cookie WebKit never exposes to JavaScript, and session re-mints publish fresh cookies into open windows, so every mutating surface works again.
- [desktop-window-outage-lifecycle](done/desktop-window-outage-lifecycle.md) - a close during a remote outage settles as closed instead of boomeranging, the connecting probe classifies responses instead of accepting any status, and the close prompt raises its own window instead of stranding behind newer ones.
- [terminal-reattach-replay-storm](done/terminal-reattach-replay-storm.md) - the reattach replay was one full-ring stream paying a per-chunk masker scan; replay writes now batch behind a single whole-buffer scan, taking a 2.1 MiB reattach from over 180 s to 2.8 s.
- [v0.83.4-bug-fixes](done/v0.83.4-bug-fixes.md) - the Rich Prompt recovers from a failed draft create with a visible error and retry, and keyboard paste is no longer suppressed on the Ghostty backend.

### v0.83.3

Shipped 2026-08-03; see [release-v0.83.3](../release/release-v0.83.3.md). Closed items in [`done/`](done/):

- [timing-test-virtual-clock](done/timing-test-virtual-clock.md) - the shutdown-grace test runs on tokio's paused clock and the indexer recovery waits ride one 30 s convergence budget, so a contended host cannot fail the gate.

### v0.83.0

Shipped 2026-08-03; see [release-v0.83.0](../release/release-v0.83.0.md). Closed items in [`done/`](done/):

- [unified-command-launcher](done/unified-command-launcher.md) - one searchable command deck rendered inline by the SPA that owns the focused window, with authority following the rendering SPA and no Tauri overlay window.
- [extensions-v1](done/extensions-v1.md) - TOML-declared extensions run as supervised subprocesses behind an iframe tab, with host capabilities and declared commands.
- [gateway-security-review](done/gateway-security-review.md) - entry-path failures made registry-independent, the identity SPA policy corrected to admit the provider avatar it renders, and strict audit-IP parsing.
- [terminal-secret-masking](done/terminal-secret-masking.md) - secret-shaped values masked in the terminal, with a malformed suffix no longer able to overwrite the user's server.toml.
- [kimi-submit-agent](done/kimi-submit-agent.md) - Kimi as a named submit agent with its own measured chord, command derivation, batching, and SPA mirror.
- [team-spawn-poke-tui-readiness](done/team-spawn-poke-tui-readiness.md) - the identity poke gates on DECSET 2004 with a bounded, named failure instead of a fixed grace.
- [cs-tunnel-single-port-shorthand](done/cs-tunnel-single-port-shorthand.md) - `cs tunnel <port>` as shorthand for `<port>:<port>`.

### v0.82.0

Shipped 2026-08-01; see [release-v0.82.0](../release/release-v0.82.0.md). Closed items in [`done/`](done/):

- [whole-file-read-elimination](done/whole-file-read-elimination.md) - every HTTP read path bounded, the indexer off the workspace lock, and range support on downloads.
- [cs-tunnel-eof-truncation](done/cs-tunnel-eof-truncation.md) - forwarded connections drain already-read bytes before closing; the item's size-threshold model was disproved by measurement.
- [parallel-suite-flake-hygiene](done/parallel-suite-flake-hygiene.md) - a poisoned lock no longer aborts the process, and the gateway idle assertion is anchored rather than padded.
- [retire-devserver-windows-endpoint](done/retire-devserver-windows-endpoint.md) - the legacy window adapter, route, wire type, and its tests are gone.
- [terminal-backend-visibility](done/terminal-backend-visibility.md) - terminals export their engine, the context menu names the live renderer, and the launcher toggles it.

### v0.80.0

Shipped 2026-07-29; see [release-v0.80.0](../release/release-v0.80.0.md). Closed items in [`done/`](done/):

- [chan-desktop-reverse-tunnel](done/chan-desktop-reverse-tunnel.md) - delivered in part: `cs tunnel` forwards TCP from the connected desktop to the devserver over direct and gateway paths with owner gating and foreground-lifetime teardown; UDP remains an explicit refusal and the broader desktop-window-command request did not ship as part of this item.
- [terminal-submit-suffix](done/terminal-submit-suffix.md) - every non-empty agent submit carries exactly one trailing newline ahead of its server-owned chord, raw writes remain byte-identical, and all logical writes refuse above 4,096 UTF-8 bytes.
- [video-preview-and-range-serving](done/video-preview-and-range-serving.md) - MP4/WebM/MOV inline and fullscreen video preview backed by bounded single-range HTTP serving; MP3 has range/content-type support while audio UI, mixed-media viewer navigation, and resumable downloads remain follow-ups.

### v0.79.0

Shipped 2026-07-26; see [release-v0.79.0](../release/release-v0.79.0.md). Closed items in [`done/`](done/):

- [gw-ctrl-plane](done/gw-ctrl-plane.md) - the gateway is administrable as a product boundary without database access: explicit user access states, a durable per-user connected-devserver limit across the proxy fleet, session and tunnel inspection and revocation, an idempotent admin API for an external account service, and account credentials separated from database roles.
- [desktop-launcher-only-menubar](done/desktop-launcher-only-menubar.md) - off macOS only the Chan Launcher window carries a native menubar; the chords the retired per-window-kind bars owned move into the per-window key bridge, and macOS routing is unchanged.
- [ghostty-terminal-backend](done/ghostty-terminal-backend.md) - ghostty-web available as an opt-in terminal backend behind `terminal.ghostty`, default off and never the default.
- [tab-rotation-across-sides](done/tab-rotation-across-sides.md) - next and previous rotate a pane's whole tab set across both Hybrid sides, and the close shortcut on an empty visible side flips to the populated side rather than only flashing the toggle.
- [wall-clock-test-flakiness](done/wall-clock-test-flakiness.md) - the self-write tests take a caller-supplied instant instead of reading the wall clock, browser check 62 asserts a load-monotone structural cap instead of a rate ceiling, and check 60 skips on an absent precondition instead of failing.

### v0.78.0

Shipped 2026-07-26; see [release-v0.78.0](../release/release-v0.78.0.md). Closed items in [`done/`](done/):

- [editor-filesystem-edit-convergence](done/editor-filesystem-edit-convergence.md) - disk-echo ring entries carry an origin, so read bytes no longer inherit the 60s protection meant for written bytes; an external restore reaches the editor in 28ms rather than 58.6s and a truncation in 407ms rather than not at all. Closes the root cause the v0.76.0 fix had only bounded.
- [desktop-linux-clipboard-and-supervisor-entry](done/desktop-linux-clipboard-and-supervisor-entry.md) - native clipboard operations run off the Tauri invoke thread, Linux holds one process-wide clipboard handle so a copy outlives the operation, and the systemd/launchd writers select a `chan`-named entry point instead of persisting the desktop binary.

### v0.77.0

Shipped 2026-07-25; see [release-v0.77.0](../release/release-v0.77.0.md). Closed items in [`done/`](done/):

- [wave3-review-deferred-lows](done/wave3-review-deferred-lows.md) - six LOW findings closed: recovery sidecars off push acknowledgements, resolved recovery collapse, typed systemd desired units plus inherited-AppImage trust, window-owned generated-download cleanup and stale reaping, the documented and pinned client-cooperative 64 KiB chunk contract, and escaped-literal gitignore pruning.

### v0.76.0

Shipped 2026-07-25; see [release-v0.76.0](../release/release-v0.76.0.md). Closed items in [`done/`](done/):

- [devserver-rebuild-storm-and-livelock](done/devserver-rebuild-storm-and-livelock.md) - the rebuild-storm class closed: one `IndexScopePolicy` across walk/index/watch/report, the rebuild generation coordinator, `.gitignore` honoring, and the storm harness green including overflow injection and post-restart convergence.
- [workspace-open-reconcile-off-mount-path](done/workspace-open-reconcile-off-mount-path.md) - `Workspace::open`'s reconcile moved onto a supervised, cancellable recovery worker off the mount path.
- [gitignore-aware-exclusions](done/gitignore-aware-exclusions.md) - `.gitignore` (nested, anchored, negation) honored as the base scope layer beneath `index_excluded_dirs`.
- [devserver-startup-journal-branch-rework](done/devserver-startup-journal-branch-rework.md) - reworked as the devserver startup state machine: `starting` rows before spawn, persisted intent + generation, supervised restore, fdstore ahead of serving terminals, no premature READY.
- [editor-external-restore-echo-swallow](done/editor-external-restore-echo-swallow.md) - the echo ring re-checks after its TTL instead of clearing the observation; browser smoke check 57 ungated.
- [upload-download-budgets](done/upload-download-budgets.md) - bounded streaming transfers (server byte stream, terminal download, desktop native) and bounded 2-download/1-upload concurrency.

### v0.75.0

Shipped 2026-07-24; see [release-v0.75.0](../release/release-v0.75.0.md). Closed items in [`done/`](done/):

- [loopback-redirect-desktop-signin](done/loopback-redirect-desktop-signin.md) - RFC 8252 loopback redirect + PKCE replaced the `chan://` scheme, fixing desktop sign-in on Linux and Windows.
- [windows-deeplink-second-instance](done/windows-deeplink-second-instance.md) - closed as subsumed: the `chan://` scheme and deep-link plugin were removed outright.
- [drop-self-built-desktop-packages](done/drop-self-built-desktop-packages.md) - the unmaintained self-built Tauri `.deb`/`.rpm` are gone; COPR/PPA/AUR is the desktop package channel.
- [terminal-mouse-toggle](done/terminal-mouse-toggle.md) - per-terminal `terminal.mouse_capture` toggle.
- [bug-reports](done/bug-reports.md) / [bug-fixes](done/bug-fixes.md) - the v0.75.0 editor/slides/devserver/terminal bug-fix round and its report bucket.
- [cleanups](done/cleanups.md) - survey `[F]` reduced to a pure will-follow-up signal; browser-smoke CHAN_HOME sandboxing.

### v0.74.0

Shipped 2026-07-22; see [release-v0.74.0](../release/release-v0.74.0.md). Closed items in [`done/`](done/):

- [distributed-proxy-control-plane](done/distributed-proxy-control-plane.md) - the gateway coordinates devserver-proxies through one authenticated control service, replacing uncoordinated singletons.
- [distributed-proxy-control-plane-hardening](done/distributed-proxy-control-plane-hardening.md) - the accepted security hardening (Ed25519 admission leases, opaque sessions, durable revocation) shipped with it.
- [distributed-proxy-control-plane-implementation-security-review](done/distributed-proxy-control-plane-implementation-security-review.md) - the independent adversarial re-review that cleared the hardening to merge.
- [open-routing-multiple-local-instances](done/open-routing-multiple-local-instances.md) - `chan open` routes deterministically when several local instances run.
- [terminal-submit-chord-authority](done/terminal-submit-chord-authority.md) - the server owns the submit chord and `cs terminal list` shows each session's derived agent.
- [control-terminal-wake-rerun](done/control-terminal-wake-rerun.md) - a macOS wake no longer re-runs the devserver connect script on the control terminal.
- [devserver-token-rotation](done/devserver-token-rotation.md) - the devserver bearer token rotates by verb and by age, and stays out of WebView snapshots.
- [markdown-heading-detection-in-fences](done/markdown-heading-detection-in-fences.md) - fold chevrons no longer appear beside `#` comments in fenced code; headings come from the syntax tree.
- [release-asset-verification-coverage](done/release-asset-verification-coverage.md) - the release-asset verifier single-sources the required list and requires the Windows artifacts.
- [aur-publish-verification-race](done/aur-publish-verification-race.md) - the AUR post-push RPC check is advisory, not a false red.
- [copr-build-provenance](done/copr-build-provenance.md) - a frozen-main window plus a publication-provenance probe for COPR.
- [aur-aarch64-publication-gate](done/aur-aarch64-publication-gate.md) - withdrawn: aarch64 AUR CI validation was removed rather than made a gate; the aarch64 PKGBUILD still ships.

### v0.73.0

Shipped 2026-07-20; see [release-v0.73.0](../release/release-v0.73.0.md). Closed items in [`done/`](done/):

- [launcher-flip-pane](done/launcher-flip-pane.md) - the Command Launcher's dead "Flip pane" row works; the overlay stack reconciles at close.
- [terminal-queue-drain-gemini-opencode](done/terminal-queue-drain-gemini-opencode.md) - OpenCode batches its queued terminal notifications; Gemini measured and deliberately kept a boundary.
- [packaging-aarch64-validation](done/packaging-aarch64-validation.md) - delivered in part: the COPR aarch64 evidence is harvested and the item's original premise retired; the AUR gating remainder carries forward.



### v0.72.0

Shipped 2026-07-20; see [release-v0.72.0](../release/release-v0.72.0.md). Closed items in [`done/`](done/):

- [terminal-write-queue-drain](done/terminal-write-queue-drain.md) - queued terminal notifications reconcile in one agent turn, with a reported queue depth.
- [hyperscale-support](done/hyperscale-support.md) - CentOS Stream COPR packaging for `chan` and `chan-desktop`.
- [aur-support](done/aur-support.md) - Arch AUR packaging for `chan` and `chan-desktop`.
- [dump-skill](done/dump-skill.md) - `chan dump-skill` prints an agent-facing manual of chan's whole surface.
- [packaged-desktop-upgrade-refusal](done/packaged-desktop-upgrade-refusal.md) - a distro-packaged build refuses self-upgrade in every personality.

### v0.71.0

Shipped 2026-07-19; see [release-v0.71.0](../release/release-v0.71.0.md). Closed items in [`done/`](done/):

- [terminal-gemini-opencode](done/terminal-gemini-opencode.md) - OpenCode as a first-class terminal agent.
- [tauri-permission](done/tauri-permission.md) - authenticated exact-origin desktop native trust.
- [chan-workspace-graph-fix](done/chan-workspace-graph-fix.md) - unified workspace search and graph traversal.
- [chan-upgrade-release-history-fix](done/chan-upgrade-release-history-fix.md) - `chan upgrade --version` resolves the last five GA releases.
- [cosmetics](done/cosmetics.md) - editor light-codeblock and dark-selection fixes.
- [release-flow](done/release-flow.md) - the team/roadmap + team/release process migration.

## See also

- [`../README.md`](../README.md) - how chan is developed: proposing, teaming, and shipping an item.
- [`../release/README.md`](../release/README.md) - the release history and its conventions.
- [`../../.agents/skills/release/SKILL.md`](../../.agents/skills/release/SKILL.md) - the executable release procedure.
- [`../../.agents/playbook.md`](../../.agents/playbook.md) - operational lessons distilled across the project.
