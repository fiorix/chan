---
name: webdev
description: >-
  Frontend and web app work, especially TypeScript, Svelte 5, Vite,
  SPA architecture, browser APIs, CodeMirror 6, and Rust-backed web frontends.
when_to_use: >-
  Building or reviewing the chan SPA (`web/`), the marketing site, or
  any browser/WebView surface; deciding shell vs feature boundaries, command and
  keyboard model, or Tauri host readiness.
---

# Web Development

Build lean, maintainable browser software. Treat HTML, CSS, browser APIs, and the app's interaction model as the platform. Add framework and package weight only when it earns its keep.

## The web workspace

`web/` is one npm workspace with five packages: `@chan/workspace-app` (the per-workspace SPA chan-server embeds), `@chan/launcher` (the Computers screen, built into `web-launcher/dist`), `@chan/profile` (the gateway identity SPA), `@chan/web-shared` (the API client, keyboard model, command deck and shared chrome the SPAs import), and `@chan/marketing` (the chan.app site and manual). Each package runs `svelte-check` as `check` and `vitest run` as `test`; `make web-check` gates all four app packages and `make web-marketing-check` the site. The workspace app's design is `web/packages/workspace-app/src/design.md`.

## Current Default Stack

- Vite, Svelte 5, TypeScript, CodeMirror 6.
- SvelteKit only when routing, SSR, server actions, or file-based app structure are actually useful. For a Rust-served SPA, plain Vite is enough.
- Component CSS plus shared CSS variables (`@chan/web-shared/theme.css`). Tailwind only if already present.
- Native `fetch` behind a typed transport/client boundary. No Axios by default.
- `@lucide/svelte` for icons.
- Vitest for unit tests, svelte-check for Svelte/TypeScript validation.

## Svelte 5 Rules

- Use runes mode deliberately: `$state`, `$derived`, `$effect`, `$props`, `$bindable`.
- Prefer `$derived` for derived data. Do not use `$effect` to synchronize state that can be computed.
- Use `$effect` only for side effects: DOM integration, subscriptions, timers, network calls, third-party imperative libraries. Return cleanup functions.
- Keep `$effect` state writes rare and justified; avoid update loops.
- Use `.svelte.ts` modules for shared reactive state when a feature needs cross-component state. Keep modules focused by concern.
- Avoid React patterns: no hook-shaped abstractions, no prop drilling where a small state module or context is clearer, no component trees that exist only to shuttle callbacks.
- Use typed `$props()` destructuring. Use `$bindable` sparingly; bound props are for true two-way component state such as inputs, resize widths, and open state, not general data flow.
- Use snippets for reusable render regions when component extraction would add ceremony without a clearer boundary.

## Vite Rules

- Keep `vite.config.ts` short. Prefer Vite defaults and official plugins.
- Treat `index.html` as source and the app entry point.
- Use Vite env variables only with the `VITE_` prefix; never put secrets in frontend env.
- Keep assets in the Vite asset pipeline unless they are true public root assets.
- Split heavy routes/surfaces with dynamic imports when initial bundle size or startup cost warrants it.
- For Rust-backed apps, build static assets that Rust serves or embeds. Use a dev proxy only as a development convenience.

## CodeMirror 6 Rules

- Respect CM6's model: immutable `EditorState`, transactions, facets, extensions, state fields, view plugins, decorations.
- Do not mutate CodeMirror state or DOM directly. Dispatch transactions or use documented extension points.
- Use compartments for dynamic configuration such as language, theme, read-only, keymaps, line wrapping, or feature toggles.
- Use state fields for editor-owned state that must track transactions.
- Use view plugins for shallow DOM-facing views over editor state. Implement cleanup in `destroy`.
- Use decorations/widgets for presentation. Keep the markdown/source document as the single backing document; WYSIWYG is a presentation layer.
- Keep keymaps explicit and ordered. Use precedence when a feature-specific keymap must beat defaults.
- Destroy EditorView instances on unmount.

## Baseline App Shell

- A workspace acts like a small window manager: panes, tabs, split panes, active focus, drag resize, session restore.
- Feature surfaces are window-level overlays: files, search, graph, settings, modal prompts, disconnect and auth states.
- Overlays share shell behavior: backdrop, stacking, Escape handling, safe-area gutters, maximized/restored sizing, animation policy.
- Overlay chrome convention: maximize/restore on the left, primary title/context in the center, hamburger/actions and close on the right, an optional right inspector, an optional left navigation/outline pane.
- Do not bake modal assumptions into feature internals; an overlay may later float, detach, or change z-order and placement.

## Shell Architecture

- Separate shell primitives from feature bodies: `OverlayShell` (backdrop, stacking, panel sizing, safe-area rules), `Inspector` (resizable side-pane chrome only), `HamburgerMenu` (one menu primitive), and feature components, which own data loading, body rendering, and action lists.
- The app root owns global overlays and global keyboard handling.
- The overlay stack is central; Escape closes the one topmost overlay, not every mounted overlay.
- Menus are command surfaces. The header hamburger and the right-click context menu render the same action list.
- Preserve native context menus in text inputs unless the app provides a better editor-specific command menu.
- Use portals for fixed menus/popovers when transformed ancestors would break viewport positioning.

## Command And Keyboard Model

- Maintain a central shortcut/command registry.
- Stable command ids are the contract. Chords are platform-specific bindings to those ids.
- The registry feeds browser key handling, native/Tauri key remapping, visible menu chord labels, shortcut tables, and the generated CLI help text (`make shortcuts-check` diffs the generator's output against the `chan serve --help` table).
- Match browser-reserved chords honestly. Use web fallbacks where browsers own shortcuts; let native shells intercept OS/browser-reserved chords and dispatch command events.
- Prefer `KeyboardEvent.code` when modifier keys can change `key`, especially Option/Alt on macOS.
- Commands are invokable from keyboard, menu, context menu, and host bridge without duplicating behavior.

## Tauri And Host Readiness

- Keep the SPA usable in a normal browser.
- Native wrappers add capabilities through a small host bridge that dispatches stable command events and injects platform metadata.
- Prefer one HTTP/WebSocket transport and one typed API surface across browser and native. Do not split protocol paths unless it removes real complexity.
- Avoid `window.prompt` and `window.confirm`; use in-app modals that work in WebViews.
- Keep native detection localized to host integration and presentation labels.

## Organization

- Keep modules aligned by responsibility, not by framework artifact type.
- Shared state modules expose a small domain API, not a junk drawer of writable globals.
- Prefer explicit domain types for pane ids, overlay ids, command ids, tab state, inspector targets, and file kinds.
- Split large components when there is a real boundary: shell vs body, chrome vs content, data loading vs rendering, command list vs menu primitive.
- Avoid barrels unless the project already uses them and tree-shaking impact is understood.
- Comments explain constraints and non-obvious tradeoffs, not what the code says.
- A library internal is reached only where its public API has no such seam, from one small module that feature-detects it and degrades to the public behaviour when it is absent, with a test over the real library that fails if a locked upgrade drops it.

## Quality Bar

- Semantic HTML and keyboard accessibility are baseline requirements.
- Every interactive surface must have keyboard reachability, focus behavior, and sane ARIA where native elements are not enough.
- Layout must be stable: fixed-format controls need stable dimensions and text must not overlap.
- Mobile and small-window behavior must be intentional, even when a feature is desktop-first.
- No decorative framework churn. Prefer small, boring components and explicit state transitions.
- Verify with `npm run check`, focused Vitest tests, and manual interaction.
- For shell changes, explicitly check overlay stacking, Escape behavior, menu placement, context-menu parity, command dispatch, focus restoration, and safe-area/mobile gutters.

## Tests

- A frontend test fails when behaviour breaks and passes when a comment or a spelling changes. Test what a user or a caller can observe: mount the component with `svelte`'s `mount` (the whole app over the in-memory demo transport in `src/demo/` when the behaviour crosses components) or call the exported function, and assert on the DOM, the state module, the request sent, or the value returned.
- Source-text assertions (a `?raw` import of a production module, `import.meta.glob` with `query: "?raw"`, a `node:fs` read of a source file) survive only for a build-time contract with no runtime seam: a property of the source tree that no mounted or behavioural test can observe, typically because it must hold for a module nobody has written yet. The allowed cases are:
  - `no_native_dialogs.test.ts` in the workspace app, the launcher and profile: no shipped module calls `window.alert`, `window.confirm` or `window.prompt`, which fail silently in the desktop WebView.
  - `random_uuid_centralization.test.ts`: the shipped modules that name `crypto.randomUUID`, which throws outside a secure context such as a devserver reached over plain http, are `state/ids.ts` and exactly the modules its `OWN_MINT` list names as still minting with a fallback of their own, so a new call site fails and so does a module folded onto `newUuid` but left on the list.
  - `tauri_invoke_centralization.test.ts`: `tauriInvoke` is called only in `api/desktop.ts` and the Tauri globals are reached only from the audited modules, because the desktop ACL parity test reads the invoke vocabulary from those files with `include_str!`.
  - `editor/widgets/widgetWritable.test.ts`: every widget module that dispatches a document change imports the write predicate, so a widget added later is checked the moment it lands.
  - The launcher's `themeTokens.test.ts`: both themes define the same tokens and no source spells a token's colour as a literal, which `var()` resolution hides from every runtime check.
  - The launcher's `buttonStyles.test.ts`: the top bar's two toggles keep their tint under the pointer, resolved from the top bar's compiled rules and the launcher's sheet by specificity and source order, and the top bar's icon buttons and the update and confirm buttons take their box from the sheet's `.icon-btn` and `.btn` rules, with no rule of their own for it. jsdom applies no stylesheet and has no pointer, so no mounted test can see which rule a button wears. It reads `src/styles.css`, `TopBar.svelte`, `App.svelte` and `ConfirmDialog.svelte` with `node:fs`.
  - The launcher's `components/AddCard.layout.test.ts`: a deck's Add card's flip wrappers shrink below their content (`min-height: 0`) so the card, not an ancestor, scrolls a form taller than its slot, and the deck's stage clips with `overflow: clip` so focus moving past its edge cannot scroll a box that has no scrollbar. jsdom lays out nothing, so no mounted test can see either. It reads `AddCard.svelte` and `Carousel.svelte` with `?raw`.
  - The launcher's `components/Carousel.scroll.test.ts`: the deck card's scroller ends in a bottom padding and names the same length as its end scroll padding, so the wheel's end of range and the keyboard's last-row alignment (`scrollIntoView`, which otherwise aligns the row to the padding edge) leave one margin under the last row. jsdom lays out nothing, so no mounted test can see either. It reads `Carousel.svelte` with `?raw`.
  - `the back face never paints at rest` in `components/Pane.test.ts` and in the launcher's `lib/flip.test.ts`: the flip's back face is held off the screen at rest by a `visibility` gate, handed over at the easing's 90deg crossing, gated again under reduced motion, and named so the `animationend` substring match finds only its own keyframe. WebKitGTK ignores `backface-visibility` and jsdom applies no component CSS, so no mounted test can see which face paints (`scripts/e2e/scenarios/desktop-webview-rendering.md`).
  - `hidden dashboards keep layout via visibility, not display:none` in `components/DashboardTab.keepAlive.test.ts` and `hidden editors keep layout via visibility, not display:none` in `components/FileEditorTab.keepAlive.test.ts`: a kept-alive tab that is not active is hidden with `visibility: hidden` over its full box (`position: absolute; inset: 0`), never `display: none`, so CodeMirror and the dashboard's index graph keep their layout geometry while hidden. jsdom lays out nothing, so no mounted test can tell the two apart.
  - `components/GraphPanel.keepAlive.test.ts`: a hidden graph tab keeps its size through `visibility`, never `display: none`, which would refit its canvas to nothing and lose the pan and zoom.
  - `components/Pane.surfaceTheme.test.ts`: `App.svelte`'s theme token blocks match any `[data-theme]` subtree, not only a pane, so a per-surface theme reaches its body; jsdom applies no stylesheet, so a mounted surface carries the attribute either way.
  - `editor/JsonNode.colors.test.ts`: the JSON view's string, number and boolean colours are tokens that both of `App.svelte`'s theme blocks define, and `JsonNode.svelte` names no theme of its own, so a surface themed apart from the app colours its values by its own theme; jsdom applies no stylesheet, so a mounted node is coloured the same either way.
  - `App.motionToken.test.ts`: the pop easing curve is spelled once, as the `--ease-pop` token in the root token block of `App.svelte`, and every easing token a stylesheet reads is that one. jsdom applies no stylesheet, so no mounted test resolves a `var()` or sees a curve pasted beside the token. It reads every `.svelte` and `.css` file under `src` outside `__tests__` with `import.meta.glob`.
  - `components/dragFocusColour.test.ts`: the pane's drag-and-drop highlights (the tab strip under a dragged tab, the insertion marker, the edge-split overlay, the centre-drop overlay, the moved pane's outline, the move target and the split preview), the floating cards' resize bar on hover and keyboard focus, and the docked resize handle on hover read the window's focus colour expression and no fixed accent, link colour or literal, the handle's hover rule follows its idle-invisible rule so that it wins, the app root (`<div class="app">`) carries the window's preset as `data-focus-color`, and its four focus colour presets equal the pane's. jsdom applies no component stylesheet, so no mounted test can see which colour a rule paints; the browser check `176-drag-focus-colour` reads the painted colours. It reads `App.svelte`, `Pane.svelte`, `Inspector.svelte` and `ResizeHandle.svelte` with `?raw`.
  - `editor/wysiwygLayerOrder.test.ts`: the z-index order of Wysiwyg's negative-z paint layers, or selections paint under the page fill.
  - `state/keyboardOwner.paint.test.ts`: the keyboard's owners paint in the order they hold it (the covers over the window over the window-wide survey and the dialogs, the close prompt over the reconnect and session-ended covers and under the rest, the survey over the dialogs and over the command deck that holds the keyboard, the dialogs over every overlay, the overlays over a survey over one terminal), and the command deck's z-index reads the layer its host names. jsdom applies no stylesheet, so no mounted surface paints at its layer. It reads the owners' and the covers' components and web-shared's `CommandDeck.svelte` with `?raw`.
  - `editor/decorations/blocks.test.ts`: Wysiwyg's rule for a decorated line's class reads each `--cm-md-*` variable the decorations set on that line (`--cm-md-list-level` on `cm-md-list-hang`), or nested lists lose their indent.
  - `editor/widgets/table.test.ts`: Wysiwyg's stylesheet scrolls a wide table inside its wrap (`min-width: 0` on the content, `overflow-x: auto` and `contain: inline-size` on `cm-md-table-wrap`) so prose still wraps at page width, and gives the block-widget roots (the table wrap, a rendered diagram, an image being edited, a page break) no vertical margin, since CodeMirror's height map measures a block widget without its margins and a margin sends clicks below the widget to the wrong line. jsdom lays out nothing, so no mounted test can see either. It reads `src/editor/Wysiwyg.svelte` with `node:fs`.
  - `state/graphPalette.test.ts`: the literal CSS palette blocks in `App.svelte` and `GraphTuner.svelte` equal the TypeScript palette defaults.
  - `components/DisconnectOverlay.recovery.test.ts`: the reconnecting cover draws no focus outline while its buttons keep theirs, and its `.overlay` uses the darker `rgba(0, 0, 0, 0.62)` scrim without `backdrop-filter` blur so WebView does not re-blur the full viewport on every spinner frame; jsdom applies no component CSS and paints no focus rings, so no mounted test can observe either rule. It reads `DisconnectOverlay.svelte` with `node:fs`.
  - `components/TerminalConnectionNotice.test.ts`: the terminal pill's box (absolute placement, natural width capped, card background, border, no inset or animation) and the stable live region's off-layout absolute position, which jsdom lays out nothing for, so no mounted test can see either. It reads `TerminalConnectionNotice.svelte` with `node:fs`.
  - `components/TerminalTab.font.test.ts`: the app entry imports `fonts.css` so the terminal face starts loading at boot, its `@font-face` src is relative, since an absolute src resolves to the launcher's `index.html` under a tenant prefix, and the family `fonts.css` declares is the family the terminal asks for. It reads `src/fonts.css` with `node:fs`; its reads of the bundled font and `OFL.txt` are shipped assets, not source.
  - `editor/ExcalidrawCanvas.test.ts`: the board's offscreen shell is `display: none`, since WKWebView leaks the island through `visibility: hidden`, and the island imports Excalidraw's stylesheet so the CSS rides the island's chunk, which vitest's dropped CSS imports cannot show.
  - `components/TerminalTab.freshShellModes.test.ts`: the fresh-shell reset's list stays the server's whole tracked set, so a mode the server tracks is a mode the reset clears; the two lists live in different languages with no shared module, so no mounted test can read both. It reads `crates/chan-library/src/terminal_sessions.rs` with `node:fs`.
  - `ghostty_widget_boundary.test.ts`: no app module reaches the terminal widget package past its public API: a deep import past its export map, by the package's name or by a relative path with its links resolved (template-literal specifiers read as globs), a read of a member the package keeps to itself or that only the app adds to a widget class (or a subclass, interface, intersection or constrained type parameter derived from one) by a type-only declaration or an intersection other than an app subclass's own runtime member, a patch of a widget class instance (writes other than to `#private` or an app subclass body's own members, `Object.assign`, `defineProperty`, `freeze`, `seal`, `preventExtensions` and their `Reflect` kin), and, in a shipped module, any reach of a widget class's or subclass's prototype, a cast of a widget value to a type it does not satisfy, or of a widget value or a type parameter's value to a type that names none of its members, the name of one of its implementation members, a widget class instance (subclasses, extending interfaces, intersections, `this` and constrained type parameters included) passed where a type naming none of its members (`any`, `unknown`, `object`, `{}`) is expected, a callback's parameter so declared or `Object.getOwnPropertyDescriptors` included (escape), or one passed into an app type that names a member the widget keeps to itself (duck). The package's TypeScript `private` members are reachable by a cast, and once one is `#private` such a reader reads `undefined` and takes its fallback, which no mounted test tells from a working reader; the contract must also hold for modules not written yet. It reads every app module (each `.ts`, `.js` and `.svelte` file under `src/`, with their `.m`/`.c` kin, and the top-level test and setup files, with `src/**/*.d.ts` in the program's roots) through `ts.sys` and the TypeScript checker, a component as its `<script module>` followed by its instance `<script>` and its markup's expressions taken from `svelte/compiler`'s `parse`, proves each rule on planted modules every run, and fails on any finding in an app module. The shapes it is known to miss are named in its header, with plants or inline examples.
- A new allowed case is added to this list in the same commit as the pin it justifies, and a surviving pin carries a one-line comment above it naming its contract.
- `node:fs` readers that read no source are outside this rule. They read a document, fixtures, or a script as it ships and execute it:
  - `components/settings/settingsDocInventory.test.ts` reads `docs/config-reference.md`.
  - `graph/workspaceSearchParity.test.ts` reads its JSON fixtures.
  - `terminal/coreScreenModes.test.ts` reads the vendored terminal core's wasm and the JSON fixture of its readings, `crates/chan-library/tests/fixtures/core-screen-modes.json`, and with `CHAN_RECORD_CORE_MODES=1` writes the recorded readings, and the families of streams it generates, into that fixture, with the core's version from the Tag row of `web/packages/ghostty-web-ng/vendor/ghostty-vt/README.md` as the header's label.
  - `state/docSync.lineHunks.test.ts` reads `fixtures/line-hunks/mapping.json`, the change sets chan-server's `synthetic_changes` logs (line hunks, or the whole-line span where it falls back) for named pairs and for generated pairs with each generated pair's hunks as it was built, and drives them as `updates` frames through a live docSync session. The Rust test `line_hunk_mapping_fixture_is_current` fails while the fixture is not what the server sends, and with `CHAN_RECORD_LINE_HUNKS=1` records it.
  - `state/desktopBridgeLayout.test.ts`: the desktop's injected keyboard scripts follow the same layout contract as the workspace app's `shortcutKey` over the shared layout vectors. It runs the key bridge and the launcher's bridge from `desktop/src-tauri/src/key_bridge.js` and `launcher_bridge.js`, which the desktop includes with `include_str!`, and the connecting page from `desktop/src/connecting.js` and `connecting.html`.
  - `state/keyboardLayout.test.ts`: the key bridge dispatches a letter chord by the layout's letter; it runs `key_bridge.js`.
  - `state/shortcuts.inspector.test.ts`: the inspector chord a menu shows is the chord the key bridge opens the inspector on; it runs `key_bridge.js`.
  - `state/extensionRelayLayout.test.ts`: the echo extension's keyboard relay forwards exactly the keydowns chan's validation accepts; it runs the script blocks of `crates/chan-server/examples/echo-extension.html`, the page the example serves.
  - The terminal widget package's `vt/ghosttyVt.vendored.test.ts`: the vendored core is the release `vendor/ghostty-vt/README.md` records, by its hash, size, version, optimize mode and minisign signature; it reads that README and the signature beside the core.
- No assertion on comment text. A comment is documentation; rewording it to follow the writing rules must never turn the suite red.
- No absence assertion on an identifier that exists nowhere in the tree: a `not.toMatch` on a name nobody spells passes against an empty file and cannot fail for a real reason. A negative stays only where it guards a shape someone could plausibly re-add and no positive assertion can express it.
- Test files are named `<module>[.<concern>].test.ts` beside the module they test (`tabs.test.ts`, `shortcuts.windows.test.ts`), not after the incident, round or feature that prompted them. Re-homing a file is two commits, a rename with no content change and then the edit, so history follows the file.
- Shared fixtures live under the package's `src/__tests__/`. The workspace app's tree-wide scanners skip that directory and vitest runs only `*.test.ts`, so a fixture there is never read as production source or run as a test.
