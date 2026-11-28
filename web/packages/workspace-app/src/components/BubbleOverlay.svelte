<!-- Survey overlay for `cs terminal survey`.

     Renders ONE survey slot (per-terminal): a markdown problem
     body, up to 4 vertically aligned numbered options, and (standard on
     EVERY survey) an [F] follow-up plus a Dismiss. Picking an option (click or
     1..N), [F] (click or F), or Dismiss (click, X, or Escape) POSTs the reply,
     which unblocks the waiting CLI. The overlay is modal over its slot; the CLI
     is blocked on the reply, so the three exits are option / followup /
     dismissed - all real replies, no silent close that could hang the CLI.

     `tabId` selects the slot: a terminal tab id => render PER-TERMINAL, anchored
     over THAT terminal only (mounted inside its TerminalTab), so two terminals
     show independent surveys and the rest of the window stays usable. `null` =>
     the window-wide fallback (a centered modal over the whole window), mounted
     once at the App root for surveys with no resolvable target. -->
<script lang="ts">
  import { tick } from "svelte";
  import { renderMarkdownWithBreaks } from "../api/markdown";
  import {
    surveyFor,
    surveyBusy,
    pickOption,
    requestFollowup,
    dismissSurvey,
    type SurveySlot,
  } from "../state/survey.svelte";
  import { consumeKey } from "../state/shortcuts";
  import { activeTabInPane, layout, openLinkTarget, tabFocusPulse } from "../state/tabs.svelte";
  import { windowCaps } from "../state/windowCaps";
  import { openLinkBubble, openRowFor, openRowTarget, type OpenPath } from "../editor/bubbles/open_row";
  import type { BubbleHandle } from "../editor/bubbles/types";
  import { canTakeFocus } from "@chan/web-shared/modal-focus";
  import { handKeyboardToOwner, mayFocus, ownerTag, registerKeyboardTaker } from "../state/keyboardOwner.svelte";

  let {
    tabId = null,
    shown = true,
    restoreFocus,
  }: {
    tabId?: SurveySlot;
    shown?: boolean;
    restoreFocus?: () => void;
  } = $props();

  const slot = $derived(tabId);
  const active = $derived(surveyFor(slot));
  const busy = $derived(surveyBusy(slot));

  function ownsKeyboard(): boolean {
    if (slot === null) return true;
    const pane = layout.nodes[layout.activePaneId];
    return pane?.kind === "leaf" && activeTabInPane(pane)?.id === slot;
  }

  // Sequential navigation never moves the active pane, so a survey that does
  // not own the keyboard keeps its buttons out of the Tab order: a Tab walk
  // from the focused pane passes its card by. A press still answers it, since
  // the pane makes itself the focused one on the press first.
  const buttonTabIndex = $derived(ownsKeyboard() ? 0 : -1);

  // The body's markup can hold focusables of its own, which leave the Tab
  // order with the buttons and get their own tabindex back when the survey
  // owns the keyboard: a link in any namespace (a bare URL the markdown links,
  // an SVG link by either spelling, an image map's area), a control, a
  // details, whose summary the browser supplies when the markup has none,
  // media with controls, the embed frame the markdown makes of a video link,
  // an element with a tabindex of its own, and a scroll container, which
  // Chrome and Firefox put in the Tab order. A negative tabindex still lets
  // a press focus them. Two shapes stay in the Tab order. The
  // sanitizer strips `contenteditable` but keeps the `style` attribute, so
  // an element made editable by `-webkit-user-modify` stays: the property
  // is non-standard, and focus that reaches such an element answers nothing
  // and is let go at the next pulse, though keys typed there before it is
  // let go edit its text. A scroll container that one of the app's own
  // stylesheet rules makes of a body element, by a class or another
  // attribute its markup carries, only after the hold ran (a rule of the
  // stylesheet a deck's outline connects while it shows) stays too, since
  // `scrolls` reads the computed style only when the body or the panes
  // change.
  const BODY_FOCUSABLE =
    "[*|href], button, input, select, textarea, iframe, details, summary, " +
    "audio[controls], video[controls], [tabindex]";
  // A Tab-order rule must never take the terminal tab down, so an element
  // whose style the engine cannot compute (jsdom throws on MathML) is left
  // to the selector.
  function scrolls(el: Element): boolean {
    try {
      const { overflowX, overflowY } = getComputedStyle(el);
      return [overflowX, overflowY].some((overflow) => overflow === "auto" || overflow === "scroll");
    } catch {
      return false;
    }
  }
  let body = $state<HTMLDivElement | null>(null);
  $effect(() => {
    // A new body replaces the markup, so the hold moves to the new elements.
    active?.bodyMarkdown;
    if (!body || ownsKeyboard()) return;
    const held = [...body.querySelectorAll("*")]
      .filter((el) => el.matches(BODY_FOCUSABLE) || scrolls(el))
      .map((el) => [el, el.getAttribute("tabindex")] as const);
    for (const [el] of held) el.setAttribute("tabindex", "-1");
    return () => {
      for (const [el, own] of held) {
        if (own === null) el.removeAttribute("tabindex");
        else el.setAttribute("tabindex", own);
      }
    };
  });

  // A visible survey owns the keyboard only in its focused pane. Retain its
  // first return target across tab and pane switches. Read live ownership in
  // the effect and its queued callbacks, since docking can move the terminal
  // without remounting this overlay, and focus can move before a callback.
  let card = $state<HTMLDivElement | null>(null);
  let overlay = $state<HTMLDivElement | null>(null);
  let returnFocus: HTMLElement | null = null;
  let focusedSurveyId: string | null = null;

  // Handed the keyboard as its owner, the survey's card takes it while its
  // survey shows where it owns the keyboard.
  $effect(() => {
    if (!overlay) return;
    return registerKeyboardTaker(overlay, () => {
      if (shown && active && ownsKeyboard()) card?.focus({ preventScroll: true });
    });
  });
  $effect(() => {
    const id = active?.surveyId ?? null;
    const eligible = ownsKeyboard();
    // Window-wide surveys are unrelated to terminal-tab rotation. Avoid
    // making their focus behavior depend on terminal pulses.
    if (slot !== null) tabFocusPulse.value;
    if (!id) {
      if (!focusedSurveyId) return;
      focusedSurveyId = null;
      const target = returnFocus;
      returnFocus = null;
      queueMicrotask(() => {
        // The remembered element gets the keyboard back only where the
        // keyboard's owner lets it: a survey closing under a dialog, the
        // launcher or an overlay must not move focus into the composer
        // behind them, and a remembered survey card takes it only while its
        // survey owns the keyboard.
        const mayRestore = mayFocus(target?.isConnected ? target : null);
        if (!active && shown && ownsKeyboard() && mayRestore) {
          if (target?.isConnected) target.focus({ preventScroll: true });
          else restoreFocus?.();
        } else if (!active && slot === null && !canTakeFocus(document.activeElement)) {
          // A window-wide survey held the keyboard over the owner under it
          // (a dialog): its close hands the keyboard back to that owner.
          handKeyboardToOwner();
        }
      });
      return;
    }
    // A hidden survey must not hold the visible tab's keyboard; an unfocused
    // one must not hold another pane's, whether its card took the keyboard or
    // focus reached the card some other way. Keep the survey and its return
    // target intact for the later tab or pane return.
    if (!shown || !eligible) {
      if (!eligible && card?.contains(document.activeElement)) {
        (document.activeElement as HTMLElement | null)?.blur();
      }
      return;
    }
    if (!focusedSurveyId) {
      const current = document.activeElement;
      if (current instanceof HTMLElement && current !== document.body) {
        // A per-terminal survey first shown from a hidden tab can observe the
        // previous tab or the clicked tab header. Only remember a target from
        // inside the owning terminal; TerminalTab refocuses its terminal
        // itself when no eligible target exists.
        const owner = card?.closest(".terminal-tab");
        returnFocus = slot === null || owner?.contains(current) ? current : null;
      }
    }
    // A card over a terminal asks the keyboard's owner: it takes the keyboard
    // only while nothing above it holds it (a dialog, a window-wide survey,
    // an overlay, the Computers launcher). Asking reads the owners' state, so
    // this effect runs again when the owner above lets go, and the card takes
    // the keyboard then.
    if (slot !== null) {
      if (!mayFocus(card)) return;
      focusedSurveyId = id;
      (document.activeElement as HTMLElement | null)?.blur();
      queueMicrotask(() => {
        if (shown && active?.surveyId === id && ownsKeyboard() && mayFocus(card)) {
          card?.focus({ preventScroll: true });
        }
      });
      return;
    }
    // The window-wide card takes the keyboard on its arrival where the
    // keyboard's owner lets it: it paints over the dialogs of its tier and
    // takes it from them, and leaves it to the Computers launcher and the
    // covers over the window. Asking reads the owners' state, so this effect
    // runs again when one lets go. Once it took the keyboard, a re-run (a
    // pane event) leaves the keyboard where its owner holds it.
    if (focusedSurveyId === id || !mayFocus(card)) return;
    focusedSurveyId = id;
    (document.activeElement as HTMLElement | null)?.blur();
    queueMicrotask(() => {
      if (shown && active?.surveyId === id && ownsKeyboard() && mayFocus(card)) {
        card?.focus({ preventScroll: true });
      }
    });
  });

  // The overlay covers its terminal, or the window, around the card, so a
  // press outside the card lands on the overlay itself, which no element
  // focuses: the press's default would blur the card and drop the keyboard
  // to the page, where an answer key answers nothing. Cancelling it leaves
  // the keyboard where it was. Once the press's handlers have run, a
  // terminal's pane making itself the focused one among them, the card
  // takes the keyboard wherever its survey owns it, unless an element in
  // the card holds it already: from the page, or from a control outside
  // the card, it comes to the card, so an answer key typed next answers.
  // A press on the card or in it keeps its default, so a body link or a
  // button takes focus and the body's text can be selected. A press of any
  // button is held, since the pane makes itself the focused one on any.
  function holdKeyboardOnCard(e: MouseEvent): void {
    if (e.target !== e.currentTarget) return;
    e.preventDefault();
    // Svelte runs the `onmousedown` of every element the press reaches, the
    // pane's among them, from one delegated listener, so `tick` resolves
    // after all of them, with the state they changed applied.
    void tick().then(() => {
      if (!ownsKeyboard() || !mayFocus(card)) return;
      if (!card?.contains(document.activeElement)) card?.focus({ preventScroll: true });
    });
  }

  // A link in the body follows the editor's model. A plain click shows the
  // editor's drop-down under the link, its OPEN row with the href as
  // written, which Enter or a press on the row opens; Cmd or Ctrl with a
  // click opens the target at once. The click is always cancelled, the
  // middle button's too, so the app's tab or window never follows a body
  // link, and a link whose target opens nothing (another scheme, a bare
  // fragment, a path out of the workspace, any path in a window with no
  // workspace) shows nothing. A relative path resolves against the
  // workspace root, as the editor resolves one in a document with no path,
  // and opens in the focused pane, the survey's own after the press. The
  // drop-down's keys come through the card's keydown, never through the
  // link's focus, which WebKit for macOS does not give a pressed link.
  //
  // The cancel covers every element that carries an href, so no engine's
  // reading of one can follow it; the drop-down's target is the nearest
  // element an engine follows as a link (an HTML link or image map area,
  // an SVG link by either spelling, a MathML element with an href), so an
  // SVG image inside an SVG link shows the link's target, and an element
  // that only carries the attribute shows nothing.
  const HREF_CARRIER = "[*|href]";
  const XLINK = "http://www.w3.org/1999/xlink";
  const HTML_NS = "http://www.w3.org/1999/xhtml";
  const SVG_NS = "http://www.w3.org/2000/svg";
  const MATHML_NS = "http://www.w3.org/1998/Math/MathML";
  const openPath: OpenPath = (target) => void openLinkTarget(target);
  let linkMenu: { link: Element; anchor: Element; handle: BubbleHandle } | null = null;

  function isLink(el: Element): boolean {
    switch (el.namespaceURI) {
      case HTML_NS:
        return (el.localName === "a" || el.localName === "area") && el.hasAttribute("href");
      case SVG_NS:
        return el.localName === "a" && (el.hasAttribute("href") || el.hasAttributeNS(XLINK, "href"));
      case MATHML_NS:
        return el.hasAttribute("href");
      default:
        return false;
    }
  }

  function hrefCarrierOf(e: Event): Element | null {
    const carrier = (e.target as Element | null)?.closest?.(HREF_CARRIER) ?? null;
    return carrier && body?.contains(carrier) ? carrier : null;
  }

  // The body's listeners hear only events inside the body, so the walk
  // ends there.
  function linkOf(e: Event): Element | null {
    for (let el = e.target as Element | null; el && el !== body; el = el.parentElement) {
      if (isLink(el)) return el;
    }
    return null;
  }

  // The map an image is drawn with, by HTML's hash-name reference as
  // engines resolve it: the first map in the image's tree, in tree order,
  // whose name or id equals what follows the usemap's first "#", case and
  // all. A later map of that name is drawn in no image that names it.
  function mapOf(img: HTMLImageElement): HTMLMapElement | null {
    const usemap = img.getAttribute("usemap") ?? "";
    const hash = usemap.indexOf("#");
    const ref = hash < 0 ? "" : usemap.slice(hash + 1);
    if (ref === "") return null;
    for (const map of (img.getRootNode() as ParentNode).querySelectorAll("map")) {
      if (ref === map.name || ref === map.id) return map;
    }
    return null;
  }

  // An image map's area has no box of its own (an engine lays out none for
  // it, so its rect is all zeros): it is drawn in every image drawn with
  // its map. Its drop-down sits under the body's image the click
  // landed in, or, for a click with no point (an engine's click for Enter
  // on a focused area, which has no press before it and names the
  // viewport's origin) or a point in none of them, under the first such
  // image in the body.
  //
  // A click names the whole pixel its press stood in (an engine rounds the
  // point down), so the image pressed is the one painted on top (the last
  // in the body) that holds the pixel's centre, and failing that, for a
  // press in the sliver of the pixel an image's fractional edge leaves, the
  // one on top that the pixel overlaps. Two images that touch share no
  // point, so an image holding the pixel's centre never loses the press to
  // a neighbour that only touches it. An image with no width or no height
  // paints nothing, so no press lands in it.
  function anchorOf(link: Element, e: MouseEvent): Element {
    if (!(link instanceof HTMLAreaElement) || !body) return link;
    const map = link.closest("map");
    const images = map ? [...body.querySelectorAll("img")].filter((img) => mapOf(img) === map) : [];
    if (e.detail === 0 && e.clientX === 0 && e.clientY === 0) return images[0] ?? link;
    const topmostAt = (x: number, y: number, size: number): HTMLImageElement | undefined => {
      for (let i = images.length - 1; i >= 0; i--) {
        const box = images[i].getBoundingClientRect();
        if (box.width > 0 && box.height > 0 && box.left < x + size && x < box.right && box.top < y + size && y < box.bottom) return images[i];
      }
      return undefined;
    };
    const pressed = topmostAt(e.clientX + 0.5, e.clientY + 0.5, 0) ?? topmostAt(e.clientX, e.clientY, 1);
    return pressed ?? images[0] ?? link;
  }

  // The survey holds the keyboard where the keyboard's owner lets its card
  // take it: its pane is the focused one and nothing above holds it (a
  // window-wide survey over a terminal's, a dialog, an overlay such as
  // Search, Settings or the command deck, the Computers launcher, a cover
  // over the window).
  function holdsKeyboard(): boolean {
    return shown && active !== null && card !== null && mayFocus(card);
  }

  function closeLinkMenu(): void {
    const menu = linkMenu;
    linkMenu = null;
    menu?.handle.dismiss();
  }

  function onBodyClick(e: MouseEvent): void {
    if (!hrefCarrierOf(e)) return;
    e.preventDefault();
    const link = linkOf(e);
    if (!link || !holdsKeyboard()) return;
    const href = link.getAttribute("href") ?? link.getAttributeNS(XLINK, "href") ?? "";
    const opensPaths = windowCaps.workspace;
    if (e.metaKey || e.ctrlKey) {
      closeLinkMenu();
      const hit = openRowFor(href, null, opensPaths);
      if (hit) openRowTarget(hit, openPath);
      return;
    }
    // A second click on the link keeps its drop-down, as the editor's
    // caret staying in the link does; an area's second click in another
    // image that uses its map moves the drop-down there.
    const anchor = anchorOf(link, e);
    if (linkMenu?.link === link && linkMenu.anchor === anchor) return;
    closeLinkMenu();
    const handle = openLinkBubble({
      host: link,
      anchor,
      url: href,
      onOpenLink: opensPaths ? openPath : undefined,
      onDismiss: () => {
        if (linkMenu?.handle === handle) linkMenu = null;
      },
    });
    if (handle) linkMenu = { link, anchor, handle };
  }

  function onBodyAuxclick(e: MouseEvent): void {
    if (hrefCarrierOf(e)) e.preventDefault();
  }

  // Listened on the body itself rather than through Svelte's delegation at
  // the app's root, so no listener between the two that stops the click can
  // leave a link its default.
  $effect(() => {
    const el = body;
    if (!el) return;
    el.addEventListener("click", onBodyClick);
    el.addEventListener("auxclick", onBodyAuxclick);
    return () => {
      el.removeEventListener("click", onBodyClick);
      el.removeEventListener("auxclick", onBodyAuxclick);
    };
  });

  // The drop-down lasts while its survey shows and holds the keyboard: a
  // survey answered, replaced or hidden, or one whose pane stops being the
  // focused one or that an owner above takes the keyboard from, takes its
  // drop-down with it, as the overlay's unmount does. One left open under
  // an owner above would answer Enter at the card once that owner let go.
  const linkMenuOwner = $derived(holdsKeyboard() ? (active?.surveyId ?? null) : null);
  $effect(() => {
    linkMenuOwner;
    return closeLinkMenu;
  });

  // As the editor's drop-down closes when the caret leaves its link, the
  // card's closes when the keyboard moves to another control in the card
  // (an answer, Follow up, Dismiss, another body link), so Enter there is
  // that control's. The keyboard moving onto the card itself or onto the
  // link keeps it.
  function onCardFocusin(e: FocusEvent): void {
    const menu = linkMenu;
    if (!menu || e.target === card || menu.link.contains(e.target as Node)) return;
    closeLinkMenu();
  }

  // The keyboard leaving the card (Shift+Tab from the body's first link to
  // the pane's tab strip) takes it where no key reaches the drop-down, so
  // the drop-down closes too. A focus loss that names no element to go to,
  // the window's own, leaves the link focused for the window's return and
  // keeps it.
  function onCardFocusout(e: FocusEvent): void {
    const to = e.relatedTarget as Node | null;
    if (to && !card?.contains(to)) closeLinkMenu();
  }

  // Number keys 1..N pick an option; F follows up; X or Escape dismisses. F
  // and X/Escape are standard on every survey. Scoped to the focused
  // card (NOT the window) so each terminal's survey handles its own keys, a
  // focused terminal does not swallow the keystroke into its PTY, and a handled
  // Escape does not bubble out to close other overlays. The card answers them
  // unmodified, as the viewers do: a chord with Ctrl, Cmd or Alt held is the
  // app's and travels on. A body link's open drop-down answers first: Escape
  // closes it, so a second Escape dismisses, and Enter, with Cmd or Ctrl or
  // without, opens its link; the survey's own keys still answer under it. A
  // card whose survey does not own the keyboard answers no key: focus can
  // still reach it (a script, assistive technology), and its keys travel on
  // as from any element outside the focused pane.
  function onCardKeydown(e: KeyboardEvent): void {
    const s = active;
    if (!s) return;
    if (!ownsKeyboard()) return;
    if (linkMenu && !e.isComposing && linkMenu.handle.handleKey(e)) {
      consumeKey(e);
      return;
    }
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    if (e.key >= "1" && e.key <= "9") {
      const idx = Number(e.key) - 1;
      if (idx < s.options.length) {
        consumeKey(e);
        void pickOption(slot, idx);
      }
      return;
    }
    if (e.key === "f" || e.key === "F") {
      consumeKey(e);
      void requestFollowup(slot);
      return;
    }
    if (e.key === "x" || e.key === "X" || e.key === "Escape") {
      consumeKey(e);
      void dismissSurvey(slot);
    }
  }
</script>

{#if active && shown}
  <!-- A pointer target only, so it takes no tabindex: the card is the
       survey's focusable surface and answers its keys. -->
  <!-- svelte-ignore a11y_interactive_supports_focus -->
  <div
    bind:this={overlay}
    class="survey-overlay"
    class:per-terminal={slot !== null}
    role="dialog"
    aria-modal="true"
    data-keyboard-owner={slot === null ? ownerTag("modal") : ownerTag("terminal-survey", slot)}
    onmousedown={holdKeyboardOnCard}
  >
    <!-- The card is the focusable survey surface (tabindex -1, focused on
         appear); its keydown is the 1..N / F / X shortcut handler, scoped here
         rather than the window so each terminal's survey owns its own keys. -->
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div
      class="survey-card"
      tabindex="-1"
      bind:this={card}
      onkeydown={onCardKeydown}
      onfocusin={onCardFocusin}
      onfocusout={onCardFocusout}
      onscrollcapture={closeLinkMenu}
    >
      {#if active.title}
        <h2 class="survey-title">{active.title}</h2>
      {/if}
      <!-- renderMarkdownWithBreaks is DOMPurify-sanitized (web/packages/workspace-app/src/api/markdown.ts),
           so {@html} is safe for the agent-supplied body. `breaks: true` so a
           single authored newline renders as a line break (survey bodies are
           hand-written multi-line prompts). Strict wikilink labels: a body is
           an agent's prose about code, so a shell test's brackets read as
           typed while a plain link shows its label. -->
      <div class="survey-body" bind:this={body}>{@html renderMarkdownWithBreaks(active.bodyMarkdown, { wikilinks: "strict" })}</div>
      <ul class="survey-options">
        {#each active.options as option, i (i)}
          <li>
            <button
              type="button"
              class="survey-option"
              tabindex={buttonTabIndex}
              disabled={busy}
              onclick={() => pickOption(slot, i)}
            >
              <span class="survey-option-key">{i + 1}</span>
              <span class="survey-option-label">{option}</span>
            </button>
          </li>
        {/each}
      </ul>
      <!-- F (follow up) + Dismiss are standard on every survey (not an
           opt-in). F defers with a paper-trail file; Dismiss sends a
           distinct "dismissed" reply (no file) so the asking agent can tell the
           host dropped it. -->
      <div class="survey-actions">
        <button
          type="button"
          class="survey-followup"
          tabindex={buttonTabIndex}
          disabled={busy}
          onclick={() => requestFollowup(slot)}
        >
          [F] Follow up later
        </button>
        <button
          type="button"
          class="survey-dismiss"
          tabindex={buttonTabIndex}
          disabled={busy}
          onclick={() => dismissSurvey(slot)}
        >
          [X] Dismiss
        </button>
      </div>
    </div>
  </div>
{/if}

<style>
  /* Window-wide: over the panes, the menus (29000), the command deck
     (29800 at most) and the dialogs (ModalShell's 26000 and up), whose
     keyboard it holds by painting over them, and under the covers over the
     window (the reconnect cover's 30000 and up), which paint over it and
     hold the keyboard while they show. */
  .survey-overlay {
    position: fixed;
    inset: 0;
    z-index: 29900;
    background: color-mix(in srgb, var(--bg) 70%, transparent);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 2rem;
    box-sizing: border-box;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  }
  /* Per-terminal: cover only the owning terminal (the .terminal-tab is the
     position:relative context), so the survey sits over its own terminal and
     other terminals stay usable. Below the terminal menu bubble (z 25500) but
     above the terminal's canvas. */
  .survey-overlay.per-terminal {
    position: absolute;
    z-index: 24000;
    /* 5% border all around the owning terminal: the card fills the padded
       area below (~90% of the pane on every side), not a narrow 520px widget. */
    padding: 5%;
  }
  .survey-card {
    width: min(520px, 92vw);
    max-height: 86vh;
    overflow-y: auto;
    background: var(--bg);
    color: var(--text);
    border: 1px solid var(--border);
    border-radius: 10px;
    box-shadow: 0 12px 40px rgba(0, 0, 0, 0.35);
    padding: 1.25rem 1.5rem;
    box-sizing: border-box;
    outline: none;
  }
  .per-terminal .survey-card {
    /* Fill the 5%-padded overlay (~90% of the pane); drop the 520px cap so
       it's the wide panel, not a centered narrow widget. Content scrolls
       (overflow-y on .survey-card) when the body is long. */
    width: 100%;
    max-height: 100%;
  }
  .survey-title {
    margin: 0 0 0.75rem;
    font-size: 16px;
    font-weight: 600;
  }
  .survey-body {
    font-size: 16px;
    line-height: 1.5;
    margin-bottom: 1rem;
  }
  .survey-body :global(p) {
    margin: 0 0 0.6rem;
  }
  .survey-body :global(code) {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 0.9em;
  }
  .survey-options {
    list-style: none;
    margin: 0 0 0.75rem;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
  }
  .survey-option {
    display: flex;
    align-items: center;
    gap: 0.6rem;
    width: 100%;
    text-align: left;
    padding: 0.6rem 0.75rem;
    background: var(--bg);
    color: var(--text);
    border: 1px solid var(--border);
    border-radius: 7px;
    cursor: pointer;
    font-size: 15px;
  }
  .survey-option:hover:not(:disabled),
  .survey-option:focus-visible {
    border-color: var(--text);
  }
  .survey-option:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .survey-option-key {
    flex: 0 0 auto;
    min-width: 1.4em;
    height: 1.4em;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border: 1px solid var(--border);
    border-radius: 4px;
    font-size: 12px;
    color: var(--text-secondary);
  }
  .survey-option-label {
    flex: 1 1 auto;
  }
  /* Actions row: [F] follow-up (dashed = soft defer, takes the width)
     and Dismiss (solid = firm drop, sits on the right). */
  .survey-actions {
    display: flex;
    gap: 0.5rem;
    align-items: stretch;
  }
  .survey-followup {
    flex: 1 1 auto;
    padding: 0.5rem 0.75rem;
    background: transparent;
    color: var(--text-secondary);
    border: 1px dashed var(--border);
    border-radius: 7px;
    cursor: pointer;
    font-size: 13px;
  }
  .survey-followup:hover:not(:disabled),
  .survey-followup:focus-visible {
    color: var(--text);
    border-color: var(--text);
  }
  .survey-followup:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .survey-dismiss {
    flex: 0 0 auto;
    padding: 0.5rem 0.9rem;
    background: transparent;
    color: var(--text-secondary);
    border: 1px solid var(--border);
    border-radius: 7px;
    cursor: pointer;
    font-size: 13px;
  }
  .survey-dismiss:hover:not(:disabled),
  .survey-dismiss:focus-visible {
    color: var(--text);
    border-color: var(--text);
  }
  .survey-dismiss:disabled {
    opacity: 0.5;
    cursor: default;
  }
</style>
