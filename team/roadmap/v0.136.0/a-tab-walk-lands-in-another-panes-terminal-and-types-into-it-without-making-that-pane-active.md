# A Tab walk lands in another pane's terminal and types into it without making that pane active

Status: accepted by the owner on 2026-11-26 (the last section); not started. Not built in v0.135.0, so the GA commit moves it to the next version (D125). Moved to v0.136.0 at the v0.135.0 GA on 2026-11-27. Built in v0.136.0 on 2026-11-27 and 2026-11-28 (the last section): a terminal outside the active pane leaves the Tab order; read red at the base and green at the tip in a guest's Chrome and on WebKitGTK, WKWebView unread.

Record: found outside [the unfocused-survey row](../done/a-survey-over-an-unfocused-pane-takes-tab-and-its-keys.md) while that row was reviewed. The review of its first range noted that browser check 348's walk ends on pane A's terminal `TEXTAREA` at step 2 with pane B still the focused pane, and that whether typing there reaches A's PTY was not established (`dev/v0135-team/reviews/review-u5.md`, "Outside the row"); the lead recorded it for the owner (`dev/v0135-team/decisions.md`, D21). The WebKitGTK reading answered that question (D123 item 3), and the owner's Mac reading found the same in WKWebView (D124 item 2).

## What is there now

Read at `aabb9d039`, by reading, except the readings named.

- The terminal widget makes its host element focusable with `tabindex="0"` when it has none (`web/packages/ghostty-web-ng/lib/terminal.ts:401-403`) and gives its hidden input textarea `tabindex="0"` (`:434`). By reading, every mounted terminal of every pane is in the page's Tab order. Once a terminal holds the keyboard it takes Tab and Shift+Tab as its own keys (the owner's Mac reading, check 5, third session).
- A pane becomes the active pane on a press: its `mousedown` calls `setActivePane` (`web/packages/workspace-app/src/components/Pane.svelte:1514-1523`). A focus that arrives by sequential navigation moves nothing: the terminal tab's `focusin` only records which of its own surfaces holds the keyboard (`noteKeyboardSurface`, `web/packages/workspace-app/src/components/TerminalTab.svelte:872-877`, bound at `:3370`).
- Read in three engines, each with pane B active and a survey up over pane A's terminal, the unfocused-survey row's setup:
  - Chrome, browser check 348: Shift+Tab from B's tab label reaches A's terminal textarea at step 2 (review-u5, above). Typing was not read there.
  - WebKitGTK 2.52.6 in an isolated Ubuntu 26.04 guest at `08b5a96d1`: Shift+Tab from B's tab label passes B's close button, B's other tab label and the pane divider and lands in A's terminal textarea; the active pane stays B, and a typed `zq` reaches A's PTY while A's survey stays unanswered (`dev/v0135-team/evidence/reports/v0135-173-webkitgtk-ops-report.md`, check 5, "Adjacent defect"; `dev/v0135-team/evidence/v0135-173-webkitgtk/item3/walk.log`, the adjacent reading at 20:42:54Z; screenshot `item3/c5-08-keys-in-pane-a.png`).
  - WKWebView on the owner's Mac at `5915fd54f`: a forward Tab walk from B's tab label passes B's close button, its side toggle and the menu button and lands in A's terminal while `cs pane list` still names B active; the `zq` typed next reaches A's PTY (`7a 71`) (`dev/v0135-team/evidence/owner-mac-results-v0135.md`, check 5, "Adjacent defect").
- That a Tab walk reaches another pane's terminal with no survey up is by reading: the widget's `tabindex` does not depend on a survey. No reading has been made without one.

## Desired contract

1. A terminal in a pane that is not the active pane is not reachable by sequential keyboard navigation: its host element and its input leave the Tab order while their pane is not active, and return to it when the pane becomes active.
2. A press on such a terminal makes its pane the active one and gives the terminal the keyboard, as today.
3. The active pane's terminals, a window with one pane and Tab inside a terminal that holds the keyboard (which goes to its program) behave as today.

## Boundaries

- The terminal's Tab order (the widget's `tabindex`, or the tab that mounts the widget in `TerminalTab.svelte`) and its tests. The active-pane rule in `Pane.svelte` and the keyboard-owner arbiter are consumed, not changed.
- Other panes' tab strips and their buttons stay in the Tab order. The survey card's own rule belongs to the unfocused-survey row and is not touched.

## Acceptance

1. Mounted tests, red at the base: two panes with a terminal each and pane B active; A's terminal host and input read `tabIndex` -1 and B's 0; once A is made active by a press, the reverse. One mutation that drops the rule turns them red.
2. A browser check in an isolated guest, with no survey up and then with one over pane A: Tab and Shift+Tab walks from B's tab label never land in A's terminal, and a key typed after the walk never reaches A's PTY. Red at the base, green at the tip.
3. The same walks on WebKitGTK in an isolated guest and in WKWebView on the owner's Mac, the two engines where typed keys reached the inactive pane.

## The options as drafted

- (a) A terminal outside the active pane leaves the Tab order (recommended: it closes the path the readings found and keeps the rule the unfocused-survey row kept, that sequential focus never moves the active pane).
- (b) Focus that enters a terminal makes its pane the active pane, as a press does. The unfocused-survey row named this a new precedent: nowhere else does Tab across panes move the active pane.
- (c) A guard that sends no typed key from a terminal outside the active pane, with the Tab order left as it is: the walk still lands there, on a terminal that answers nothing.

## Accepted, 2026-11-26

Accepted by the owner on 2026-11-26 ("app and workspace recommendations are good to me", `dev/v0135-team/decisions.md`, D125), answering the candidate rows of the round's hand-back (`dev/v0135-team/handback.md`, section 7, "Tab across panes"). Drafted as a lead document and not built in v0.135.0, so the GA commit moves it to the next version (D125). The options above are the lead's draft, with (a) recommended; the owner's word did not choose among them.

## Decided, 2026-11-27

The owner chose option (a) on 2026-11-27 ("1. option a"), asked by the session that prepared the v0.136.0 round: a terminal outside the active pane leaves the Tab order. Options (b) and (c) are not built.

## Built, 2026-11-28

Built on `v0136/u1-taborder` (`3d6b76cf1..947561467`), merged into `v0136/int` as `d1daf2d4f`. Its reviews' fixes on `v0136/u1-followup` (`ddee52560..d41601c03`) merged as `939ef20f8`; the next round's (the host's `tabindex` at disposal, check 353's start press) came with find's waiting press on `v0136/u5-guard3` (`939ef20f8..040c4ad0f`), merged as `fa5a05a97`; the widget README's wording for an equal later value came with `83abbf371`; and the design note on `v0136/design-notes2` (`986e225fc..36633f40d`), with check 234's repair, merged as `57b9cacc8`. Option (a) is the one built. The widget gains `setSequentiallyFocusable(focusable)`, which writes `tabindex="-1"` or `"0"` on its host and its hidden input; asked before `open()`, it holds the value, and `open()` writes it on the host first and on the input before attaching it, so a terminal asked out never shows a `"0"`. The input is created inside `open()`, so an app-only rule could not reach it. Disposal takes the host's `tabindex` back only while the host still holds the value the widget last wrote. The terminal tab calls the method with its `focused` state (its tab active on the visible side of the focused pane) before the widget opens and whenever that state changes. The active-pane rule in `Pane.svelte` is not changed: a press on a terminal outside the active pane makes its pane active and gives the keyboard to the terminal. The workspace app's design notes (`src/design.md`) say which surfaces leave the Tab order and which stay.

- Acceptance 1: mounted tests in `Terminals.tabOrder.test.ts`, with two panes and pane B active, red at the base: 4 of 7 cases failed at the tests' own commit (A's host and input read `"0"`/0 with B active; after a press on A, B read `"0"`/0; after B was made active again, A read `"0"`/0; a MutationObserver over A's opening saw `tabindex=0` on host and input). At the tip the same cases pass with their expectations unchanged, beside a Retry case in `TerminalTab.loadFailure.test.ts` and the widget's own cases in `terminal.focus.test.ts`. The mutation that drops the rule (no call before `open()` and no effect) turns the four red. Contract 2 and contract 3 are pinned in the same file: the press case, the active pane's terminal, a window with one pane, and Tab and Shift+Tab in the active pane's terminal going to its program as `"\t"` and `"\x1b[Z"`.
- Acceptance 2: browser check 353 in a guest's Chrome. In the first reading, at `947561467`, with the terminal tab restored to the base, the backward and survey-backward walks from B's tab label landed in A's terminal and the typed bytes reached A's PTY. Three planted reds read red too, and the tip was green alone and beside 348 and 266. Its reviews then made the forward legs able to fail, added walks forward from A's tab label, and gave every leg its own start state. In the readings at `d41601c03` and `040c4ad0f`, the base's terminal tab failed four of the seven legs (backward, survey-backward, forward-from-a, survey-forward-from-a), each landing in A's terminal with bytes in A's PTY. Every planted red read as predicted. Among them, with `Pane.svelte`'s press activation removed, four legs read a product failure (a press on B's terminal left the active pane), not an environment result. At `040c4ad0f` the tip passed every leg, alone and beside 348 and 266, and the terminal suite passed with one check skipped by design. At `d41601c03` the suite's reds were checks 215 (a Files-listing re-render race) and 333, both outside this range. Each passed 3 of 3 alone at that range's base and tip, and 215 passed 3 of 3 again at `040c4ad0f` after its retry fix.
- Acceptance 3, WebKitGTK: a Chan Desktop driver (`scripts/e2e/desktop-observations/tab-order-native.mjs`, on `v0136/u1-webkit`, `c0ccac3fb..95f03cfe0`, merged as `0950ffae0`) in an isolated desktop guest. At `95f03cfe0` all eight legs passed: forward, backward, survey-forward, survey-backward, forward-from-a, survey-forward-from-a, program-tab and control. With the driver over `3d6b76cf1`, backward, survey-backward, forward-from-a and survey-forward-from-a failed and the other four passed.
- Acceptance 3, WKWebView: line 1 of the owner's Mac walk (`owner-mac-checks-1.md`, build A, `v0136/int` at `c0ccac3fb`) reads the fix; the base reading in WKWebView is the v0.135.0 reading above. It has not been run.

Not read: WKWebView on the owner's Mac (acceptance 3's other half). The design note's clause that a press gives the keyboard to the Rich Prompt's composer while one is shown has no test; a Linux middle press on a terminal out of the Tab order (`focusFromMiddlePress`) has no mounted case. Outside this row and not changed: the rest of a terminal tab in an inactive pane stays in the Tab order (its find bar, the reload notice's Dismiss button, the tmux consent banner's answers, the load-failure card's buttons, its Details inspector and its Rich Prompt's composer). Escape in such a pane's open find bar, or Dismiss on its reload notice, gives the keyboard to that terminal while its pane stays inactive (`focusTerminal` asks the keyboard owner, not `focused`), so a typed Enter reaches its PTY. Both are a candidate row for the owner.
