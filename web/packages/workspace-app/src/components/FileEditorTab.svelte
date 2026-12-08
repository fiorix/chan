<script lang="ts">
  // Body of a file tab. Editor formatting lives in the floating style
  // toolbar; the tab menu holds file actions and view controls.

  import { onDestroy, tick, untrack } from "svelte";
  import { conflictDialog, DOC_CHOICE_COPY, DOC_SAVE_SENTENCES, formatSaveErrorLine, DOC_RECOVERY_UNAVAILABLE, hasCurrentRecoveryCopy, UNRESOLVED_LIVE_PUSH_REASON } from "../state/tabs.svelte";
  import { EditorView, ViewPlugin } from "@codemirror/view";
  import type { Extension } from "@codemirror/state";
  import Wysiwyg from "../editor/Wysiwyg.svelte";
  import Source from "../editor/Source.svelte";
  import {
    cancelPendingBufferWrite,
    clearCleanEditorBuffer,
    discardRecoveryOffer,
    hasDirtyBufferOwner,
    queueBufferWrite,
    setBufferOwnerContent,
    watchRecoveryOffer,
    writeEditorBuffer,
    type RecoveryOffer,
  } from "../state/editorBuffer";
  import JsonPretty from "../editor/JsonPretty.svelte";
  import CsvTable from "../editor/CsvTable.svelte";
  import { openExternalUrl } from "../editor/external_links";
  import {
    internalLinkAtPoint,
    openLinkPreview,
    type InternalLinkHit,
  } from "../editor/link_preview";
  import {
    Check,
    ClipboardPaste,
    Command as CommandIcon,
    Copy,
    ExternalLink,
    Eye,
    Files,
    Folder,
    Link as LinkIcon,
    Pencil,
    RefreshCw,
    Save,
    Scissors,
    Search as SearchIcon,
    Settings2,
    Trash,
    X,
  } from "@lucide/svelte";
  import { chordFor, currentOS, shortcutLabel } from "../state/shortcuts";
  import { commandState, commandTitle } from "../state/commands";
  import "../state/commands/install";
  import {
    copyFilePath,
    deleteFile,
    downloadFile,
    duplicateFile,
    exportFileToPdf,
    searchSelection,
    showInFileBrowser,
  } from "../state/commands/editor";
  import { settingEntry } from "./settings/settingsIndex";
  import { windowCaps } from "../state/windowCaps";
  import { formatSize, parentDir } from "../state/format";
  import { builtInChordSuperseded } from "../state/keymapOverrides.svelte";
  import FindBar from "./FindBar.svelte";
  import Inspector from "./Inspector.svelte";
  import OutlineBody, { type Heading } from "./OutlineBody.svelte";
  import DraftInfoBody from "./DraftInfoBody.svelte";
  import FileInfoBody from "./FileInfoBody.svelte";
  import InspectorActionPill, { type InspectorAction } from "./InspectorActionPill.svelte";
  import { displayPath, isDraftClientPath } from "../api/fileIdentity";
  import StyleToolbar from "./StyleToolbar.svelte";
  import MobileEditorBar from "./MobileEditorBar.svelte";
  import { isMobileTouchHost, onSoftKeyboard } from "../terminal/mobileKeyboard";
  import { clampMenu } from "./menuClamp";
  import { menuEscape } from "./menuEscape";
  import { portal } from "./portal";
  import {
    layout,
    allPaneTabs,
    attemptInPlaceReopen,
    beginMissingFileReopen, endMissingFileReopen, MISSING_FILE_REOPEN_STATUS, missingFileReopenInstructionShows,
    saveMissingTabHere,
    saveGoneDraftAsNewDraft,
    closeTab,
    chooseFirstAttachForTab,
    DOC_OVERWRITE_READ_ONLY,
    tabSendsNothing,
    dismissExternalChange,
    flipHybrid,
    forceReloadFromDisk,
    isDocAttached,
    isClassicSaveRunning,
    isDirty,
    holdsGoneDraftText,
    holdsMissingFileText,
    holdsOnlyCopyText,
    holdsUnsavedText,
    openFind,
    overwriteDiskConflict,
    panesHaveSides,
    reloadChangedOnDisk,
    reloadTabFromDisk,
    setMode,
    clearTabCaretCommand,
    setTabCaret,
    setTabContent,
    setTabContentByPerson,
    setTabInspectorOpen,
    setTabInspectorWidth,
    setTabCodeBlocksCollapsed,
    setTabOutlineOpen,
    setTabOutlineWidth,
    setTabReadMode,
    setTabStyleToolbarOpen,
    setTabSlidePreviewIndex,
    setTabSlidePreviewMode,
    setTabSlidePreviewOpen,
    styleToolbarShown,
    tabHasOutline,
    tabHasStyleToolbar,
    type FileTab,
  } from "../state/tabs.svelte";
  import WikiStatusBar from "./WikiStatusBar.svelte";
  import {
    renderedCaretForSourceCaret,
    sourceCaretForRenderedCaret,
  } from "../editor/caret_mapping";
  import { parseSlidesSpec } from "../editor/slides";

  import {
    copyTextToClipboard,
    effectiveHybridSurfaceTheme,
    fileOps,
    isDraftPath,
    openCommandLauncherFromMenu,
    openFsGraphForFile,
    openGraphForMention,
    openGraphForTag,
    searchPanel,
    paneWidths,
    persistPaneWidths,
    revealPathInBrowser,
    setTransientStatus,
    surfaceThemeOverride,
    ui,
  } from "../state/store.svelte";
  import {
    openInActivePane,
    isDocSavePaused,
    isDocUnflushed,
    registerPendingEditFlush,
    openLinkTarget,
    saveDraftTabToWorkspace,
    sessionRetakes,
    tabFocusPulse,
  } from "../state/tabs.svelte";
  import { csvDelimiter, isCsv, isExcalidraw, isJson, isMarkdown } from "../state/fileTypes";
  import {
    acquireDocSession,
    isDocSyncEligible,
    releaseDocSession,
    type DocSession,
  } from "../state/docSync.svelte";
  import {
    acquireSceneSession,
    isSceneSyncEligible,
    releaseSceneSession,
    sceneBoardBack,
    sceneBoardLeft,
    type SceneSession,
  } from "../state/sceneSync.svelte";
  import {
    registerEditorCommands,
    unregisterEditorCommands,
  } from "../state/mountedEditors";
  import {
    PAGE_WIDTH_MAX_PCT,
    PAGE_WIDTH_MIN_PCT,
    PAGE_WIDTH_STEP_PCT,
    pageWidth,
    setPageWidth,
  } from "../state/pageWidth.svelte";
  import {
    openSlidePreview,
    type SlidePreviewHandle,
    type SlidePreviewMode,
  } from "../state/slidePreview";
  import {
    tabMenu,
    closeTabMenu,
    openTabMenu,
  } from "../state/tabMenu.svelte";
  import { mayFocus } from "../state/keyboardOwner.svelte";
  // The Editor right-click menu carries no Open Inspector entry (the
  // pane chrome context menu has it) and no window-reload entry
  // (Cmd+R). Its reload row is different: it force-adopts the on-disk
  // content over the buffer/authority, the escape hatch for external
  // writers.
  //
  // A menu row that performs a catalog command takes its words from the
  // registry by the command's id and runs the function the command runs,
  // on this tab. A row drawn with a check takes the check from the state
  // the command reports, which is the active file tab's. That is this tab
  // while its menu is open: the tab strip selects a tab before it opens
  // the menu, and a press in the body focuses its pane.

  // Keep-alive: Pane.svelte keeps every file tab mounted (terminal
  // precedent) and flips `active` -- true only when this tab is the
  // pane's selected, front-facing, non-pane-mode tab. It drives the
  // visibility CSS on the root below. `focused` additionally requires
  // the pane to be the active pane; it gates the focus effect below so
  // a global tab-focus pulse never pulls the caret into a NON-active
  // pane's (or a hidden) editor, and feeds the editors' autoFocus so
  // background mounts at session restore never steal the caret. Both
  // default false for any other mount site.
  let { tab, active = false, focused = false }: {
    tab: FileTab;
    active?: boolean;
    focused?: boolean;
  } = $props();
  let editorTabEl: HTMLDivElement | undefined = $state();

  // On a phone or tablet the style toolbar rides the keyboard: it docks in
  // the bar over it while the text has focus, where the system's own bar is
  // hidden. Elsewhere it floats over the editor's top corner.
  const touchHost = isMobileTouchHost();
  const floatingToolbar = $derived(!touchHost && styleToolbarShown(tab));
  // The bar rides the keyboard: it is up while the text has focus and a soft
  // keyboard shows, however either came about (a tap, a long-press
  // selection, focus coming back from a prompt or from the background).
  // Focus the editor takes on its own, as when a file opens, raises no
  // keyboard on a phone. A keyboard the page cannot see (a tablet's hardware
  // keyboard, an iPad's floating keyboard, a Pencil) leaves only the touch
  // tap in the focused text to go by, so that tap raises the bar too, until
  // focus leaves the text or a soft keyboard goes down, as Android's Back
  // drops it with the text still focused. Focus in the bar itself keeps it,
  // since its block picker takes focus to open and may replace the keyboard
  // while it does.
  let editorFocus: "text" | "bar" | null = $state(null);
  let softKeyboard = $state(false);
  let tapped = $state(false);
  const keyboardUp = $derived(editorFocus === "bar" || (editorFocus === "text" && (softKeyboard || tapped)));
  function within(el: EventTarget | null, selector: string): boolean {
    return el instanceof Element && editorTabEl?.contains(el) === true && el.closest(selector) !== null;
  }
  function focusPlace(el: EventTarget | null): "text" | "bar" | null {
    if (within(el, ".mobile-editor-bar")) return "bar";
    if (within(el, ".cm-editor")) return "text";
    return null;
  }
  $effect(() => {
    const el = editorTabEl;
    if (!touchHost || !el) return;
    editorFocus = focusPlace(document.activeElement);
    let touch = false;
    const onPointerDown = (e: PointerEvent): void => {
      touch = e.pointerType === "touch";
    };
    const onClick = (e: MouseEvent): void => {
      if (touch && within(e.target, ".cm-editor") && within(document.activeElement, ".cm-editor")) tapped = true;
    };
    const onFocusIn = (e: FocusEvent): void => {
      editorFocus = focusPlace(e.target);
    };
    const onFocusOut = (e: FocusEvent): void => {
      editorFocus = focusPlace(e.relatedTarget);
      if (editorFocus === null) tapped = false;
    };
    el.addEventListener("pointerdown", onPointerDown, true);
    el.addEventListener("click", onClick, true);
    el.addEventListener("focusin", onFocusIn);
    el.addEventListener("focusout", onFocusOut);
    // A plain local, so the first call, made while the effect runs, does
    // not make the effect depend on the keyboard.
    let wasUp = false;
    const stopFollowing = onSoftKeyboard((up) => {
      if (wasUp && !up) tapped = false;
      wasUp = up;
      softKeyboard = up;
      // A focused node removed with its editor or toolbar fires no
      // focusout; the keyboard's change is a moment to look again.
      editorFocus = focusPlace(document.activeElement);
    });
    return () => {
      el.removeEventListener("pointerdown", onPointerDown, true);
      el.removeEventListener("click", onClick, true);
      el.removeEventListener("focusin", onFocusIn);
      el.removeEventListener("focusout", onFocusOut);
      stopFollowing();
    };
  });
  function hideKeyboard(): void {
    editorFocus = null;
    tapped = false;
    if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
  }

  // Editor refs so the outline can jump by line in either mode, and so
  // the toolbar can call into the Wysiwyg formatting API.
  let wysiwygRef: Wysiwyg | undefined = $state();
  let sourceRef: Source | undefined = $state();
  let slidePreviewHandle: SlidePreviewHandle | null = null;
  const editorTheme = $derived(effectiveHybridSurfaceTheme("editor"));
  const slidePreviewOpen = $derived(tab.slidePreview?.open === true);

  // Excalidraw canvas body. Kept out of the eager bundle: the wrapper is
  // dynamic-imported on first activation, then latched, so N restored
  // whiteboards do not all spin up a React root at once (Pane keeps every
  // file-tab body mounted). The typeof import(...) below is a type-only
  // query and does not pull the module into the eager graph.
  let canvasRef:
    | {
        focusCanvas: () => void;
        flushPendingEdits: () => void;
        restoreOverScene: (json: string) => "not-live" | "applied" | "nothing-newer" | "unreadable";
      }
    | undefined = $state();
  $effect(() => registerPendingEditFlush(tab.id, () => canvasRef?.flushPendingEdits()));

  let ExcalidrawCanvas =
    $state<typeof import("../editor/ExcalidrawCanvas.svelte").default | null>(null);
  $effect(() => {
    if (active && tab.mode === "canvas" && !ExcalidrawCanvas) {
      void import("../editor/ExcalidrawCanvas.svelte").then((m) => {
        ExcalidrawCanvas = m.default;
      });
    }
  });

  // Pull keyboard focus into the editor whenever this pane is the
  // active one. `focused` is read first so it is a tracked dependency:
  // the effect re-runs when the pane gains focus (keyboard pane nav,
  // flip back to the front face) and lands the caret here. Reading
  // `tabFocusPulse.value` adds the within-pane tab-switch trigger
  // (Cmd+Shift+[/], Ctrl+Alt+1..9). The `!focused` gate is what stops a
  // pulse from focusing a sibling pane's editor and desyncing the caret
  // from the focus highlight. queueMicrotask defers past the
  // synchronous chord-handler stack so the editor view has had a tick to
  // take the activeElement back from `<body>` (which `bumpTabFocusPulse`
  // parks us on by blurring the prior focus).
  $effect(() => {
    if (!focused) return;
    tabFocusPulse.value;
    queueMicrotask(() => {
      if (!focused || !editorMayFocus()) return;
      focusActiveEditor();
    });
  });

  // The editor takes the keyboard by itself (a pulse, its mount, its
  // caret and reset frames) only where the keyboard's owner lets it: a
  // dialog, a window-wide survey, the command deck, Search, Settings or the
  // Computers launcher keeps it.
  function editorMayFocus(): boolean {
    return mayFocus(editorTabEl ?? null);
  }

  function focusActiveEditor(): void {
    if (tab.mode === "wysiwyg") wysiwygRef?.focus();
    else if (tab.mode === "canvas") canvasRef?.focusCanvas();
    else sourceRef?.focus();
  }

  let findWasOpen = false;
  $effect(() => {
    const open = tab.find?.open === true;
    const closed = findWasOpen && !open;
    findWasOpen = open;
    if (!closed) return;
    // Wait for the focused find control to leave the DOM. A command or
    // another control may take focus during that update.
    void tick().then(() => {
      if (!active || !focused || tab.find?.open) return;
      const owner = document.activeElement;
      if (owner === null || owner === document.body) focusActiveEditor();
    });
  });

  function refocusAfterSlidePreviewClose(): void {
    void tick().then(() => {
      if (!active || !focused) return;
      focusActiveEditor();
    });
  }

  // Imperative caret-command channel. A kept-alive tab's editor snapshots
  // `initialCaret` once at mount and then latches, so re-opening an already-
  // mounted tab (File-Browser reclick, `cs open` twice, a link that restores
  // a saved caret) cannot move the caret through the prop. `openInPane` sets a
  // fresh `tab.caretCommand` on such an open; this effect drives the live
  // editor to it via `resetCaret`. Tracking `tab.caretCommand` only (NOT
  // `tab.caret`, which is rewritten on every keystroke) keeps this from
  // re-firing while typing. The microtask defers past the open stack and reads
  // `tab.mode` untracked, mirroring the focus effect above, so a later mode
  // toggle (which remaps the caret itself) does not replay a stale command.
  $effect(() => {
    const cmd = tab.caretCommand;
    if (!cmd) return;
    queueMicrotask(() => {
      if (tab.mode === "wysiwyg") wysiwygRef?.resetCaret(cmd.from, cmd.to);
      else sourceRef?.resetCaret(cmd.from, cmd.to);
      // One-shot: clear so a later remount of this kept-alive tab (a move /
      // detach to another pane) does not replay a stale command and yank the
      // caret. Reassigning to undefined just re-runs this effect to a no-op.
      clearTabCaretCommand(tab);
    });
  });

  // Active-flip recovery, mirroring TerminalTab: a kept-alive tab can
  // become active WITHOUT gaining focus (flip-back, pane-mode exit, a
  // tab switch in a non-active pane), so the focus effect above never
  // runs. Nudge CM6 to re-measure so any viewport work deferred while
  // hidden converges as soon as the tab is visible again.
  $effect(() => {
    if (!active) return;
    wysiwygRef?.remeasure();
    sourceRef?.remeasure();
  });

  // Hang-recovery via localStorage (editorBuffer.ts). A force-reload
  // skips Svelte component cleanups, so the debounce + flush machinery
  // lives in that module where App.svelte's `beforeunload` / `pagehide`
  // listeners can drain it. Here we render the decision of whether a
  // stored buffer is recoverable work (made at each disk load, and again
  // when the stored entry changes, its writer goes or a Discard finds a
  // different entry), and keep the persisted buffer
  // in step with the editor's clean/dirty state. The buffer is keyed on
  // `tab.path` because tab ids regenerate on every page load; the path
  // is what survives the reload the recovery exists for.
  let recoveryOffer: RecoveryOffer | null = $state(null);
  /// Bumped to decide again from storage as it then is.
  let recoveryRecheck = $state(0);
  /// Why the last Restore took nothing of the offered entry, shown in the
  /// banner in place of its offer while the entry stays.
  let restoreTookNothing: string | null = $state(null);
  const bufferOwner = Symbol("editor buffer owner");
  let recoveryUnavailable = $state(false);

  $effect(() => {
    const held = tab.doc?.firstAttachChoice === true;
    const path = tab.path;
    const content = tab.content;
    recoveryUnavailable = held && !hasCurrentRecoveryCopy(path, content);
    if (!held) return;
    // Let this render queue its write before starting the readback delay.
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    void tick().then(() => {
      if (active) timer = setTimeout(() => { recoveryUnavailable = !hasCurrentRecoveryCopy(path, content); }, 510);
    });
    return () => { active = false; clearTimeout(timer); };
  });

  $effect(() => {
    // Recovery decision. Deliberately depends on the on-disk content
    // (`tab.saved`), NOT `tab.content`: it re-runs on load / save /
    // reload but never on keystrokes, so it cannot mistake the user's
    // own in-progress edits for a prior session. watchRecoveryOffer
    // hands over an entry of another page load that diverges from disk
    // once that load is known gone, or one whose writer it cannot see;
    // while the writer lives it hands over nothing and decides again when
    // the writer goes. A save that puts the entry's content on disk
    // resolves to null, which dismisses the banner. The cleanup
    // withdraws a decision a new path, saved text or teardown supersedes.
    void recoveryRecheck;
    const saved = tab.saved;
    if (saved === undefined || tab.loading) return;
    return watchRecoveryOffer(tab.path, tab.path, saved, (offer) => {
      recoveryOffer = offer;
      // A reason given for an entry stays while that entry is offered: a
      // peer's edit moves the saved text and runs this again with it.
      if (offer === null) restoreTookNothing = null;
    });
  });

  $effect(() => {
    // Cancel this mount's pending debounced write when the tab unmounts
    // gracefully (Cmd+W close / tab swap). Force-reload doesn't reach
    // this path; App.svelte's unload listeners flush instead. While the tab
    // loads, the effect below writes nothing, so a write queued before the
    // load began holds the last of the text the tab keeps until the load's
    // install: it is left to land.
    const path = tab.path;
    return () => {
      setBufferOwnerContent(path, bufferOwner, null);
      if (!tab.loading) cancelPendingBufferWrite(path, bufferOwner);
    };
  });

  $effect(() => {
    // Keep the persisted buffer in step with the editor. Wait for the
    // disk content to load (`saved` defined) so the placeholder empty
    // content can't queue a write that races the fetch. While the
    // editor is dirty or held, persist a debounced copy; once every
    // mounted sibling is clean, drop this load's own entry, or any entry
    // the saved text already holds, so a stale entry can't outlive the
    // edit. Another load's entry that differs from the saved text stays:
    // it is that window's live work or a recovery copy still on offer.
    // Text that may be its only copy is persisted as a dirty editor's is,
    // read saved or not (`holdsOnlyCopyText`): a gone draft's, a missing
    // file's, and a file's a check has not answered for, from the moment the
    // check is asked, since a page reload while it waits would otherwise
    // lose it where the file went.
    const content = tab.content;
    const saved = tab.saved;
    if (saved === undefined || tab.loading) return;
    const dirty = holdsOnlyCopyText(tab) || tab.doc?.firstAttachChoice === true;
    setBufferOwnerContent(tab.path, bufferOwner, dirty ? content : null);
    if (!dirty) {
      cancelPendingBufferWrite(tab.path, bufferOwner);
      if (!hasDirtyBufferOwner(tab.path)) {
        cancelPendingBufferWrite(tab.path);
        clearCleanEditorBuffer(tab.path, saved);
      }
      return;
    }
    queueBufferWrite(tab.path, content, tab.path, bufferOwner);
  });

  function restoreFromBuffer(): void {
    if (!recoveryOffer) return;
    const offered = recoveryOffer.buffer;
    // A live session's board takes the entry as a local change over the
    // authority's scene and writes the result into the buffer itself, before
    // it answers. That result is the board's serialization and never the
    // entry's bytes, so no save can retire the stored entry by holding its
    // content, and it is retired here: the recovery effect would offer it
    // again as soon as the tab's saved text moves. The buffer is stored in
    // its place at once, under this page load, and not after the recovery
    // write's debounce. A session between sockets or degraded takes no push,
    // so the restored elements are in this page alone, and a page killed
    // inside that wait would leave neither them nor the entry. An entry such
    // a board took nothing of stays stored and offered, with the reason in
    // the banner: nothing was applied that could stand in for it. Any other
    // tab takes the entry as its buffer. A drawing's session is then told:
    // the entry replaced the board, as a reload does, so a grid or
    // background picked on that board before Restore is no claim over the
    // scene the authority sends after it.
    const taken = canvasRef?.restoreOverScene(offered.content) ?? "not-live";
    if (taken === "unreadable" || taken === "nothing-newer") {
      restoreTookNothing =
        taken === "unreadable"
          ? "The unsaved changes cannot be read as a drawing, so nothing was restored."
          : "Nothing was restored: the unsaved changes hold no element newer than this board's, and Restore on a live drawing leaves its grid, background and deleted elements as they are.";
      return;
    }
    if (taken === "applied") {
      writeEditorBuffer(tab.path, tab.content, tab.path);
    } else {
      // The person's choice of the entry's text, an edit of theirs.
      setTabContentByPerson(tab, offered.content);
      sceneSession?.endAppStateClaim();
    }
    recoveryOffer = null;
    restoreTookNothing = null;
    // Restored content that diverges from disk is persisted again under the
    // current session by the persistence effect on the next tick.
  }

  /// Discard removes only the entry that was offered. When storage holds
  /// another one by now, the banner goes and the tab decides again.
  function discardBuffer(): void {
    if (!recoveryOffer) return;
    const dropped = discardRecoveryOffer(tab.path, recoveryOffer.buffer);
    recoveryOffer = null;
    restoreTookNothing = null;
    if (!dropped) recoveryRecheck += 1;
  }

  /// The banner's offer, by whether the writer is known gone.
  function recoveryOfferText(offer: RecoveryOffer, drawing: boolean): string {
    if (offer.writer === "unknown") {
      return drawing
        ? "Unsaved changes for this drawing were found, and the window that left them may still be open."
        : "A recovery copy of unsaved changes exists for this file, and this page cannot tell whether the window that wrote it is still open. Restoring replaces this editor's text and may overwrite other people's edits when it syncs.";
    }
    return drawing
      ? "Unsaved changes from a previous session were found."
      : "A recovery copy from an earlier page load differs from this file. Restoring replaces this editor's text and may overwrite other people's edits when it syncs.";
  }

  /// Read-only mode for this tab. The status bar's lamp toggles
  /// `tab.readMode` through the store; an OS-level read-only file
  /// (no user-write bit) is reflected through `tab.fsWritable`
  /// and overrides the lamp so the user can't try to write.
  /// Per-tab so multi-pane layouts can mix read/write without
  /// a global signal fighting between panes.
  const readOnly = $derived(
    tab.loading || tab.readMode || !tab.fsWritable || slidePreviewOpen,
  );
  const loadingText = $derived(
    tab.loadProgress?.totalBytes
      ? `loading ${formatSize(tab.loadProgress.loadedBytes)} / ${formatSize(tab.loadProgress.totalBytes)}`
      : "loading...",
  );
  /// Why the buffer was not saved, while the file lacks it: the tab differs
  /// from what it last saved, or a live session holds what it could not
  /// write (its confirmed text counts as saved, so the tab is clean).
  const notSaved = $derived(
    tab.diskConflicted && !tab.doc?.firstAttachChoice
      ? DOC_SAVE_SENTENCES.diskConflict
      : conflictDialog.open && conflictDialog.kind === "classic" && conflictDialog.tabId === tab.id
        ? DOC_SAVE_SENTENCES.classicRefusal
        : tab.saveError && (isDirty(tab) || isDocUnflushed(tab.id)) ? tab.saveError : null,
  );

  const saveLine = $derived(notSaved === null ? null : formatSaveErrorLine(notSaved));

  /// 0-indexed source line under the caret. Workspaces the outline's
  /// active-heading marker (Google-Docs-style "you are here" bar
  /// on the guide line). Counts newlines up to tab.caret.from in
  /// O(n) which is fine for the buffer sizes chan deals with.
  const caretLine = $derived.by((): number | null => {
    if (!tab.caret) return null;
    const upto = tab.content.slice(0, tab.caret.from);
    let n = 0;
    for (let i = 0; i < upto.length; i++) if (upto.charCodeAt(i) === 10) n++;
    return n;
  });
  const slidesSpec = $derived(parseSlidesSpec(tab.content));
  const slideShortcutOS = currentOS();

  /// Live doc-session lifecycle. The effect tracks ONLY the eligibility
  /// inputs (path, mode, loading, fileMissing via isDocSyncEligible);
  /// the acquire itself runs untracked so its size-gate read of
  /// tab.content does not re-fire the effect on every keystroke (which
  /// would release + reacquire the session and re-mint the editor's
  /// extension per character). The cleanup release lingers briefly so a
  /// cross-pane move (a full remount) keeps the socket + shadow. Tab
  /// close and rename release immediately through the tabs hook instead.
  /// So does a mounted tab that stops being eligible (a mode with no live
  /// session, a load, a missing file): a session holds the tab's classic
  /// save for as long as it lives, and one that is leaving must not hold
  /// it through the linger, nor outlive a load whose text it never saw.
  /// The effect also tracks `sessionRetakes`: a resolution that let go of
  /// the tab's session for a file no session holds leaves the eligibility
  /// as it was, and the tab takes a session again at once, as after a load.
  let docSession: DocSession | null = $state(null);
  $effect(() => {
    const eligible = isDocSyncEligible(tab);
    const tabId = tab.id;
    sessionRetakes(tabId);
    untrack(() => {
      docSession = eligible ? acquireDocSession(tab) : null;
      if (!eligible) releaseDocSession(tabId, { immediate: true });
    });
    return () =>
      untrack(() => {
        docSession = null;
        releaseDocSession(tabId);
      });
  });
  /// Live scene-session lifecycle for canvas tabs, the shape of the doc
  /// effect above: eligibility inputs tracked, the acquire untracked (its
  /// size gate reads tab.content), release lingering so a cross-pane move
  /// keeps the socket + shadow. A drawing that stops being eligible (Source
  /// mode, a load, a missing file) releases at once, as a document does: a
  /// session left to linger would read the tab as attached while no board
  /// shows it, and judge a Reload answered meanwhile by the board's edits,
  /// of which typing in Source makes none. A board that leaves for Source
  /// with its last stroke's push on the wire, or acked and not yet written,
  /// still lets the tab go at once, and the push's socket stays for its
  /// answer or that flush, which the text typed there is saved after
  /// (`awaitAnswerAfterRelease`). The effect tells sceneSync when the board
  /// leaves for Source and when it comes back, where text typed there is
  /// written before the board takes a session. It tracks `sessionRetakes` as
  /// the doc effect does.
  let sceneSession: SceneSession | null = $state(null);
  /// The mode the scene effect saw last.
  let sceneModeSeen: string | null = null;
  $effect(() => {
    const mode = tab.mode;
    const eligible = isSceneSyncEligible(tab);
    const tabId = tab.id;
    sessionRetakes(tabId);
    untrack(() => {
      if (sceneModeSeen === "canvas" && mode !== "canvas") sceneBoardLeft(tab);
      else if (sceneModeSeen !== null && sceneModeSeen !== "canvas" && mode === "canvas" && eligible) sceneBoardBack(tab);
      sceneModeSeen = mode;
      sceneSession = eligible ? acquireSceneSession(tab) : null;
      if (!eligible) releaseSceneSession(tabId, { immediate: true, untilAnswered: mode !== "canvas" && !tab.loading });
    });
    return () =>
      untrack(() => {
        sceneSession = null;
        releaseSceneSession(tabId);
      });
  });
  /// A classic save that began before source/canvas acquisition owns its
  /// request until it settles. This effect only fills an empty slot after
  /// that save; a save on an existing session never releases the session.
  $effect(() => {
    if (isClassicSaveRunning(tab.id)) return;
    untrack(() => {
      if (docSession === null && isDocSyncEligible(tab)) {
        docSession = acquireDocSession(tab);
      }
      if (sceneSession === null && isSceneSyncEligible(tab)) {
        sceneSession = acquireSceneSession(tab);
      }
    });
  });
  // A document session builds no edit of a read-only tab's text and sends
  // nothing of what its editor holds, so it is told when the tab can be
  // written again: what it held back goes then, with no other event to pump
  // it.
  $effect(() => {
    const session = docSession;
    if (session && !tabSendsNothing(tab)) untrack(() => session.tabTurnedWritable());
  });
  // A read-only tab pushes nothing, so its scene session is told when the
  // tab turns read only and drops an appState claim no push can then end.
  $effect(() => {
    const session = sceneSession;
    if (session && (tab.readMode || !tab.fsWritable)) untrack(() => session.tabTurnedReadOnly());
  });
  let outlineScrollLine = $state<number | null>(null);
  let outlineJumpPending = false;
  const outlineTracking = [
    EditorView.domEventHandlers({
      scroll(event, view) {
        if (!tab.outlineOpen) return false;
        const scroller = event.target instanceof HTMLElement && event.target.contains(view.contentDOM)
          ? event.target : view.scrollDOM;
        view.requestMeasure({
          read: () => {
            // A jump's scroll must not replace its selected heading with a viewport line.
            if (outlineJumpPending) return view.state.doc.lineAt(view.state.selection.main.head).number - 1;
            if (scroller.scrollTop + scroller.clientHeight >= scroller.scrollHeight - 2) return view.state.doc.lines - 1;
            const top = Math.max(0, scroller.getBoundingClientRect().top - view.documentTop + 40);
            return view.state.doc.lineAt(view.lineBlockAtHeight(top).from).number - 1;
          },
          write: (line) => { outlineScrollLine = line; },
        });
        return false;
      },
    }),
    ViewPlugin.define((view) => {
      const clearJump = () => { outlineJumpPending = false; };
      const clearScrollbarDrag = (event: PointerEvent) => {
        if (event.target instanceof Node && !view.contentDOM.contains(event.target)) clearJump();
      };
      view.scrollDOM.addEventListener("wheel", clearJump, { passive: true });
      view.scrollDOM.addEventListener("touchstart", clearJump, { passive: true });
      view.scrollDOM.addEventListener("pointerdown", clearScrollbarDrag);
      return {
        destroy() {
          view.scrollDOM.removeEventListener("wheel", clearJump);
          view.scrollDOM.removeEventListener("touchstart", clearJump);
          view.scrollDOM.removeEventListener("pointerdown", clearScrollbarDrag);
        },
      };
    }),
    EditorView.updateListener.of((update) => {
      if (update.selectionSet || update.docChanged) {
        outlineScrollLine = null;
        outlineJumpPending = false;
      }
    }),
  ];
  /// Per-editor-mount collab + presence extension bundle, minted ONCE
  /// per (session, mode) and memoized. session.extension() mints a fresh
  /// compartment + ViewPlugin every call, and the ViewPlugin's
  /// constructor drives bindView -> tryAttach -> dispatch; returning a
  /// fresh bundle on every derived recompute would reconstruct the
  /// plugin on each attach-driven state write and storm microtasks. A
  /// stable reference per (session, mode) means the editors'
  /// extraExtensions compartment only reconfigures on a real change (new
  /// session, or a mode toggle that mounts a fresh editor - the toggle
  /// is where collab genuinely needs a fresh compartment).
  let docExtCache: { key: string; ext: Extension[] } | null = null;
  const docExtensions = $derived.by((): Extension[] => {
    const key = docSession ? `${docSession.token}:${tab.mode}` : "none";
    if (docExtCache?.key === key) return docExtCache.ext;
    const ext = docSession ? [...outlineTracking, docSession.extension()] : outlineTracking;
    docExtCache = { key, ext };
    return ext;
  });

  // Bumped on every selection / doc change in the WYSIWYG editor so
  // the StyleToolbar's active-mark / current-block derivations re-run.
  // The value itself doesn't matter; the dependency does. Toolbar
  // lives in a child component; we own the signal so any
  // sibling (status bar, outline) can hook into it later.
  let selVer = $state(0);

  function jumpTo(h: Heading): void {
    if (tab.mode === "wysiwyg") wysiwygRef?.scrollToLine(h.line);
    else sourceRef?.scrollToLine(h.line);
    outlineJumpPending = true;
  }

  function previewSlides(): void {
    setTabSlidePreviewMode(tab, "preview");
    setTabSlidePreviewOpen(tab, true);
    openOrUpdateSlidePreview(false, "preview");
  }

  function playSlides(): void {
    setTabSlidePreviewMode(tab, "play");
    setTabSlidePreviewOpen(tab, true);
    openOrUpdateSlidePreview(false, "play");
  }

  function onSlideShortcutKeydown(e: KeyboardEvent): void {
    if (!slidesSpec || tab.loading || e.key !== "Enter" || e.altKey) return;
    if (!slideShortcutModifierPressed(e)) return;
    if (shouldIgnoreSlideShortcutTarget(e.target)) return;

    // The capture claim covers ONLY the built-in chord shape, and only
    // while that built-in is still in force: a user assignment for the
    // deck action supersedes it, and the assigned chord dispatches
    // through App.svelte's override path into the catalog command and
    // the mountedEditors seam. Never match by resolved chord here -
    // that would claim whatever the user assigned in the capture phase,
    // ahead of CodeMirror, where conflict detection cannot see a single
    // CM6 binding (assigning Shift+Tab would silently delete list
    // outdent on every deck).
    const slideAction = e.shiftKey ? "app.slides.present" : "app.slides.preview";
    if (builtInChordSuperseded(slideAction)) return;

    // In the rendered editor the plain chord is the editor's own first: it
    // opens the calendar of a date under the caret or leaves a fenced block,
    // and a ring-selected image takes it to view the image (its listener sits
    // past this host). Only a chord none of them takes previews the deck.
    // Source mode keeps the preview ahead of CodeMirror's blank line.
    if (!e.shiftKey && tab.mode === "wysiwyg") {
      if ((e.currentTarget as Element | null)?.querySelector(".cm-md-image-wrap[data-selected]")) return;
      if (wysiwygRef?.runOwnModEnter()) {
        e.preventDefault();
        e.stopPropagation();
        return;
      }
    }

    e.preventDefault();
    e.stopPropagation();
    if (e.shiftKey) playSlides();
    else previewSlides();
  }

  function slideShortcutModifierPressed(e: KeyboardEvent): boolean {
    return slideShortcutOS === "mac" ? e.metaKey : e.ctrlKey;
  }

  function shouldIgnoreSlideShortcutTarget(target: EventTarget | null): boolean {
    if (!(target instanceof Element)) return false;
    if (target.closest(".cm-editor")) return false;
    return target.closest("input, textarea, select, button, [role='button']") !== null;
  }

  function openOrUpdateSlidePreview(
    fromStoredIndex: boolean,
    mode: SlidePreviewMode = tab.slidePreview?.mode ?? "preview",
  ): void {
    const initialIndex = fromStoredIndex ? (tab.slidePreview?.index ?? 0) : null;
    const updateOpts = {
      source: tab.content,
      fromPath: tab.path,
      initialIndex,
      styleSource: editorTabEl ?? null,
      theme: editorTheme,
      mode,
    };
    if (slidePreviewHandle) {
      slidePreviewHandle.update(updateOpts);
      return;
    }
    const handle = openSlidePreview({
      ...updateOpts,
      currentLine: caretLine,
      onSlideChange: (index) => setTabSlidePreviewIndex(tab, index),
      onClose: () => {
        setTabSlidePreviewOpen(tab, false);
        slidePreviewHandle = null;
        refocusAfterSlidePreviewClose();
      },
    });
    if (!handle) {
      setTabSlidePreviewOpen(tab, false);
      return;
    }
    slidePreviewHandle = handle;
  }

  $effect(() => {
    const open = slidePreviewOpen;
    const loading = tab.loading;
    const activeTab = active;
    const content = tab.content;
    const path = tab.path;
    const theme = editorTheme;
    const index = tab.slidePreview?.index ?? 0;
    const mode = tab.slidePreview?.mode ?? "preview";
    const styleSource = editorTabEl ?? null;
    if (!open || loading || !activeTab) {
      slidePreviewHandle?.close({ notify: false });
      slidePreviewHandle = null;
      return;
    }
    void content;
    void path;
    void theme;
    void index;
    void mode;
    void styleSource;
    openOrUpdateSlidePreview(true, mode);
  });

  // Find-on-page adapter for whichever editor is mounted. Both
  // editors expose `findAdapter` (see editor/find.ts FindAdapter)
  // with the same shape; FindBar.svelte drives it. We re-derive
  // on mode flip so a Wysiwyg <-> Source toggle while the bar is
  // open re-paints highlights against the new view.
  const findAdapter = $derived(
    tab.mode === "wysiwyg" ? wysiwygRef?.findAdapter : sourceRef?.findAdapter,
  );

  /// Reveal the open file in a File Browser tab. Expand every
  /// ancestor directory so the row is visible, set the browser
  /// selection to this file, then focus/create the tab. Mirrors the
  /// post-create/move "land next to the thing you just produced"
  /// flow in `revealAndSelect`.
  function revealInBrowser(): void {
    showInFileBrowser(tab);
    closeTabMenu();
  }

  /// True while the popover for THIS tab is open. The tab-menu state
  /// is shared so the trigger button (in Pane.svelte's tab strip) can
  /// open it; the bubble itself renders here so it has direct access
  /// to `wysiwygRef` + the reactive `selVer` signal.
  const menuOpen = $derived(tabMenu.openForTabId === tab.id);

  /// Bubble positioning. The desired anchor is the trigger's bottom-
  /// left; the actual placement runs through `clampMenu` so a tab
  /// docked near the right or bottom edge still renders fully on-
  /// screen (clamp re-flips to the left / above as needed).
  const menuPos = $derived.by(() => {
    const a = tabMenu.anchor;
    if (!a) return { x: 0, y: 0 };
    return { x: Math.round(a.left), y: Math.round(a.bottom + 4) };
  });

  const menuKeys = menuEscape({
    open: () => menuOpen,
    inside: (target) => target instanceof Element && !!target.closest(".tab-menu-bubble"),
    close: closeTabMenu,
  });

  /// Dismiss when the click lands outside the bubble AND outside any
  /// tab row (the row's own click handler already toggles the state,
  /// so we ignore clicks that bubble up from it - without this guard
  /// the global handler closes the menu before the row handler has a
  /// chance to reopen it, and a second click on the active tab feels
  /// dead).
  function onDocPointerDown(e: PointerEvent): void {
    if (!menuOpen) return;
    const t = e.target as Node | null;
    if (!t) return;
    const bubble = document.querySelector(".tab-menu-bubble");
    if (bubble && bubble.contains(t)) return;
    const trigger = (t as Element).closest?.(".tab");
    if (trigger) return;
    closeTabMenu();
  }

  function onPageWidthSlider(e: Event): void {
    const pct = Number((e.currentTarget as HTMLInputElement).value);
    setPageWidth(pct / 100);
  }

  function paneIdForTab(): string | null {
    for (const [paneId, node] of Object.entries(layout.nodes)) {
      if (node.kind === "leaf" && allPaneTabs(node).some((candidate) => candidate.id === tab.id)) {
        return paneId;
      }
    }
    return null;
  }

  function doCloseTab(): void {
    closeTabMenu();
    const paneId = paneIdForTab();
    if (paneId) void closeTab(paneId, tab.id);
  }

  function doFlipPane(): void {
    closeTabMenu();
    const paneId = paneIdForTab();
    if (paneId) flipHybrid(paneId);
  }

  /// In-menu inline rename (an editable Name input in the
  /// right-click menu). Commits on Enter + blur, NOT every keystroke
  /// (file rename is destructive + cross-tree, can't fire on each
  /// character). Uses `fileOps.renameInPlace` which handles path
  /// traversal (`../other/dir/`), extension preservation, and link
  /// rewriting.
  let nameDraft = $state("");
  const isDraftEditorTab = $derived(isDraftPath(tab.path));
  /// A workspace's draft is no file of the workspace: it is not deleted or
  /// duplicated as one, and leaves by its discard or its save.
  const isWorkspaceDraftTab = $derived(isDraftClientPath(tab.path));
  /// What the Details panel offers on a workspace's draft. A draft has no
  /// entry in the tree for the file inspector to act on, so the panel names
  /// the draft and offers the two actions the editor's commands have for
  /// it, each through the command's own function: Download, and Export to
  /// PDF on Markdown.
  const draftActions = $derived<{ main: InspectorAction; secondary: InspectorAction[] }>({
    main: { command: "app.editor.download", onClick: () => void downloadFile(tab) },
    secondary: isMarkdown(tab.path)
      ? [{ command: "app.editor.exportPdf", onClick: () => void exportFileToPdf(tab) }]
      : [],
  });
  $effect(() => {
    // Sync the draft to the tab path when the underlying file
    // changes (e.g. external rename, or another menu surface).
    // Fires on mount so the input starts seeded; fires again on
    // tab.path mutation so external renames stay reflected.
    nameDraft = tab.path;
  });
  async function commitTabName(): Promise<void> {
    const next = nameDraft.trim();
    if (!next || next === tab.path) {
      nameDraft = tab.path;
      return;
    }
    await fileOps.renameInPlace(tab.path, next, false);
  }
  function onTabNameKey(e: KeyboardEvent): void {
    if (e.key === "Enter") {
      e.preventDefault();
      (e.currentTarget as HTMLInputElement).blur();
    } else if (e.key === "Escape") {
      e.preventDefault();
      nameDraft = tab.path;
      (e.currentTarget as HTMLInputElement).blur();
    }
  }
  async function doSaveDraftToWorkspace(): Promise<void> {
    closeTabMenu();
    await saveDraftTabToWorkspace(tab);
  }

  /// True for tabs that have a structured render mode alongside
  /// source mode. Markdown (wysiwyg), JSON (pretty), CSV/TSV (table).
  /// Arbitrary text tabs do not (source is the only sensible
  /// surface for a .py / .toml / Makefile).
  const hasRenderedMode = $derived(
    tab.fileKind !== "text" ||
      isJson(tab.path) ||
      isCsv(tab.path) ||
      isExcalidraw(tab.path),
  );

  /// Which render mode this tab pairs with source mode. Workspaces the
  /// toggle button copy + the icon picker below.
  const renderedModeForTab = $derived<"wysiwyg" | "pretty" | "table" | "canvas">(
    isExcalidraw(tab.path)
      ? "canvas"
      : isJson(tab.path)
        ? "pretty"
        : isCsv(tab.path)
          ? "table"
          : "wysiwyg",
  );

  function doToggleMode(): void {
    if (!hasRenderedMode) return;
    const rendered = renderedModeForTab;
    const next = tab.mode === "source" ? rendered : "source";
    if (tab.caret && rendered === "wysiwyg") {
      const mapped =
        next === "wysiwyg"
          ? renderedCaretForSourceCaret(tab.content, tab.caret)
          : sourceCaretForRenderedCaret(tab.content, tab.caret);
      setTabCaret(tab, mapped.from, mapped.to);
    }
    setMode(tab, next);
    closeTabMenu();
  }

  const markdownToolsEnabled = $derived(tab.fileKind !== "text");

  function doToggleCodeBlocks(): void {
    if (!markdownToolsEnabled) return;
    const changed =
      tab.mode === "wysiwyg"
        ? wysiwygRef?.toggleCodeBlocksInEditor()
        : sourceRef?.toggleCodeBlocksInEditor();
    if (changed) setTabCodeBlocksCollapsed(tab, !tab.codeBlocksCollapsed);
    closeTabMenu();
  }

  // ---- right-click context menu --------------------------------------

  // Link state for the body menu, captured at right-click time BEFORE
  // the menu portal covers the click point. `bodyLinkUrl` = the external
  // URL under the cursor; `bodyPreviewHit` = the internal wiki link
  // under the cursor. Both null when the click was off a link.
  let bodyLinkUrl = $state<string | null>(null);
  let bodyPreviewHit = $state<InternalLinkHit | null>(null);

  function onEditorContext(e: MouseEvent): void {
    e.preventDefault();
    e.stopPropagation();
    bodyLinkUrl =
      activeEditorRef()?.externalUrlAtCoords(e.clientX, e.clientY) ?? null;
    bodyPreviewHit = internalLinkAtPoint(e.clientX, e.clientY);
    openTabMenu(
      tab.id,
      {
        left: e.clientX,
        top: e.clientY,
        right: e.clientX,
        bottom: e.clientY,
      },
      "body",
    );
  }

  /// The editor instance for the active mode. Source and Wysiwyg expose
  /// the same clipboard surface; the body menu routes to whichever is
  /// rendered.
  function activeEditorRef(): Wysiwyg | Source | undefined {
    return tab.mode === "source" ? sourceRef : wysiwygRef;
  }

  /// Selection text in the active editor, sampled whenever the body menu
  /// (re)opens (tabMenu.anchor changes per open) and whenever the
  /// Wysiwyg selection moves (selVer). Gates the body-context Cut / Copy
  /// / Search entries.
  const bodySelectionText = $derived.by(() => {
    void selVer;
    void tabMenu.anchor;
    return activeEditorRef()?.selectionText() ?? "";
  });
  const bodyHasSelection = $derived(bodySelectionText.trim().length > 0);
  // A ring-selected image carries no text selection, so its markdown source
  // is read separately (Wysiwyg only; source mode selects the image text
  // like any other run). It gates Copy alone, not Cut / Search.
  const bodyImageMarkdown = $derived.by<string | null>(() => {
    void selVer;
    void tabMenu.anchor;
    return tab.mode === "wysiwyg"
      ? (wysiwygRef?.selectedImageMarkdown() ?? null)
      : null;
  });
  const bodyCanCopy = $derived(bodyHasSelection || bodyImageMarkdown !== null);

  // Expose this editor's imperative surface (code-block fold, live
  // selection, slide-deck actions) to the command catalog, keyed by tab
  // id. Every mounted file tab registers; the catalog reaches the
  // focused one through activeFileTab().id. Cleared on destroy. The
  // deck actions gate on the same slidesSpec the capture handler and the
  // Outline buttons key off, so a catalog run on a non-deck is a no-op.
  $effect(() => {
    registerEditorCommands(tab.id, {
      toggleCodeBlocks: () => doToggleCodeBlocks(),
      selectionText: () => activeEditorRef()?.selectionText() ?? "",
      previewSlides: () => {
        if (slidesSpec && !tab.loading) previewSlides();
      },
      playSlides: () => {
        if (slidesSpec && !tab.loading) playSlides();
      },
    });
    return () => unregisterEditorCommands(tab.id);
  });

  function doCopySelection(): void {
    closeTabMenu();
    void activeEditorRef()?.copySelection();
  }
  function doCutSelection(): void {
    closeTabMenu();
    void activeEditorRef()?.cutSelection();
  }
  function doPasteClipboard(): void {
    closeTabMenu();
    void activeEditorRef()?.pasteClipboard();
  }

  function doOpenLink(): void {
    const url = bodyLinkUrl;
    closeTabMenu();
    if (url) void openExternalUrl(url);
  }
  async function doCopyLink(): Promise<void> {
    const url = bodyLinkUrl;
    closeTabMenu();
    if (!url) return;
    await copyTextToClipboard(url, {
      onSuccess: () => setTransientStatus("Copied link"),
      onError: (msg) => {
        ui.status = `copy failed: ${msg}`;
        // Persistent so the error pill is dismissable; a null statusKind
        // would leave it stuck with no x and no auto-clear.
        ui.statusKind = "persistent";
      },
    });
  }

  async function doCopyPathToFile(): Promise<void> {
    closeTabMenu();
    await copyFilePath(tab);
  }

  async function doDeleteFile(): Promise<void> {
    closeTabMenu();
    await deleteFile(tab);
  }

  async function doDuplicateFile(): Promise<void> {
    closeTabMenu();
    await duplicateFile(tab);
  }

  /// Open the read-only markdown preview for the internal wiki link
  /// under the cursor. The popover's Open button navigates to the
  /// target in the active pane.
  function doPreviewLink(): void {
    const hit = bodyPreviewHit;
    closeTabMenu();
    if (!hit) return;
    openLinkPreview({
      hit,
      fromPath: tab.path,
      onOpen: () => void openInActivePane(hit.target),
    });
  }

  async function doReload(): Promise<void> {
    closeTabMenu();
    await reloadTabFromDisk(tab.id);
  }

  async function doForceReload(): Promise<void> {
    closeTabMenu();
    await forceReloadFromDisk(tab.id);
  }

  /// Find opens the per-tab find bar via the `openFind(tabId)`
  /// helper that the `app.find.open` chord also routes to.
  function doFind(): void {
    closeTabMenu();
    openFind(tab.id);
  }

  function doOpenSearch(): void {
    closeTabMenu();
    searchSelection(tab);
  }

  // The launcher opens from this editor, as its chord does from a focused
  // editor, so it hands the keyboard back here when it closes.
  function doOpenCommands(e: MouseEvent): void {
    const row = e.currentTarget as Element;
    closeTabMenu();
    openCommandLauncherFromMenu(row, focusActiveEditor);
  }

  // Among editor teardowns, only the armed editor may clear the pick request
  // and displayed instruction, so unrelated hosts can unmount during a pick.
  onDestroy(() => {
    slidePreviewHandle?.close({ notify: false });
    if (endMissingFileReopen(tab.id) && missingFileReopenInstructionShows()) {
      ui.status = null;
    }
  });

  async function doReopenMissing(): Promise<void> {
    // First try to restore the SAME file at its original path -     // covers the false-positive case where the panel surfaced
    // briefly because of an atomic-write race that's since
    // resolved. If the file is genuinely gone, fall through to
    // the FB-navigation flow so the user can pick the moved file
    // manually.
    // A tab whose text may be its only copy is asked first, and a false
    // answer then means the person agreed; one that holds none is asked
    // nothing, so its pick asks if the tab holds such text by then.
    const asked = holdsOnlyCopyText(tab);
    if (await attemptInPlaceReopen(tab.id)) return;
    const parent = parentDir(tab.path);
    beginMissingFileReopen(tab.id, "pick", asked);
    revealPathInBrowser(parent || tab.path, { inspectorOpen: true });
    ui.status = MISSING_FILE_REOPEN_STATUS;
  }

  function doReopenAtSuggested(): void {
    const suggested = tab.fileMissing?.suggestedPath;
    if (!suggested) return;
    beginMissingFileReopen(tab.id, "open");
    void openInActivePane(suggested).finally(() => endMissingFileReopen(tab.id));
  }

  /// A missing file's tab that still holds unsaved edits offers only choices
  /// that keep them: both re-opens load another read over the buffer. A load
  /// reading over the tab leaves its edits in place until its install, so the
  /// panel asks whether it holds unsaved text, which a loading tab answers
  /// too, not whether it reads dirty, which a loading tab never does.
  const missingHoldsEdits = $derived(tab.fileMissing !== null && holdsUnsavedText(tab));
  /// A missing file's tab that holds text, saved or not, may hold the only
  /// copy of it, since the file was deleted or moved where the tab does not
  /// follow: the state shows the text, and Save here writes it to the tab's
  /// path again, beside the re-opens where the tab reads saved.
  const missingHoldsText = $derived(holdsMissingFileText(tab));
  /// Save here passes the gate every classic write passes, so where the gate
  /// holds (a push of the tab's last session has no answer, and no session
  /// takes a missing file to judge it) it writes nothing, and the state says
  /// so with the hold's own sentence in place of the promise.
  const missingSaveHeld = $derived(missingHoldsEdits && isDocSavePaused(tab));
  /// The hold of a push the tab's last session left with no answer ends only
  /// where a session takes the tab and judges that push, which first needs
  /// the file back. The state says so with the push's sentence, and with any
  /// other reason the save line keeps (a write error, a disk conflict) under
  /// it, since that reason is not why Save here cannot write.
  const missingPushHeld = $derived(missingSaveHeld && tab.unresolvedLivePush === true);
  const missingStandingReason = $derived(
    notSaved === null || notSaved.startsWith("Save unconfirmed:") || notSaved === UNRESOLVED_LIVE_PUSH_REASON
      ? null
      : saveLine,
  );

  function doSaveMissingHere(): void {
    void saveMissingTabHere(tab.id);
  }

  /// A tab whose draft is gone shows the text it holds and offers to save it
  /// as a new draft, since that text has no other copy. A tab that holds a
  /// new draft's seed, or nothing, has nothing to show or to save. It is so
  /// in a workspace's window and in a standalone one, whose tab is a draft's
  /// only where its tenant names a drafts directory, and that tenant serves
  /// the route that makes a draft.
  const goneDraftText = $derived(holdsGoneDraftText(tab));
  /// Whether the state of a file that went shows the tab's text: a file's
  /// tab that holds any, and a standalone window's draft that holds text of
  /// its own. An emptied tab has none to show, whatever it holds unsaved.
  const missingShowsText = $derived(missingHoldsText || goneDraftText);
  let savingAsNewDraft = $state(false);

  async function doSaveAsNewDraft(): Promise<void> {
    if (savingAsNewDraft) return;
    const from = tab.path;
    savingAsNewDraft = true;
    let saved: boolean;
    try {
      saved = await saveGoneDraftAsNewDraft(tab.id);
    } finally {
      savingAsNewDraft = false;
    }
    if (!saved) return;
    // The tab is on the new draft, which holds its text, so the copy kept
    // for the gone draft goes as a saved tab's does. It is stored under the
    // gone draft's path, which this tab's effects have let go of by the next
    // tick; another tab still on that draft keeps it.
    await tick();
    if (tab.path !== from) clearCleanEditorBuffer(from, tab.saved);
  }

  function doFindMissing(): void {
    const fragment = tab.fileMissing?.fragment;
    if (fragment) searchPanel.query = fragment;
    searchPanel.open = true;
  }

  /// Chord lookup for the editor menu rows, override-aware (user
  /// assignment first, then the built-in). Rows without a chord render an
  /// empty cell so the right column stays aligned.
  function chordLabel(id: string | undefined): string {
    return id ? (chordFor(id) ?? "") : "";
  }

  // The Outline's slide-action buttons advertise the live chord so a
  // rebind is reflected in the tooltip. Derived (not a plain call) so
  // the label re-resolves when the override store changes.
  const slidePreviewChord = $derived(chordLabel("app.slides.preview"));
  const slidePresentChord = $derived(chordLabel("app.slides.present"));
  const sourceChord = $derived(chordLabel("app.editor.toggleMode"));

  const showPageWidthMenuRow = $derived(tab.mode !== "canvas");

  /// The view rows' checks, as their commands report them.
  const outlineChecked = $derived(commandState("app.editor.outline") === true);
  const detailsChecked = $derived(commandState("app.editor.details") === true);
  const styleToolbarChecked = $derived(commandState("app.editor.styleToolbar") === true);

  /// The page width slider is the Settings field, so it carries that
  /// field's label.
  const PAGE_WIDTH = settingEntry("editor.pageWidth");

  /// The launcher's own toggle is a chord with no catalog row, so its words
  /// are the shortcut table's.
  const LAUNCHER = "app.launcher.toggle";
  const launcherLabel = shortcutLabel(LAUNCHER);

  function closeTabMenuChordLabel(): string {
    // The canvas surface keeps Ctrl+D for Excalidraw's duplicate gesture, so
    // the macOS menu should advertise the working app-level close path.
    if (tab.mode === "canvas" && currentOS() === "mac") return "Cmd+W";
    return chordLabel("app.tab.close");
  }
</script>

<svelte:window
  onkeydowncapture={menuKeys.capture}
  onkeydown={menuKeys.bubble}
  onpointerdown={onDocPointerDown}
/>

<div
  class="editor-tab"
  class:active
  bind:this={editorTabEl}
  role="tabpanel"
  aria-hidden={!active}
  data-theme={surfaceThemeOverride("editor")}
>
  {#if recoveryOffer}
    <!-- Hang-recovery banner. Surfaces when another page load left
         unsaved content for this file that diverges from disk, and that
         load is gone or this page cannot tell whether it is. The user
         picks Restore (replace the editor content with the buffer, or on
         a live drawing lay the buffer over the board) or Discard (keep the
         disk content). Either choice dismisses it, but for a Restore that
         took nothing of the buffer on a live drawing: the banner then says
         why, and stays. -->
    <div class="recovery-banner" role="alert">
      <span class="recovery-banner-text">
        {restoreTookNothing ?? recoveryOfferText(recoveryOffer, isExcalidraw(tab.path))}
      </span>
      <button
        type="button"
        class="recovery-banner-btn recovery-banner-restore"
        onclick={restoreFromBuffer}
      >
        {isExcalidraw(tab.path) ? "Restore" : "Restore copy (may overwrite others' edits)"}
      </button>
      <button
        type="button"
        class="recovery-banner-btn"
        onclick={discardBuffer}
      >
        {isExcalidraw(tab.path) ? "Discard" : "Discard recovery copy"}
      </button>
    </div>
  {/if}
  {#if tab.externalChange && !isDocAttached(tab) && !tab.diskConflicted}
    <!-- An external (non-self) write to this file landed on disk
         while the tab is open. We never auto-reload (that would
         replace the buffer and snap the caret to 1:1 mid-edit); the
         user opts into the reload here or keeps typing (their next
         save hits the 409 conflict modal). Attached tabs never show
         it: the authority merges external writes live. Reuses the
         recovery-banner palette + layout. -->
    <div class="recovery-banner" role="alert">
      <span class="recovery-banner-text">
        This file changed. Your text is still in this tab.
      </span>
      <button
        type="button"
        class="recovery-banner-btn recovery-banner-restore"
        onclick={() => void reloadChangedOnDisk(tab.id)}
      >
        Reload
      </button>
      <button
        type="button"
        class="recovery-banner-btn"
        aria-label="Dismiss changed-on-disk notice"
        onclick={() => dismissExternalChange(tab.id)}
      >
        ✕
      </button>
    </div>
  {/if}
  {#if tab.doc?.firstAttachChoice}
    <div class="recovery-banner" role="alert">
      <span class="recovery-banner-text">
        {DOC_CHOICE_COPY[tab.doc.choiceReason ?? "first_attach"].banner}
        {#if recoveryUnavailable}<span>{DOC_RECOVERY_UNAVAILABLE}</span>{/if}
      </span>
      <button
        type="button"
        class="recovery-banner-btn recovery-banner-restore"
        onclick={() => chooseFirstAttachForTab(tab.id, "reload")}
      >
        Use server text (discard this tab's edits)
      </button>
      <button
        type="button"
        class="recovery-banner-btn"
        disabled={tabSendsNothing(tab)}
        title={tabSendsNothing(tab) ? DOC_OVERWRITE_READ_ONLY : ""}
        onclick={() => chooseFirstAttachForTab(tab.id, "overwrite")}
      >
        Overwrite server text (revert others' edits)
      </button>
    </div>
  {/if}
  {#if tab.doc?.answerTimedOut && !tab.doc.firstAttachChoice}
    <div class="recovery-banner" role="alert">
      <span class="recovery-banner-text">The server has not answered yet. Your text is still in this tab. Reconnecting...</span>
    </div>
  {/if}
  {#if tab.diskConflicted && !tab.doc?.firstAttachChoice}
    <!-- The live session's authority and an external disk write both
         changed the same region: the server paused flushing and holds
         both sides. Not dismissable -- the divergence is real until
         one side is picked (Use disk text adopts the disk; Overwrite disk
         writes the server's live document over the disk file). Reuses
         the recovery-banner palette + layout. -->
    <div class="recovery-banner" role="alert">
      <span class="recovery-banner-text">
        The live document and the file on disk differ. Writing the live document to disk is paused.
      </span>
      <button
        type="button"
        class="recovery-banner-btn recovery-banner-restore"
        onclick={() => void forceReloadFromDisk(tab.id)}
      >
        Use disk text (replace everyone's live edits)
      </button>
      <button
        type="button"
        class="recovery-banner-btn"
        onclick={() => void overwriteDiskConflict(tab.id)}
      >
        Overwrite disk (revert external edits)
      </button>
    </div>
  {/if}
  {#if menuOpen}
    <!-- Tab menu bubble. Anchored to the tab title in the pane's
         tab strip; rendered here so it has direct access to the
         live Wysiwyg ref + selVer signal that drives the
         formatting buttons' "on" states. The body menu holds action
         rows alone and is a menu. The tab menu also holds the Name
         field and the page width slider, which a menu cannot, so it is
         a dialog with its action rows in menus inside. -->
    <div
      class="tab-menu-bubble"
      role={tabMenu.source === "body" ? "menu" : "dialog"}
      tabindex="-1"
      aria-label={tabMenu.source === "body" ? "editor menu" : "tab menu"}
      use:portal
      use:clampMenu={menuPos}
      onmousedown={(e) => e.stopPropagation()}
    >
      <!-- Editor tab menu: file actions, page width, and view controls.
           Editing and navigation actions live in the command launcher
           or body-context menu. -->
      {#if tabMenu.source === "body"}
        <!-- Body-context menu (right-click in the editor body): a
             tight, selection-aware set. Cut/Copy gate on a selection;
             Paste is plain text (rich paste stays on Cmd+V). Find is
             always present; Search appears only with a selection
             (doOpenSearch seeds from the highlighted text). Link
             actions appear only when the click landed on a link. The
             text clipboard rows and the link rows keep their own words:
             they act on the selection and on the link under the pointer,
             which no command reaches. The window's launcher row closes
             the menu, after this editor's own. -->
        <div class="action-list">
          <button
            class="mbtn"
            role="menuitem"
            onclick={doCutSelection}
            disabled={!bodyHasSelection}
          >
            <span class="mbtn-icon">
              <Scissors size={16} strokeWidth={1.75} aria-hidden="true" />
            </span>
            <span class="mbtn-label">Cut</span>
            <span class="mbtn-chord"></span>
          </button>
          <button
            class="mbtn"
            role="menuitem"
            onclick={doCopySelection}
            disabled={!bodyCanCopy}
          >
            <span class="mbtn-icon">
              <Copy size={16} strokeWidth={1.75} aria-hidden="true" />
            </span>
            <span class="mbtn-label">Copy</span>
            <span class="mbtn-chord"></span>
          </button>
          <button class="mbtn" role="menuitem" onclick={doPasteClipboard}>
            <span class="mbtn-icon">
              <ClipboardPaste size={16} strokeWidth={1.75} aria-hidden="true" />
            </span>
            <span class="mbtn-label">Paste</span>
            <span class="mbtn-chord"></span>
          </button>
          {#if bodyLinkUrl || bodyPreviewHit}
            <div class="msep" role="separator"></div>
            {#if bodyLinkUrl}
              <button class="mbtn" role="menuitem" onclick={doOpenLink}>
                <span class="mbtn-icon">
                  <ExternalLink size={16} strokeWidth={1.75} aria-hidden="true" />
                </span>
                <span class="mbtn-label">Open link</span>
                <span class="mbtn-chord"></span>
              </button>
              <button class="mbtn" role="menuitem" onclick={doCopyLink}>
                <span class="mbtn-icon">
                  <LinkIcon size={16} strokeWidth={1.75} aria-hidden="true" />
                </span>
                <span class="mbtn-label">Copy link</span>
                <span class="mbtn-chord"></span>
              </button>
            {/if}
            {#if bodyPreviewHit}
              <button class="mbtn" role="menuitem" onclick={doPreviewLink}>
                <span class="mbtn-icon">
                  <Eye size={16} strokeWidth={1.75} aria-hidden="true" />
                </span>
                <span class="mbtn-label">Preview</span>
                <span class="mbtn-chord"></span>
              </button>
            {/if}
          {/if}
          <div class="msep" role="separator"></div>
          <button class="mbtn" role="menuitem" onclick={doFind}>
            <span class="mbtn-icon">
              <SearchIcon size={16} strokeWidth={1.75} aria-hidden="true" />
            </span>
            <span class="mbtn-label">{commandTitle("app.find.open")}</span>
            <span class="mbtn-chord">{chordLabel("app.find.open")}</span>
          </button>
          {#if bodyHasSelection}
            <button class="mbtn" role="menuitem" onclick={doOpenSearch}>
              <span class="mbtn-icon">
                <SearchIcon size={16} strokeWidth={1.75} aria-hidden="true" />
              </span>
              <span class="mbtn-label">{commandTitle("app.editor.searchSelection")}</span>
              <span class="mbtn-chord">{chordLabel("app.search.toggle")}</span>
            </button>
          {/if}
          <div class="msep" role="separator"></div>
          <button class="mbtn" role="menuitem" onclick={() => void doForceReload()}>
            <span class="mbtn-icon">
              <RefreshCw size={16} strokeWidth={1.75} aria-hidden="true" />
            </span>
            <span class="mbtn-label">{commandTitle("app.editor.reloadFromDisk")}</span>
            <span class="mbtn-chord"></span>
          </button>
          <div class="msep" role="separator"></div>
          <button class="mbtn" role="menuitem" onclick={doOpenCommands}>
            <span class="mbtn-icon">
              <CommandIcon size={16} strokeWidth={1.75} aria-hidden="true" />
            </span>
            <span class="mbtn-label">{launcherLabel}</span>
            <span class="mbtn-chord">{chordLabel(LAUNCHER)}</span>
          </button>
        </div>
      {:else}
      <div class="action-list">
        {#if isDraftEditorTab}
          <div class="menu-rows" role="menu" aria-label="draft actions">
            <button class="mbtn" role="menuitem" type="button" onclick={doSaveDraftToWorkspace}>
              <span class="mbtn-icon">
                <Save size={18} strokeWidth={1.75} aria-hidden="true" />
              </span>
              <span class="mbtn-label">{commandTitle("app.draft.save")}</span>
            </button>
          </div>
        {:else}
          <!-- Editable Name input, like the Terminal tab's. Commits
               on Enter/blur via fileOps.renameInPlace which handles
               path traversal, extension preservation, and link
               rewriting. -->
          <label class="name-row">
            <span class="name-label">
              <Pencil size={15} strokeWidth={1.75} aria-hidden="true" />
              <span>Name</span>
            </span>
            <input
              class="name-input"
              bind:value={nameDraft}
              spellcheck="false"
              autocomplete="off"
              autocorrect="off"
              autocapitalize="off"
              onkeydown={onTabNameKey}
              onblur={commitTabName}
              aria-label="file path"
            />
          </label>
        {/if}
        {#if showPageWidthMenuRow}
          <div class="msep" role="separator"></div>
          <!-- Page-width slider: ratio of the current window width.
               100 % is the "no cap" sentinel (drag all the way right).
               Stored as a ratio so window resize and browser zoom both
               keep the cap proportional to the viewport. -->
          <div class="page-width-row">
            <span class="page-width-label">{PAGE_WIDTH.label}</span>
            <input
              class="page-width-slider"
              type="range"
              min={PAGE_WIDTH_MIN_PCT}
              max={PAGE_WIDTH_MAX_PCT}
              step={PAGE_WIDTH_STEP_PCT}
              value={Math.round(pageWidth.ratio * 100)}
              oninput={onPageWidthSlider}
              onmousedown={(e) => e.stopPropagation()}
              aria-label={PAGE_WIDTH.label}
            />
            <span class="page-width-value">{Math.round(pageWidth.ratio * 100)}%</span>
          </div>
        {/if}
        <div class="msep" role="separator"></div>
        <div class="menu-rows" role="menu" aria-label="tab actions">
        {#if tabHasOutline(tab)}
          <button
            class="mbtn"
            role="menuitemcheckbox"
            aria-checked={outlineChecked}
            onclick={() => {
              setTabOutlineOpen(tab, !tab.outlineOpen);
              closeTabMenu();
              focusActiveEditor();
            }}
          >
            <span class="mbtn-icon">
              {#if outlineChecked}<Check size={16} strokeWidth={1.75} aria-hidden="true" />{/if}
            </span>
            <span class="mbtn-label">{commandTitle("app.editor.outline")}</span>
            <span class="mbtn-chord">{chordLabel("app.editor.outline")}</span>
          </button>
        {/if}
        <button
          class="mbtn"
          role="menuitemcheckbox"
          aria-checked={detailsChecked}
          onclick={() => {
            setTabInspectorOpen(tab, !tab.inspectorOpen);
            closeTabMenu();
            focusActiveEditor();
          }}
        >
          <span class="mbtn-icon">
            {#if detailsChecked}<Check size={16} strokeWidth={1.75} aria-hidden="true" />{/if}
          </span>
          <span class="mbtn-label">{commandTitle("app.editor.details")}</span>
          <span class="mbtn-chord">{chordLabel("app.editor.details")}</span>
        </button>
        {#if tabHasStyleToolbar(tab)}
          <button
            class="mbtn"
            role="menuitemcheckbox"
            aria-checked={styleToolbarChecked}
            onclick={() => {
              setTabStyleToolbarOpen(tab, !styleToolbarShown(tab));
              closeTabMenu();
              focusActiveEditor();
            }}
          >
            <span class="mbtn-icon">
              {#if styleToolbarChecked}<Check size={16} strokeWidth={1.75} aria-hidden="true" />{/if}
            </span>
            <span class="mbtn-label">{commandTitle("app.editor.styleToolbar")}</span>
            <span class="mbtn-chord">{chordLabel("app.editor.styleToolbar")}</span>
          </button>
        {/if}
        <div class="msep" role="separator"></div>
        <button class="mbtn" role="menuitem" onclick={() => void doCopyPathToFile()}>
          <span class="mbtn-icon">
            <Copy size={16} strokeWidth={1.75} aria-hidden="true" />
          </span>
          <span class="mbtn-label">{commandTitle("app.editor.copyPath")}</span>
          <span class="mbtn-chord">{chordLabel("app.editor.copyPath")}</span>
        </button>
        {#if !isWorkspaceDraftTab}
          <!-- No chord hint: `app.files.delete` (Backspace) only binds in
               FileTree's rows; nothing in the editor tab dispatches it. -->
          <button class="mbtn" role="menuitem" onclick={() => void doDeleteFile()}>
            <span class="mbtn-icon">
              <Trash size={16} strokeWidth={1.75} aria-hidden="true" />
            </span>
            <span class="mbtn-label">{commandTitle("app.file.delete")}</span>
          </button>
          <button class="mbtn" role="menuitem" onclick={() => void doDuplicateFile()}>
            <span class="mbtn-icon">
              <Files size={16} strokeWidth={1.75} aria-hidden="true" />
            </span>
            <span class="mbtn-label">{commandTitle("app.file.duplicate")}</span>
            <span class="mbtn-chord">{chordLabel("app.file.duplicate")}</span>
          </button>
        {/if}
        <button class="mbtn" role="menuitem" onclick={() => void doForceReload()}>
          <span class="mbtn-icon">
            <RefreshCw size={16} strokeWidth={1.75} aria-hidden="true" />
          </span>
          <span class="mbtn-label">{commandTitle("app.editor.reloadFromDisk")}</span>
          <span class="mbtn-chord"></span>
        </button>
        <!-- The tail every tab menu ends with: the pane's flip, where this
             window's panes have two sides, then the tab's close. -->
        <div class="msep" role="separator"></div>
        {#if panesHaveSides()}
          <button class="mbtn" role="menuitem" onclick={doFlipPane}>
            <span class="mbtn-icon">
              <Settings2 size={16} strokeWidth={1.75} aria-hidden="true" />
            </span>
            <span class="mbtn-label">{commandTitle("app.pane.flip")}</span>
            <span class="mbtn-chord">{chordLabel("app.pane.flip")}</span>
          </button>
        {/if}
        <button class="mbtn" role="menuitem" onclick={doCloseTab}>
          <span class="mbtn-icon">
            <X size={16} strokeWidth={1.75} aria-hidden="true" />
          </span>
          <span class="mbtn-label">{commandTitle("app.tab.close")}</span>
          <span class="mbtn-chord">{closeTabMenuChordLabel()}</span>
        </button>
        </div>
      </div>
      {/if}
    </div>
  {/if}

  {#if tab.fileMissing}
    <div class="editor-toolbar missing-toolbar">
      <span>{isWorkspaceDraftTab ? "This draft no longer exists" : "File moved or deleted"}</span>
    </div>
  {:else if tab.loading}
    <div class="editor-toolbar loading-toolbar">
      <span>{loadingText}</span>
      <button type="button" onclick={doReload}>Reload</button>
    </div>
  {:else if tab.error}
    <div class="editor-toolbar">
      <span class="error">{tab.error}</span>
    </div>
  {:else if notSaved}
    <div class="editor-toolbar">
      <span class="error">{saveLine}</span>
    </div>
  {/if}
  <!-- The text of a tab whose file went, read-only, to read, select and
       copy: the tab may hold its only copy. Every missing state shows it the
       same way, a drawing's as the text its file held; `name` says whose
       text it is to a reader that cannot see the state around it. -->
  {#snippet missingText(name: string)}
    <textarea
      class="missing-text"
      readonly
      spellcheck="false"
      aria-label={name}
      value={tab.content}
    ></textarea>
  {/snippet}
  {#if tab.fileMissing && isWorkspaceDraftTab}
    <!-- A workspace's draft did not move within the workspace: there is
         nothing to re-open or to look for. A tab that holds text of it
         holds the only copy, so the state shows that text and offers to
         save it as a new draft. Any other tab is only closed. -->
    <div class="missing-file-state">
      <div class="missing-title">This draft no longer exists</div>
      <div class="missing-path">{displayPath(tab.fileMissing.path)}</div>
      <div class="missing-suggest">
        It was discarded, or saved to the workspace, here or in another window.
      </div>
      {#if goneDraftText}
        <div class="missing-suggest">
          This tab holds the only copy of its text. Save as new draft writes it to a new draft.
        </div>
        {@render missingText("Text of the draft that no longer exists")}
      {/if}
      <div class="missing-actions">
        {#if goneDraftText}
          <button type="button" disabled={savingAsNewDraft} onclick={doSaveAsNewDraft}>
            <Save size={15} strokeWidth={1.75} aria-hidden="true" />
            <span>Save as new draft</span>
          </button>
        {/if}
        <button type="button" onclick={doCloseTab}>
          <X size={15} strokeWidth={1.75} aria-hidden="true" />
          <span>Close</span>
        </button>
      </div>
    </div>
  {:else if tab.fileMissing}
    <!-- Any other file that went, a standalone window's draft among them:
         its draft is a file of the tenant's drafts directory, which can be
         re-opened and looked for as any file can. Where its tab holds text
         of its own, Save as new draft is offered beside those. -->
    <div class="missing-file-state">
      <div class="missing-title">File moved or deleted</div>
      <div class="missing-path">{tab.fileMissing.path}</div>
      {#if missingPushHeld}
        <div class="missing-suggest">
          The unsaved edits are still in this tab. Save here cannot write them until the file is back at this path and live editing has checked whether the last sent edits arrived.
        </div>
        <div class="missing-suggest missing-held">{DOC_SAVE_SENTENCES.stopped}</div>
        {#if missingStandingReason}
          <div class="missing-suggest missing-held">{missingStandingReason}</div>
        {/if}
      {:else if missingSaveHeld}
        <div class="missing-suggest">
          The unsaved edits are still in this tab. Save here cannot write them yet.
        </div>
        {#if saveLine}
          <div class="missing-suggest missing-held">{saveLine}</div>
        {/if}
      {:else if missingHoldsEdits}
        <div class="missing-suggest">
          The unsaved edits are still in this tab. Save here writes them to this path again.
        </div>
      {:else if missingHoldsText}
        <div class="missing-suggest">
          This tab may hold the only copy of the file's text. Save here writes it to this path again.
        </div>
      {/if}
      {#if goneDraftText}
        <div class="missing-suggest">
          This tab may hold the only copy of the draft's text. Save as new draft writes it to a new draft.
        </div>
      {/if}
      {#if tab.fileMissing.suggestedPath}
        <div class="missing-suggest">
          Looks like it moved to
          <code>{tab.fileMissing.suggestedPath}</code>
        </div>
      {/if}
      {#if missingShowsText}
        {@render missingText("Text of the file that was moved or deleted")}
      {/if}
      <div class="missing-actions">
        {#if missingHoldsEdits || missingHoldsText}
          <button type="button" onclick={doSaveMissingHere}>
            <Save size={15} strokeWidth={1.75} aria-hidden="true" />
            <span>Save here</span>
          </button>
        {/if}
        {#if goneDraftText}
          <button type="button" disabled={savingAsNewDraft} onclick={doSaveAsNewDraft}>
            <Save size={15} strokeWidth={1.75} aria-hidden="true" />
            <span>Save as new draft</span>
          </button>
        {/if}
        {#if !missingHoldsEdits}
          {#if tab.fileMissing.suggestedPath}
            <button
              type="button"
              class="suggest-reopen"
              onclick={doReopenAtSuggested}
            >
              <Folder size={15} strokeWidth={1.75} aria-hidden="true" />
              <span>Re-open there</span>
            </button>
          {/if}
          <button type="button" onclick={doReopenMissing}>
            <Folder size={15} strokeWidth={1.75} aria-hidden="true" />
            <span>Re-open</span>
          </button>
        {/if}
        <button type="button" onclick={doFindMissing}>
          <SearchIcon size={15} strokeWidth={1.75} aria-hidden="true" />
          <span>Find</span>
        </button>
        <button type="button" onclick={doCloseTab}>
          <X size={15} strokeWidth={1.75} aria-hidden="true" />
          <span>Close</span>
        </button>
      </div>
    </div>
  {:else if tab.error}
    <div class="placeholder error-placeholder">{tab.error}</div>
  {:else if tab.refusedUnwritten && tab.mode === "canvas"}
    <!-- Keep the board away from a refused buffer until it is written or
         undone; its first change could replace that buffer. -->
    <div class="placeholder refused-placeholder">
      This drawing has not been saved. Use {commandTitle("app.editor.toggleMode")} ({sourceChord}) to review it.
    </div>
  {:else}
    <div class="editor-inspector-row">
    {#if tab.outlineOpen && tabHasOutline(tab)}
      <Inspector
        title="Outline"
        floating
        reserveSpace
        side="left"
        bind:width={
          () => tab.outlineWidth ?? paneWidths.outline,
          (v) => setTabOutlineWidth(tab, v)
        }
        onResize={persistPaneWidths}
        onClose={() => { setTabOutlineOpen(tab, false); focusActiveEditor(); }}
      >
        <OutlineBody
          content={tab.content}
          fromPath={tab.path}
          theme={editorTheme}
          caretLine={outlineScrollLine ?? caretLine}
          onSelect={jumpTo}
          onPreview={previewSlides}
          onPlay={playSlides}
          previewChord={slidePreviewChord}
          playChord={slidePresentChord}
        />
      </Inspector>
    {/if}
    {#if tab.mode === "wysiwyg"}
      <!-- Wysiwyg + floating style toolbar share a positioned
           host so the toolbar can pin to the top-left of the
           editor canvas. Without `position: relative` here the
           absolute toolbar would escape to the next ancestor
           (the pane) and end up over the tab strip. The find
           bar shares the same host so it can pin to the
           top-right of the same canvas. -->
      <div
        class="editor-host"
        style:--editor-top-pad={floatingToolbar ? "2.5rem" : "0.5rem"}
        oncontextmenu={onEditorContext}
        onkeydowncapture={onSlideShortcutKeydown}
        role="presentation"
      >
        <Wysiwyg
          bind:this={wysiwygRef}
          bind:value={() => tab.content, (content) => setTabContent(tab, content)}
          autoFocus={focused && editorMayFocus()}
          mayTakeFocus={() => focused && editorMayFocus()}
          shown={active}
          readonly={readOnly}
          extraExtensions={docExtensions}
          highlightTrailingWhitespace={tab.highlightTrailingWhitespace}
          initialCaret={tab.caret ?? null}
          onCaretChange={(from, to) => setTabCaret(tab, from, to)}
          onSelectionChange={() => (selVer = selVer + 1)}
          currentPath={tab.path}
          onWikiClick={(args) => {
            // Navigation: click on a wikilink pill opens the
            // target in the active pane. `args.target` is the raw
            // link target (a `[[note]]` stem carries no extension),
            // so resolve it through the same `.md`/`.txt`/bare probe
            // the pill used before opening -- otherwise an
            // extension-less stem 404s and flashes a false
            // "document not found" for a file that's on disk.
            void openLinkTarget(args.target);
          }}
          onTagClick={(name) => openGraphForTag(`#${name}`, name)}
          onMentionClick={(args) => {
            // Mention widget resolved the contact via api.contacts
            // and (in read-only contexts) already opened the preview
            // popover. We get here on commit (Cmd/Ctrl+Enter from
            // the popover) or on a writable plain click. A resolved
            // contact opens its file; a standalone `@@name` with no
            // contact file routes to the mention lens (focused graph
            // around the `@@Name` meta-node), mirroring how a tag
            // pill opens the tag lens.
            if (args.path) void openInActivePane(args.path);
            else openGraphForMention(`@@${args.name}`, args.name);
          }}
        />
        {#if floatingToolbar}
          <!-- Parity with the team-work toolbar: separator +
               rendered/source toggle next to the formatting
               buttons. `mode` + `onModeToggle` pass through to the
               shared StyleToolbar component (the toggle is gated on
               these props being defined). The toggle calls
               `doToggleMode()` which swaps between source and the
               tab's rendered mode (wysiwyg / pretty / table). -->
          <StyleToolbar
            wysiwyg={wysiwygRef}
            selVer={selVer}
            disabled={readOnly}
            mode="wysiwyg"
            onModeToggle={hasRenderedMode ? () => doToggleMode() : undefined}
          />
        {/if}
        {#if tab.find?.open}
          <FindBar
            find={tab.find}
            adapter={findAdapter}
            docText={tab.content}
            tabId={tab.id}
          />
        {/if}
      </div>
    {:else if tab.mode === "pretty"}
      <!-- Pretty / structured renderer (JSON tree today). The
           buffer stays authoritative; we don't mount FindBar
           here because the renderer is read-only -- edits happen
           in source mode. No body menu: its actions act on an editor
           this host does not mount, and a node copies its own path. -->
      <div class="editor-host" role="presentation">
        <JsonPretty value={tab.content} />
      </div>
    {:else if tab.mode === "table"}
      <!-- Tabular renderer (CSV / TSV). Cell commits flow back
           through the bound value prop; the autosave debouncer
           picks them up like any other text edit. No body menu, so a
           cell and its edit input keep the browser's own. -->
      <div class="editor-host" role="presentation">
        <CsvTable
          bind:value={() => tab.content, (content) => setTabContent(tab, content)}
          delimiter={csvDelimiter(tab.path)}
          readonly={readOnly}
        />
      </div>
    {:else if tab.mode === "canvas"}
      <!-- Interactive Excalidraw board. The React island lazy-loads on
           first activation and stays mounted; no oncontextmenu so the
           board keeps its own right-click menu. onSceneChange writes the
           serialized scene into the buffer, which autosave persists like
           any other edit. -->
      <div class="editor-host" role="presentation">
        {#if ExcalidrawCanvas}
          <ExcalidrawCanvas
            bind:this={canvasRef}
            {active}
            content={tab.content}
            dark={effectiveHybridSurfaceTheme("editor") === "dark"}
            onSceneChange={(json) => setTabContent(tab, json)}
            session={sceneSession}
            readonly={readOnly}
            loaded={!tab.loading}
          />
        {/if}
      </div>
    {:else}
      <!-- Source mode gets its own positioned host so FindBar
           can pin to the same top-right spot it occupies in the
           Wysiwyg view. -->
      <div
        class="editor-host"
        style:--editor-top-pad={floatingToolbar ? "2.5rem" : null}
        oncontextmenu={onEditorContext}
        onkeydowncapture={onSlideShortcutKeydown}
        role="presentation"
      >
        <Source
          bind:this={sourceRef}
          bind:value={() => tab.content, (content) => setTabContent(tab, content)}
          autoFocus={focused && editorMayFocus()}
          mayTakeFocus={() => focused && editorMayFocus()}
          path={tab.path}
          readonly={readOnly}
          extraExtensions={docExtensions}
          syntaxHighlight={tab.syntaxHighlight}
          highlightTrailingWhitespace={tab.highlightTrailingWhitespace}
          initialCaret={tab.caret ?? null}
          onCaretChange={(from, to) => setTabCaret(tab, from, to)}
        />
        {#if floatingToolbar}
          <!-- Also mount the StyleToolbar in source mode so the
               rendered/source toggle stays reachable from inside
               source mode. `disabled` is on (the formatting row
               collapses) but the toggle sits OUTSIDE the formatting
               row (see the StyleToolbar's own design comment around
               its `.fbtn-row`) and stays clickable. Only mount for
               tabs with a style toolbar (markdown / JSON / CSV);
               plain `.py` / `.toml` source has no rendered
               counterpart, so there's no useful toggle
               direction. -->
          <StyleToolbar
            wysiwyg={undefined}
            selVer={selVer}
            disabled={true}
            mode="source"
            onModeToggle={() => doToggleMode()}
          />
        {/if}
        {#if tab.find?.open}
          <FindBar
            find={tab.find}
            adapter={findAdapter}
            docText={tab.content}
            tabId={tab.id}
          />
        {/if}
      </div>
    {/if}
    {#if tab.inspectorOpen}
      <Inspector
        title="Details"
        floating
        reserveSpace
        bind:width={
          () => tab.inspectorWidth ?? paneWidths.inspector,
          (v) => setTabInspectorWidth(tab, v)
        }
        onResize={persistPaneWidths}
        onClose={() => { setTabInspectorOpen(tab, false); focusActiveEditor(); }}
      >
        {#if isWorkspaceDraftTab}
          <DraftInfoBody path={tab.path} />
          <div class="draft-actions">
            <InspectorActionPill main={draftActions.main} secondary={draftActions.secondary} />
          </div>
        {:else}
          <FileInfoBody
            path={tab.path}
            surface="file"
            showRefs
            onNavigate={(p) => void openInActivePane(p)}
            onReveal={revealInBrowser}
            onSetAsScope={windowCaps.workspace
              ? () => openFsGraphForFile(tab.path)
              : undefined}
            onDownload={() => void downloadFile(tab)}
            onExportPdf={() => void exportFileToPdf(tab)}
          />
        {/if}
      </Inspector>
    {/if}
    </div>
    {#if tab.mode === "wysiwyg"}
      <!-- The status pill floats over the editor's bottom edge, where the
           keyboard bar sits while it is up; it steps aside meanwhile, and
           stays mounted so its backlinks count is not fetched again. -->
      <div class="status-slot" class:aside={keyboardUp}>
        <WikiStatusBar
          path={tab.path}
          content={tab.content}
          fsWritable={tab.fsWritable}
          bind:readMode={() => tab.readMode, (on) => setTabReadMode(tab, on)}
        />
      </div>
    {/if}
    {#if keyboardUp}
      <MobileEditorBar onHideKeyboard={hideKeyboard}>
        {#if styleToolbarShown(tab)}
          {#if tab.mode === "wysiwyg"}
            <StyleToolbar
              docked
              wysiwyg={wysiwygRef}
              selVer={selVer}
              disabled={readOnly}
              mode="wysiwyg"
              onModeToggle={hasRenderedMode ? () => doToggleMode() : undefined}
            />
          {:else}
            <StyleToolbar
              docked
              wysiwyg={undefined}
              selVer={selVer}
              disabled={true}
              mode="source"
              onModeToggle={() => doToggleMode()}
            />
          {/if}
        {/if}
      </MobileEditorBar>
    {/if}
  {/if}
</div>


<style>
  /* Keep-alive contract, copied from .terminal-tab: every file tab in
     the pane stays mounted; inactive ones hide via visibility (NEVER
     display:none) so CM6 keeps real layout geometry while hidden and
     a re-shown editor never recomputes decorations from a pre-layout
     viewport (the WKWebView raw-markdown flash). pointer-events: none
     keeps hidden editors out of hit-testing (clicks, OS-file drop
     targets). The host is absolutely positioned in the pane's
     .editor-wrap, so it does not use `flex: 1`. */
  .editor-tab {
    position: absolute;
    inset: 0;
    display: flex;
    flex-direction: column;
    min-height: 0;
    min-width: 0;
    background: var(--bg);
    color: var(--text);
    visibility: hidden;
    pointer-events: none;
  }
  .editor-tab.active {
    visibility: visible;
    pointer-events: auto;
  }
  /* Hang-recovery banner. Sits at the very top of the editor-tab
     body, above the menu bubble + the editor host. Uses the
     `--warn-text` palette so it reads as an attention-needed
     affordance without competing with the editor's content area
     below. Stays compact (single row) so it doesn't push the
     document down dramatically. */
  .recovery-banner {
    display: flex;
    align-items: center;
    gap: 0.75rem;
    padding: 0.5rem 1rem;
    background: color-mix(in srgb, var(--warn-text) 12%, var(--bg));
    border-bottom: 1px solid var(--border);
    color: var(--text);
    font-size: 0.875rem;
  }
  .recovery-banner-text {
    flex: 1;
    min-width: 0;
  }
  .recovery-banner-btn {
    padding: 0.25rem 0.75rem;
    background: var(--btn-bg);
    border: 1px solid var(--btn-border);
    border-radius: 4px;
    color: var(--text);
    font-size: 0.875rem;
    cursor: pointer;
  }
  .recovery-banner-btn:hover {
    border-color: var(--btn-hover);
  }
  .recovery-banner-restore {
    background: var(--warn-text);
    color: var(--bg);
    border-color: var(--warn-text);
  }
  .recovery-banner-restore:hover {
    opacity: 0.9;
    border-color: var(--warn-text);
  }
  /* Tab menu bubble. Fixed-position so it anchors to the trigger
     button regardless of which pane the user clicked in; the
     translateX clamp keeps it on-screen for tabs that sit near the
     right edge. Width matches the longest action label plus the
     icon column so the buttons read as a tidy list.

     Bouncy reveal: the bubble enters via a `bubble-pop` keyframe
     using an easeOutBack curve (small
     overshoot on the way in so the menu reads as alive rather than
     mechanical). Hover gives a tiny scale-up for the same reason. */
  .tab-menu-bubble {
    position: fixed;
    z-index: 25500;
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: 8px;
    box-shadow: 0 6px 20px rgba(0, 0, 0, 0.18);
    padding: 6px;
    min-width: 220px;
    max-width: calc(100vw - 16px);
    /* Pull back if the anchor pushes us past the viewport. */
    max-height: calc(100vh - 24px);
    overflow-y: auto;
    color: var(--text);
    font-size: 13px;
    /* Anchor the bouncy reveal to the top-left of the bubble so the
       overshoot grows away from the trigger button rather than from
       the center of the popover (which would visually drift it
       sideways during the bounce). */
    transform-origin: top left;
    animation: bubble-pop 260ms var(--ease-pop);
    transition: transform 200ms var(--ease-pop);
  }
  .tab-menu-bubble:hover {
    transform: scale(1.015);
  }
  @keyframes bubble-pop {
    0% {
      opacity: 0;
      transform: scale(0.92);
    }
    100% {
      opacity: 1;
      transform: scale(1);
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .tab-menu-bubble {
      animation: none;
      transition: none;
    }
    .tab-menu-bubble:hover {
      transform: none;
    }
  }
  .page-width-row {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 4px;
  }
  .page-width-label {
    color: var(--text-secondary);
    font-size: 12px;
    min-width: 64px;
    white-space: nowrap;
  }
  .page-width-slider {
    flex: 1;
    accent-color: var(--btn-hover);
  }
  .page-width-value {
    min-width: 40px;
    text-align: right;
    color: var(--text-secondary);
    font-size: 12px;
    font-variant-numeric: tabular-nums;
  }

  .action-list {
    display: flex;
    flex-direction: column;
    padding-top: 4px;
  }
  /* A run of action rows inside the tab menu's dialog: a menu of its own
     that lays its rows out as the list around it does. */
  .menu-rows {
    display: flex;
    flex-direction: column;
  }
  .mbtn {
    display: flex;
    align-items: center;
    gap: 8px;
    background: none;
    border: 0;
    border-radius: 4px;
    cursor: pointer;
    color: var(--text);
    font: inherit;
    font-size: 13px;
    padding: 6px 8px;
    text-align: left;
    transform-origin: left center;
    transition:
      background 80ms ease,
      color 80ms ease,
      transform 260ms var(--ease-pop);
  }
  .mbtn:hover {
    background: var(--hover-bg);
    transform: scale(1.02);
  }
  @media (prefers-reduced-motion: reduce) {
    .mbtn {
      transition: background 80ms ease, color 80ms ease;
    }
    .mbtn:hover {
      transform: none;
    }
  }
  .mbtn-icon {
    width: 18px;
    text-align: center;
    color: var(--text);
    flex-shrink: 0;
    display: inline-flex;
    align-items: center;
    justify-content: center;
  }
  .mbtn-label { flex: 1; }
  /* Chord column on the right edge. Matches the tab-menu family so
     editor, terminal, and graph bubbles read consistently. Empty cells
     still occupy the slot so the column stays aligned even on
     rows that don't have a registered shortcut. */
  .mbtn-chord {
    margin-left: 1.5rem;
    color: var(--text-secondary);
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 11.5px;
  }
  /* Group separator inside the action list. Same shape as the other
     tab menus so the overlay menus and file tab menu read alike. */
  .msep {
    height: 1px;
    background: var(--separator, var(--border));
    margin: 4px 2px;
  }

  /* One-off error surfacing for the active tab. Save is implicit
     via Cmd/Ctrl+S handled at the pane level. */
  .editor-toolbar {
    padding: 0.25rem 0.5rem;
    background: var(--bg-card);
    border-bottom: 1px solid var(--border);
    font-size: 14px;
    color: #d33;
  }
  .missing-toolbar {
    color: var(--text-primary);
    font-weight: 600;
  }
  .loading-toolbar {
    color: var(--muted);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 0.75rem;
  }
  .loading-toolbar button {
    border: 1px solid var(--border);
    background: transparent;
    color: var(--text-primary);
    border-radius: 6px;
    padding: 0.2rem 0.6rem;
    font: inherit;
    cursor: pointer;
  }
  /* Menu-top inline rename input. */
  .name-row {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 4px 0 6px;
  }
  .name-label {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    color: var(--text-secondary);
    font-size: 12px;
    text-transform: lowercase;
    letter-spacing: 0.02em;
    flex-shrink: 0;
  }
  .name-input {
    flex: 1;
    min-width: 0;
    background: var(--bg);
    border: 1px solid var(--border);
    border-radius: 4px;
    color: var(--text);
    font: inherit;
    font-size: 13px;
    padding: 3px 6px;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  }
  .name-input:focus {
    outline: none;
    border-color: var(--accent);
  }
  .placeholder {
    flex: 1;
    display: flex;
    align-items: center;
    justify-content: center;
    color: var(--text-secondary);
    font-style: italic;
  }
  .error-placeholder {
    color: var(--danger-text, #d33);
    padding: 1rem;
    text-align: center;
  }
  /* A draft's actions sit under the draft body, in its gutter and at its
     text size. */
  .draft-actions {
    padding: 0 0.7rem 0.8rem;
    font-size: 12.5px;
  }
  .missing-file-state {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 0.75rem;
    padding: 1.25rem;
    text-align: center;
    color: var(--text-secondary);
  }
  .missing-title {
    color: var(--text-primary);
    font-size: 1rem;
    font-weight: 650;
  }
  .missing-path {
    max-width: min(42rem, 90%);
    overflow-wrap: anywhere;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 12px;
  }
  .missing-suggest {
    max-width: min(42rem, 90%);
    overflow-wrap: anywhere;
    font-size: 13px;
    color: var(--text-secondary);
  }
  .missing-held {
    color: var(--danger-text, #d33);
  }
  /* The text of a tab whose file went, to read, select and copy: it takes
     the room the state has left and scrolls inside it. */
  .missing-text {
    flex: 1 1 8rem;
    min-height: 4rem;
    width: min(42rem, 90%);
    box-sizing: border-box;
    padding: 0.6rem 0.7rem;
    border: 1px solid var(--border);
    border-radius: 6px;
    background: var(--bg-card);
    color: var(--text-primary);
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 12.5px;
    line-height: 1.5;
    text-align: left;
    resize: none;
  }
  .missing-suggest code {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 12px;
    color: var(--text-primary);
  }
  .missing-actions {
    display: flex;
    flex-wrap: wrap;
    justify-content: center;
    gap: 0.5rem;
  }
  .missing-actions button {
    display: inline-flex;
    align-items: center;
    gap: 0.35rem;
    height: 2rem;
    padding: 0 0.7rem;
    border: 1px solid var(--border);
    border-radius: 6px;
    background: var(--bg-card);
    color: var(--text-primary);
    font: inherit;
    cursor: pointer;
  }
  .missing-actions button:hover {
    background: var(--bg-hover, var(--bg-card));
  }
  .missing-actions button:disabled {
    opacity: 0.6;
    cursor: default;
  }
  .missing-actions button.suggest-reopen {
    border-color: var(--link);
    background: var(--link);
    color: var(--bg-card);
  }
  .missing-actions button.suggest-reopen:hover {
    filter: brightness(1.08);
  }
  .editor-inspector-row {
    overflow-x: auto;
    position: relative;
    isolation: isolate;
    flex: 1;
    display: flex;
    min-height: 0;
    min-width: 0;
  }
  /* Wraps the WYSIWYG editor and its floating style toolbar so the
     toolbar can pin to the top-left of the editor canvas. position:
     relative establishes the toolbar's containing block; flex:1 +
     min-height:0 lets the editor inside take its full slot in the
     surrounding flex row. */
  .status-slot {
    display: contents;
  }
  .status-slot.aside {
    display: none;
  }
  .editor-host {
    position: relative;
    flex: 1;
    display: flex;
    min-height: 0;
    min-width: 200px;
  }
</style>
