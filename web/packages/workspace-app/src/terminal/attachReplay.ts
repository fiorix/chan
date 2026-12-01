import { copyTerminalKeyboardProtocolState, type TerminalKeyboardProtocolState } from "./keymap";
import type { PtyWriteOrigin } from "./connection";
import { replayScreenOf, type ReplayScreen } from "./replayScreen";

export type ReplaySession = {
  id: string;
  generation: number;
  seq: number;
  replay_bytes?: number;
  missed_bytes?: number;
  replay_screen?: unknown;
};

type Resume = { since: number; parsed: number };
type Continuation = { start: number; length: number; taken: number; parsed: number; lossFrom: number | null };
type Replay = {
  active: boolean;
  suppressReplies: boolean;
  continuation: Continuation | null;
};

export type AttachDial = {
  reattaching: boolean;
  resume: Resume | undefined;
  generation: number | undefined;
  sawSession: boolean;
  resetBeforeReplay: boolean;
  screenBeforeReplay: ReplayScreen | null;
};

export type ReplayEffect =
  | { type: "missedBytes"; count: number }
  | { type: "ack"; length: number; replay: boolean }
  | { type: "resetObservers" }
  | { type: "trackedModesOff" }
  | { type: "resetKeyboard" }
  | { type: "snapshotKeyboard" }
  | { type: "clearAlternateKeyboard" }
  | { type: "freshShellReset" }
  | { type: "resetScreen" }
  | { type: "restoreKeyboard"; protocol: TerminalKeyboardProtocolState }
  | { type: "notice"; count: number; parsed: boolean }
  | { type: "screen"; screen: ReplayScreen }
  | { type: "cancelSequence" };

type SessionEffect = ReplayEffect | { type: "adoptStream" } | { type: "acceptSession" };
type ChunkEffect = ReplayEffect | { type: "output"; skip: number; origin: PtyWriteOrigin };

/// The server resumes a kept view only from a nonzero cursor in its live
/// generation. This mirrors get_or_create_for_ws in chan-library's
/// terminal_sessions.rs; changing that rule also changes this predicate.
/// The redial tests' stand-in server uses this same statement.
export function resumesTerminalView(since: number | undefined, generation: number | undefined, liveGeneration: number): boolean {
  return since !== undefined && since > 0 && generation === liveGeneration;
}

/// A deterministic attach/replay decision machine with no widget, tab or
/// transport access. Consume effects synchronously, in order. Generators
/// leave later transitions unapplied if an earlier output write throws.
/// Snapshot effects take explicit observer input through rememberKeyboard.
export class AttachReplay {
  #receivedSeq = 0;
  #generation: number | null = null;
  #sawSession = false;
  // A cut continuation resumes from its parsed position, or the earlier
  // loss cursor until the recovery suffix has arrived. Other cuts re-ask
  // the whole ring and defer RIS until the first nonempty replay chunk.
  #cut: { resume: { parsed: number; lossFrom: number | null } | null } | null = null;
  #replay: Replay = { active: false, suppressReplies: false, continuation: null };
  // A same-generation cut retains this starting protocol so replayed
  // pushes are not applied over an already partly replayed keyboard stack.
  #keyboardBeforeReplay: TerminalKeyboardProtocolState | null = null;
  #pendingAlternateRecovery = false;
  #missedBytes = 0;

  get receivedSeq(): number { return this.#receivedSeq; }
  get generation(): number | null { return this.#generation; }

  dial(reattaching: boolean): { dial: AttachDial; effects: ReplayEffect[] } {
    this.#missedBytes = 0;
    const cut = this.#cut;
    const resume = !reattaching || !this.#sawSession || this.#generation === null
      ? undefined
      : cut === null
        ? { since: this.#receivedSeq, parsed: this.#receivedSeq }
        : cut.resume
          ? { since: cut.resume.lossFrom ?? cut.resume.parsed, parsed: cut.resume.parsed }
          : undefined;
    const dial: AttachDial = {
      reattaching, resume,
      generation: resume ? (this.#generation ?? undefined) : undefined,
      sawSession: false, resetBeforeReplay: false, screenBeforeReplay: null,
    };
    if (!resume) {
      this.#receivedSeq = 0;
      this.#generation = null;
    }
    return { dial, effects: [{ type: "missedBytes", count: 0 }] };
  }

  *session(dial: AttachDial, frame: ReplaySession, view: {
    priorId: string | undefined;
    keyboardProtocolGeneration: number | undefined;
    keyboardScreen: "main" | "alternate" | undefined;
    hasKeyboardProtocol: boolean;
  }): IterableIterator<SessionEffect> {
    const firstOnDial = !dial.sawSession;
    const { reattaching, resume, generation: liveResumeGeneration } = dial;
    const duplicateReplay = (reattaching && firstOnDial) ||
      (!firstOnDial && frame.id === view.priorId && frame.generation === this.#generation);
    // A live socket's recovery continues its stream after ready, including
    // cursor zero. The nonzero rule above belongs only to a dial's resume.
    const continued = frame.id !== view.priorId
      ? undefined
      : firstOnDial
        ? resumesTerminalView(resume?.since, liveResumeGeneration, frame.generation) ? resume : undefined
        : !this.#replay.active && frame.generation === this.#generation
          ? { since: this.#receivedSeq, parsed: this.#receivedSeq }
          : undefined;
    // Mirrors attach_resuming_with_progress in chan-library and the live
    // recovery in chan-server/src/routes/terminal.rs. Generation alone is
    // not a replacement instruction; the server's RIS is observed as output.
    const reconciles = (frame.missed_bytes ?? 0) > 0 && frame.id === view.priorId &&
      (firstOnDial ? (resume?.since ?? 0) > 0 : this.#receivedSeq > 0);
    if (reconciles) this.#pendingAlternateRecovery ||= view.keyboardScreen === "alternate";
    else yield* this.#finishAlternateRecovery(view.keyboardScreen);

    const continuation = continued && typeof frame.replay_bytes === "number"
      ? {
          start: frame.seq - frame.replay_bytes,
          length: frame.replay_bytes,
          taken: 0,
          parsed: continued.parsed,
          lossFrom: (frame.missed_bytes ?? 0) > 0 ? continued.since : null,
        }
      : null;
    if (continuation) this.#cut = null;
    this.#replay = {
      active: true, suppressReplies: duplicateReplay, continuation,
    };
    dial.resetBeforeReplay = this.#cut !== null && typeof frame.replay_bytes === "number" && frame.replay_bytes > 0;
    if (this.#cut) {
      yield { type: "resetObservers" };
      yield { type: "trackedModesOff" };
    }
    const resetFreshProtocol = firstOnDial && liveResumeGeneration === undefined &&
      view.keyboardProtocolGeneration !== frame.generation;
    if (resetFreshProtocol) yield { type: "resetKeyboard" };
    if ((view.hasKeyboardProtocol || resetFreshProtocol) &&
      (resetFreshProtocol || this.#cut === null || (liveResumeGeneration !== undefined && frame.generation !== liveResumeGeneration))) {
      yield { type: "snapshotKeyboard" };
    }
    dial.sawSession = true;
    this.#sawSession = true;
    this.#generation = frame.generation;
    this.#receivedSeq = frame.seq;
    yield { type: "adoptStream" };
    if (frame.id !== view.priorId) {
      yield { type: "resetKeyboard" };
      yield { type: "snapshotKeyboard" };
      yield { type: "freshShellReset" };
    }
    yield { type: "acceptSession" };
    this.#missedBytes = continued !== undefined && continuation !== null && continued.since < continued.parsed
      ? Math.max(0, continuation.start - continued.parsed)
      : Math.max(0, Math.floor(frame.missed_bytes ?? 0));
    yield { type: "missedBytes", count: this.#missedBytes };
    const screen = continuation === null || continuation.parsed < continuation.start
      ? replayScreenOf(frame.replay_screen) : null;
    dial.screenBeforeReplay = dial.resetBeforeReplay ? screen : null;
    if (!dial.resetBeforeReplay) {
      if (this.#missedBytes > 0) yield { type: "cancelSequence" };
      yield* this.#noticeAndScreen(screen, false);
    }
  }

  rememberKeyboard(protocol: TerminalKeyboardProtocolState | undefined): void {
    if (protocol) this.#keyboardBeforeReplay = copyTerminalKeyboardProtocolState(protocol);
  }

  *chunk(dial: AttachDial, length: number): IterableIterator<ChunkEffect> {
    yield { type: "ack", length, replay: this.#replay.active };
    if (dial.sawSession && !this.#replay.active) this.#receivedSeq += length;
    const continuation = this.#replay.active ? this.#replay.continuation : null;
    let skip = 0;
    if (continuation) {
      const at = continuation.start + continuation.taken;
      const raw = Math.min(length, continuation.length - continuation.taken);
      continuation.taken += raw;
      // The server sends the suffix in one message after raw replay.
      if (raw < length) continuation.lossFrom = null;
      skip = Math.min(raw, Math.max(0, continuation.parsed - at));
      if (skip === length) return;
    }
    if (dial.resetBeforeReplay && length > 0) {
      dial.resetBeforeReplay = false;
      yield { type: "resetScreen" };
      if (this.#keyboardBeforeReplay) {
        const protocol = copyTerminalKeyboardProtocolState(this.#keyboardBeforeReplay);
        protocol.kitty.screen = "main";
        yield { type: "restoreKeyboard", protocol };
      }
      yield* this.#noticeAndScreen(dial.screenBeforeReplay, true);
      dial.screenBeforeReplay = null;
    }
    yield {
      type: "output", skip,
      origin: this.#replay.active && this.#replay.suppressReplies ? "replay" : "live",
    };
  }

  *ready(dial: AttachDial, keyboardScreen: "main" | "alternate" | undefined): IterableIterator<ReplayEffect> {
    dial.resetBeforeReplay = false;
    this.#replay.active = false;
    yield* this.#finishAlternateRecovery(keyboardScreen);
    this.#cut = null;
    this.#replay.suppressReplies = false;
  }

  *close(): IterableIterator<ReplayEffect> {
    if (this.#replay.active) {
      const continuingReplay = this.#replay.continuation;
      this.#cut = {
        resume: continuingReplay && {
          parsed: Math.max(continuingReplay.parsed, continuingReplay.start + continuingReplay.taken),
          lossFrom: continuingReplay.lossFrom,
        },
      };
    }
    this.#replay.active = false;
    this.#replay.suppressReplies = false;
  }

  *reset(): IterableIterator<ReplayEffect> {
    // Disposing the view invalidates its cursor proof. The next fresh dial
    // and session answer decide whether to replace its saved protocol.
    this.#sawSession = false;
  }

  *#finishAlternateRecovery(screen: "main" | "alternate" | undefined): IterableIterator<ReplayEffect> {
    if (this.#pendingAlternateRecovery && screen === "main") {
      yield { type: "clearAlternateKeyboard" };
      if (this.#keyboardBeforeReplay) {
        this.#keyboardBeforeReplay.kitty.alternateFlags = 0;
        this.#keyboardBeforeReplay.kitty.alternateStack = [];
      }
    }
    this.#pendingAlternateRecovery = false;
  }

  *#noticeAndScreen(screen: ReplayScreen | null, parsed: boolean): IterableIterator<ReplayEffect> {
    const notice: ReplayEffect = { type: "notice", count: this.#missedBytes, parsed };
    if (screen === "alternate" && this.#missedBytes > 0) yield notice;
    if (screen !== null) yield { type: "screen", screen };
    if (screen !== "alternate" && this.#missedBytes > 0) yield notice;
  }
}
