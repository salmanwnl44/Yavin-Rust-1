/**
 * The workspace's terminals (TERMINAL-03): the one owner of a workspace's terminal sessions.
 *
 * ```text
 * WorkspaceManager ── WorkspaceId ──> TerminalService (one per WorkspaceId, per window)
 *                                       ├─ Map<TerminalId, session record>   (state, metadata)
 *                                       │    └─ its lifecycle subscription   (state only)
 *                                       └─ attachments (views)             (output, replay, ACKs)
 *                                            └─ native session (T01) + output stream (T02)
 * ```
 *
 * - **Sessions belong to exactly one workspace.** A service holds only its own; an id from
 *   another workspace is refused (`InvalidWorkspace`), never looked up by id alone.
 * - **State and output are separate.** The service keeps each session's state through its own
 *   lifecycle subscription -- `Running`, `Exiting`, the end -- whether or not any view is
 *   attached, and tells listeners when state changes, never per byte. Output goes to each
 *   attached view on that view's own channel (T02), replayed first when it attaches, and is
 *   acknowledged by the view once its terminal has parsed it.
 * - **A view is not the session.** Detaching a view (unmounting it, switching workspace)
 *   leaves the shell running; attaching again replays its recent output, then continues live.
 *   A session ends only when it is closed or killed, or when its workspace's terminals are
 *   disposed (the window's lifetime, see `TerminalServices`).
 * - **Every message is validated** before it changes anything: the session must be this
 *   service's, the generation current, the sequence in order, the step one the state machine
 *   allows (`applyEvent` of the contract). Anything else is dropped.
 *
 * - **Shell integration is read here, once** (TERMINAL-05A). The `shell` messages of the
 *   lifecycle subscription -- the native side found them in the output -- become each session's
 *   `shell` state (`terminalShell.ts`): its folder, its command boundaries. Views never parse
 *   them; a view that attaches later reads the state, and old signals are never replayed. A
 *   restart starts the state again.
 *
 * This module knows nothing of React or Tauri: the native side is passed in (`TerminalNative`),
 * and React reads the service through `useSyncExternalStore`.
 */
import {
  closeLeftoverShells,
  createSubscriptionId,
  createTerminalId,
  describeExit,
  nextGeneration,
  openRequestFor,
  usableSize,
} from "./terminal.ts";
import {
  TerminalError,
  applyEvent as applyProtocol,
  asTerminalError,
  chunkInput,
  openStream,
  parseTerminalMessage,
  type Generation,
  type StreamRejection,
  type SubscriptionId,
  type TerminalAckRequest,
  type TerminalCloseRequest,
  type TerminalDimensions,
  type TerminalId,
  type TerminalKillRequest,
  type TerminalOpenRequest,
  type TerminalOutputChunk,
  type TerminalProfile,
  type TerminalResizeRequest,
  type TerminalState,
  type TerminalStream,
  type TerminalSubscribeRequest,
  type TerminalUnsubscribeRequest,
  type TerminalWriteRequest,
  type WorkspaceId,
} from "./terminalProtocol.ts";
import {
  initialShellState,
  reduceShell,
  type ShellIntegrationHint,
  type TerminalShellState,
} from "./terminalShell.ts";

/** The native side, as the service needs it. The application passes its `native` calls. */
export interface TerminalNative {
  open(args: {
    request: TerminalOpenRequest;
    subscriptionId: SubscriptionId;
    events: unknown;
  }): Promise<unknown>;
  subscribe(args: { request: TerminalSubscribeRequest; events: unknown }): Promise<unknown>;
  unsubscribe(request: TerminalUnsubscribeRequest): Promise<unknown>;
  ack(request: TerminalAckRequest): Promise<unknown>;
  write(request: TerminalWriteRequest): Promise<unknown>;
  resize(request: TerminalResizeRequest): Promise<unknown>;
  close(request: TerminalCloseRequest): Promise<unknown>;
  kill(request: TerminalKillRequest): Promise<unknown>;
  closeAll(): Promise<unknown>;
  /** A channel delivering one subscription's messages to `receive` (a Tauri `Channel`). */
  channel(receive: (message: unknown) => void): unknown;
}

/** What a terminal is started as. */
export interface TerminalSpec {
  /** Shown on its tab. */
  title: string;
  /**
   * How it starts: a profile already resolved and validated by the workspace's profiles
   * (`terminalProfiles.ts`); `null` for the native default shell. The service keeps an
   * immutable copy, which a restart launches again.
   */
  profile: TerminalProfile | null;
  /** Where it starts, overriding the profile's folder ("Open in Integrated Terminal"). */
  cwd?: string;
  dimensions?: TerminalDimensions;
  /** What its shell is expected to report (TERMINAL-05A); unsupported when not said. */
  integration?: ShellIntegrationHint;
  /**
   * Whether its shell's own exit takes what it started with it (TERM-6.2); off when not said.
   *
   * Read once, at open, and kept on the session: it ends the way it was started, so changing the
   * setting does not change how terminals already running will end.
   */
  killProcessTreeOnClose?: boolean;
}

/** One session as the service shows it: immutable, replaced whenever its state changes. */
export interface TerminalSessionView {
  readonly sessionId: TerminalId;
  readonly workspaceId: WorkspaceId;
  readonly generation: Generation;
  readonly state: TerminalState;
  readonly title: string;
  /** The profile it was started with (immutable); `null` for the native default shell. */
  readonly profile: Readonly<TerminalProfile> | null;
  readonly profileId: string | null;
  readonly profileName: string | null;
  /** Where it was started (a restart starts there again); see `shell` for where it is now. */
  readonly cwd: string | null;
  /** What the shell reported about itself this generation (TERMINAL-05A). */
  readonly shell: TerminalShellState;
  readonly pid: number | null;
  readonly dimensions: TerminalDimensions;
  /** Set when it exited. */
  readonly exitCode: number | null;
  /** Set when it failed: why, fit to show. */
  readonly error: string | null;
  readonly createdAt: number;
  /** How many views are attached. */
  readonly attached: number;
}

export interface TerminalServiceSnapshot {
  readonly workspaceId: WorkspaceId;
  readonly disposed: boolean;
  /** In the order they were opened. */
  readonly sessions: readonly TerminalSessionView[];
}

/** What a view does with the output of the session it attached to. */
export interface TerminalViewHandlers {
  /**
   * The next output -- replayed first, then live -- in order. Call `accepted` once the
   * terminal has parsed the bytes: that is the acknowledgement that lets more be sent.
   */
  output(chunk: TerminalOutputChunk, accepted: () => void): void;
  /**
   * The generation's end, after all of its output: a sentence to show. `failed` for an error
   * (or for this view being detached), not for an exit.
   */
  ended(message: string, failed: boolean): void;
  /**
   * The stream detached this view and the service is subscribing again (TERM-1). The replay
   * that follows redraws the screen from the terminal's recent output, so the view clears
   * itself here; `attempt` counts from 1.
   */
  reattaching?(attempt: number): void;
}

export interface TerminalAttachment {
  readonly subscriptionId: SubscriptionId;
  /** Stops this view's delivery; the session goes on. Idempotent. */
  detach(): void;
}

export interface TerminalService {
  readonly workspaceId: WorkspaceId;
  getSnapshot(): TerminalServiceSnapshot;
  /** State changes only -- never output. Returns the unsubscribe. */
  subscribe(listener: () => void): () => void;
  get(id: TerminalId): TerminalSessionView | undefined;
  list(): readonly TerminalSessionView[];
  /** Creates a session and starts it; answers its id at once (it is `Spawning`). */
  open(spec: TerminalSpec): TerminalId;
  /** Attaches a view: replay, then live output, on its own channel. */
  attach(id: TerminalId, handlers: TerminalViewHandlers): TerminalAttachment;
  write(id: TerminalId, data: string): Promise<void>;
  resize(id: TerminalId, dimensions: TerminalDimensions): Promise<void>;
  rename(id: TerminalId, title: string): void;
  /** Starts the session again as a new generation; its views attach to that one. */
  restart(id: TerminalId, dimensions?: TerminalDimensions): void;
  /** Ends a session gently and forgets it. */
  close(id: TerminalId): Promise<void>;
  /** Ends a session and everything it started, now, and forgets it. */
  kill(id: TerminalId): Promise<void>;
  /**
   * Applies one message from a session's lifecycle subscription. `false` when it was dropped:
   * not this workspace's, a stale generation, out of order, or not a step the state machine
   * allows. Exposed so the validation can be tested directly.
   */
  applyEvent(message: unknown): boolean;
  /** Ends every session and refuses everything from now on. */
  dispose(): Promise<void>;
}

const DEFAULT_DIMENSIONS: TerminalDimensions = { cols: 80, rows: 24 };

/**
 * How long a detached view waits before subscribing again, attempt by attempt (TERM-1). Three
 * tries: a view that cannot hold a subscription is a broken view, and asking for ever would
 * keep its terminal's reader waiting on it.
 */
export const REATTACH_DELAYS = [250, 1000, 5000] as const;

/**
 * A message the protocol would not let through. Dropped silently before TERM-1, which left a
 * stream problem -- a gap, a duplicate, a step the state machine does not allow -- with no
 * trace at all. Not shown to the user: there is nothing for them to do about it.
 */
const rejected = (session: TerminalId, kind: string, reason: StreamRejection) => {
  console.warn(`[terminal ${session}] ${kind} message rejected: ${reason}`);
};

interface Attachment {
  /** Its current subscription: a re-attach takes a fresh one (TERM-1). */
  subscriptionId: SubscriptionId;
  readonly generation: Generation;
  readonly handlers: TerminalViewHandlers;
  stream: TerminalStream;
  subscribed: boolean;
  detached: boolean;
  ended: boolean;
  /** Re-attaches already used, so a view that cannot hold a subscription stops asking. */
  attempts: number;
  /** The next re-attach, while it is waiting. */
  retry: ReturnType<typeof setTimeout> | null;
}

/**
 * One `write` call's pieces, delivered as a unit (TERM-4.2).
 *
 * A unit is what the caller sees one outcome for. A paste is one unit however many pieces
 * `chunkInput` cut it into, because "half your paste arrived" is not an outcome anyone can act
 * on: the shell has already run what it was given and cannot be told to forget it.
 */
interface InputUnit {
  readonly pieces: readonly string[];
  /** The next piece of this unit to deliver. */
  index: number;
  /** The generation this unit was written for; it belongs to no other. */
  readonly generation: Generation;
  /** How long this unit has actually spent waiting on a full queue, in total. */
  waited: number;
  /**
   * Answers the `write` that created it.
   *
   * Two places end a unit: the drain loop, and a `launch` dropping what was queued for the shell
   * it is replacing -- and both can reach the same unit, because `launch` can empty the queue
   * while the loop is awaiting a native answer for the one at its head. The first answer is the
   * one the caller sees: this is a promise's `resolve`/`reject`, which ignores every later call.
   * No flag guards it, because a flag no test can distinguish from the promise's own behaviour
   * is a flag that only looks like protection.
   */
  readonly settle: (problem: TerminalError | null) => void;
}

/**
 * How long to wait before offering a refused piece again, and how long to keep trying.
 *
 * Short at first because a queue is usually full for as long as a shell takes to read one
 * buffer, then longer so a shell that has genuinely stopped is not hammered. The total bound is
 * the existing feel of the "not reading its input" message rather than a new setting: before
 * this, the first refusal failed the write immediately with that message, so 30 s is the
 * longest a user can now wait to be told the same thing.
 */
const INPUT_RETRY_DELAYS: readonly number[] = [5, 10, 25, 50, 100, 200, 400];
const INPUT_RETRY_BUDGET = 30_000;

/** Bracketed paste: what a terminal program sees around text that was pasted, not typed. */
const PASTE_START = "\u001b[200~";
const PASTE_END = "\u001b[201~";

interface SessionRecord {
  view: TerminalSessionView;
  /** The lifecycle subscription's view of the current generation. */
  lifecycle: TerminalStream;
  /** The current generation has a native session (its open succeeded). */
  spawned: boolean;
  /** The current generation's open, while it is in flight. */
  opening: Promise<void> | null;
  closed: boolean;
  attachments: Set<Attachment>;
  /** What its shell is expected to report: each generation's shell state starts from it. */
  integration: ShellIntegrationHint | undefined;
  /** TERM-6.2, as it was when this generation opened. */
  killProcessTreeOnClose: boolean;
  /**
   * The next input piece's sequence for the current generation (TERM-4.1).
   *
   * The native side accepts piece `n` only once it has accepted `n - 1`, so this counts what
   * has been accepted rather than what has been sent: a refused piece does not advance it, and
   * the caller is free to send that same piece again.
   *
   * Reset when a generation starts, because the count is per generation natively too -- a piece
   * left over from the shell before must not block the new shell's first keystroke.
   */
  nextSequence: number;
  /**
   * Input waiting to reach the shell, in the order it was written (TERM-4.2).
   *
   * One queue per session rather than a promise chain, so a generation that goes away can drop
   * what was meant for it: the pieces of a unit belong to one shell, and handing the rest of a
   * paste to the shell that replaced it would run half a command the user never typed there.
   */
  input: InputUnit[];
  /** Whether a drain loop is running for this session. */
  draining: boolean;
}

export function createTerminalService(
  workspaceId: WorkspaceId,
  native: TerminalNative,
  options: {
    /** Whether `id` is a session of another workspace (for an exact error). */
    isForeign?: (id: TerminalId) => boolean;
    /** The re-attach backoff (TERM-1), for tests that cannot wait seconds. */
    reattachDelays?: readonly number[];
    /** The full-queue retry backoff (TERM-4.2), for tests that cannot wait seconds. */
    inputRetryDelays?: readonly number[];
    /** How long a unit may spend waiting on a full queue before it fails (TERM-4.2). */
    inputRetryBudget?: number;
  } = {},
): TerminalService {
  const sessions = new Map<TerminalId, SessionRecord>();
  const listeners = new Set<() => void>();
  let disposed = false;
  let snapshot: TerminalServiceSnapshot = Object.freeze({
    workspaceId,
    disposed,
    sessions: Object.freeze([]),
  });

  const changed = () => {
    snapshot = Object.freeze({
      workspaceId,
      disposed,
      sessions: Object.freeze([...sessions.values()].map((record) => record.view)),
    });
    for (const listener of [...listeners]) {
      try {
        listener();
      } catch {
        /* One listener's failure is not the service's. */
      }
    }
  };

  const update = (record: SessionRecord, patch: Partial<TerminalSessionView>) => {
    record.view = Object.freeze({ ...record.view, ...patch });
    if (sessions.get(record.view.sessionId) === record) changed();
  };

  const recordOf = (id: TerminalId): SessionRecord => {
    if (disposed)
      throw new TerminalError("InvalidWorkspace", "This workspace's terminals have been closed.");
    const record = sessions.get(id);
    if (record) return record;
    if (options.isForeign?.(id))
      throw new TerminalError("InvalidWorkspace", "That terminal belongs to another workspace.");
    throw new TerminalError("InvalidSession", "There is no such terminal.");
  };

  /** The sentence for how a session's current generation ended, from its record. */
  const endOf = (view: TerminalSessionView): [string, boolean] =>
    view.state === "Failed"
      ? [view.error ?? "The terminal failed.", true]
      : [describeExit(view.exitCode), false];

  const report = (attachment: Attachment, message: string, failed: boolean) => {
    if (attachment.ended || attachment.detached) return;
    attachment.ended = true;
    try {
      attachment.handlers.ended(message, failed);
    } catch {
      /* A view's failure is not the stream's. */
    }
  };

  const unsubscribe = (attachment: Attachment) => {
    attachment.detached = true;
    if (attachment.retry !== null) clearTimeout(attachment.retry);
    attachment.retry = null;
    if (attachment.subscribed)
      void native.unsubscribe({ subscriptionId: attachment.subscriptionId }).catch(() => undefined);
  };

  /** One view's channel: validated against its own stream, then handed to the view. */
  const receive = (
    record: SessionRecord,
    attachment: Attachment,
    message: unknown,
    subscription: SubscriptionId,
  ) => {
    // Not from the subscription this view holds now: a superseded one's last words.
    if (attachment.detached || disposed || attachment.subscriptionId !== subscription) return;
    const event = parseTerminalMessage(message);
    if (
      !event ||
      event.sessionId !== record.view.sessionId ||
      event.generation !== attachment.generation
    )
      return;
    const verdict = applyProtocol(attachment.stream, event);
    if (!verdict.accepted) {
      // Dropped, as the protocol says, and now said out loud: a message out of order, or one
      // for a stream that has ended, left no trace at all before TERM-1. A re-attach is not
      // the answer to one -- a single stray chunk with a sequence too high would then tear
      // down a view that is working.
      rejected(record.view.sessionId, event.kind, verdict.reason);
      return;
    }
    attachment.stream = verdict.stream;
    try {
      if (event.kind === "output") {
        let acknowledged = false;
        attachment.handlers.output(event, () => {
          // An acknowledgement after detaching is stale: the subscription is gone.
          if (acknowledged || attachment.detached) return;
          acknowledged = true;
          void native
            .ack({
              subscriptionId: attachment.subscriptionId,
              sessionId: event.sessionId,
              generation: event.generation,
              seq: event.seq,
            })
            .catch(() => undefined);
        });
      } else if (event.kind === "exit") report(attachment, describeExit(event.exitCode), false);
      else if (event.kind === "detached") {
        // Its session runs on, so the view does too: subscribe again rather than leave a
        // pane that shows nothing of a live shell (TERM-1).
        if (!reattach(record, attachment)) report(attachment, event.error.message, true);
      } else if (event.kind === "error") report(attachment, event.error.message, true);
    } catch {
      /* A view's failure is not the stream's. */
    }
  };

  /** Subscribes an attachment natively, once its generation has a native session. */
  const begin = (record: SessionRecord, attachment: Attachment) => {
    if (attachment.subscribed || attachment.detached || disposed || record.closed) return;
    if (record.view.generation !== attachment.generation) return;
    if (!record.spawned) {
      // It never started: nothing to replay, only why.
      if (record.view.state === "Failed") report(attachment, ...endOf(record.view));
      return;
    }
    attachment.subscribed = true;
    const subscription = attachment.subscriptionId;
    const events = native.channel((message) => receive(record, attachment, message, subscription));
    native
      .subscribe({
        request: {
          subscriptionId: subscription,
          sessionId: record.view.sessionId,
          generation: attachment.generation,
        },
        events,
      })
      .catch(() => {
        // Gone natively (closed, or released): the record still says how it ended.
        if (record.view.state === "Exited" || record.view.state === "Failed")
          report(attachment, ...endOf(record.view));
      });
  };

  /**
   * Subscribes a detached view again, with a short backoff (TERM-1).
   *
   * The stream detaches a view that falls too far behind or stops acknowledging; its session
   * keeps running, and before this the view was left showing stale output while keystrokes
   * still reached the shell. A re-attach replays the terminal's recent output, so the view
   * clears first. `false` when there is nothing to re-attach to -- the generation ended or was
   * replaced, the session is closed -- or when the attempts are used up, and then the view is
   * told it has ended, as it was before.
   */
  const reattach = (record: SessionRecord, attachment: Attachment): boolean => {
    if (disposed || record.closed || attachment.detached || attachment.ended) return false;
    if (record.view.generation !== attachment.generation) return false;
    if (record.view.state !== "Running" && record.view.state !== "Spawning") return false;
    const delay = (options.reattachDelays ?? REATTACH_DELAYS)[attachment.attempts];
    if (delay === undefined) return false;
    attachment.attempts += 1;
    if (attachment.subscribed)
      void native.unsubscribe({ subscriptionId: attachment.subscriptionId }).catch(() => undefined);
    attachment.subscribed = false;
    // A fresh subscription and a fresh stream: the one it had is retired natively, and the
    // replay it is about to be sent starts the sequence again.
    attachment.subscriptionId = createSubscriptionId(record.view.sessionId);
    attachment.stream = openStream(record.view.sessionId, attachment.generation, {
      joined: true,
    });
    try {
      attachment.handlers.reattaching?.(attachment.attempts);
    } catch {
      /* A view's failure is not the stream's. */
    }
    if (attachment.retry !== null) clearTimeout(attachment.retry);
    attachment.retry = setTimeout(() => {
      attachment.retry = null;
      begin(record, attachment);
    }, delay);
    return true;
  };

  /**
   * Abandons what is left of a unit, leaving the shell in a state it can act on (TERM-4.2).
   *
   * If the part already delivered opened a bracketed paste, the closing marker is sent now --
   * otherwise the shell stays in paste mode and treats the user's next keystrokes as pasted
   * text, which is a terminal that has stopped responding as far as anyone can tell. Sent past
   * the queue because the queue is what failed; a marker that waited behind the piece that
   * could not be delivered would never arrive.
   */
  const closePaste = async (record: SessionRecord, unit: InputUnit) => {
    const sent = unit.pieces.slice(0, unit.index).join("");
    if (!sent.includes(PASTE_START) || sent.includes(PASTE_END)) return;
    const delays = options.inputRetryDelays ?? INPUT_RETRY_DELAYS;
    for (let attempt = 0; attempt <= delays.length; attempt += 1) {
      if (unit.generation !== record.view.generation) return;
      try {
        await native.write({
          sessionId: record.view.sessionId,
          generation: unit.generation,
          data: PASTE_END,
          sequence: record.nextSequence,
        });
        record.nextSequence += 1;
        return;
      } catch (error) {
        // A full queue is worth waiting out even here, and especially here: the marker is six
        // bytes, and the alternative is a shell left in paste mode. Anything else means the
        // shell is not taking input at all, so there is nothing further to try.
        if (asTerminalError(error).code !== "WriteQueueFull") return;
      }
      await new Promise((resume) =>
        setTimeout(resume, delays[Math.min(attempt, delays.length - 1)]!),
      );
    }
  };

  /**
   * Sends one session's queued input, one piece at a time, waiting on the native answer.
   *
   * One loop per session: `record.draining` is the lock, and a `write` that arrives while it
   * runs appends and returns. That single loop is what gives keystrokes and pastes one order.
   *
   * A full queue is waited out and the *same* piece offered again -- never skipped. A paste
   * with a hole in the middle is worse than a paste that failed, because the shell runs what it
   * was given and the user cannot see what is missing. Only when the wait runs past its budget
   * does the whole remaining unit fail, as one outcome for one paste.
   */
  const drainInput = async (record: SessionRecord) => {
    if (record.draining) return;
    record.draining = true;
    const delays = options.inputRetryDelays ?? INPUT_RETRY_DELAYS;
    const budget = options.inputRetryBudget ?? INPUT_RETRY_BUDGET;
    try {
      while (record.input.length > 0) {
        const unit = record.input[0]!;
        // The shell this unit was written for has gone: its pieces belong to no other, and the
        // rest of a paste handed to the shell that replaced it would run there instead.
        if (unit.generation !== record.view.generation) {
          record.input.shift();
          unit.settle(new TerminalError("StaleGeneration", "That terminal was started again."));
          continue;
        }
        let attempt = 0;
        let problem: TerminalError | null = null;
        while (unit.index < unit.pieces.length) {
          let refusal: TerminalError | null = null;
          try {
            await native.write({
              sessionId: record.view.sessionId,
              generation: unit.generation,
              data: unit.pieces[unit.index]!,
              sequence: record.nextSequence,
            });
          } catch (error) {
            refusal = asTerminalError(error);
          }
          // Checked after every await: a restart or a close can land between two pieces.
          if (unit.generation !== record.view.generation) {
            problem = new TerminalError("StaleGeneration", "That terminal was started again.");
            break;
          }
          if (!refusal) {
            record.nextSequence += 1;
            unit.index += 1;
            attempt = 0;
            continue;
          }
          // Anything but a full queue means this piece will not be taken however long we wait.
          if (refusal.code !== "WriteQueueFull") {
            problem = refusal;
            break;
          }
          // Checked before waiting again, and against time actually spent rather than the sum
          // of the delays asked for: a native call that took ten seconds to answer has used ten
          // seconds of the budget whatever the backoff says, and a zero delay would otherwise
          // never reach any bound at all.
          if (unit.waited >= budget) {
            problem = refusal;
            break;
          }
          const delay = delays[Math.min(attempt, delays.length - 1)]!;
          const before = Date.now();
          attempt += 1;
          await new Promise((resume) => setTimeout(resume, delay));
          unit.waited += Math.max(Date.now() - before, delay);
        }
        // By identity, not by position: a `launch` can empty the queue while this loop is
        // awaiting a native answer, so the unit in hand may no longer be at the head -- and a
        // blind `shift()` would then drop somebody else's input.
        const at = record.input.indexOf(unit);
        if (at !== -1) record.input.splice(at, 1);
        if (problem) {
          // The pieces after the one that was refused are dropped, not retried against a shell
          // that has just shown it cannot take them.
          await closePaste(record, unit);
        }
        unit.settle(problem);
      }
    } finally {
      record.draining = false;
    }
  };

  /** Starts generation after generation of one session. */
  const launch = (record: SessionRecord, dimensions: TerminalDimensions) => {
    const id = record.view.sessionId;
    const generation = nextGeneration();
    const subscriptionId = createSubscriptionId(`${id}-service`);
    record.lifecycle = openStream(id, generation, { joined: true });
    record.spawned = false;
    // A new generation counts its input from zero, as the native session does (TERM-4.1).
    record.nextSequence = 0;
    // Input queued for the shell that is being replaced belongs to it alone (TERM-4.2): the
    // rest of a paste delivered to the new shell would run half a command there instead.
    //
    // Emptied before `update` sets the new generation, so each unit is told the terminal
    // restarted rather than silently dropped -- a caller that was awaiting its paste gets an
    // answer either way, and the drain loop's own generation check (which runs after each
    // await) catches the unit it was mid-way through.
    for (const unit of record.input.splice(0))
      unit.settle(new TerminalError("StaleGeneration", "That terminal was started again."));
    // The unit the drain loop is mid-way through is among those: the loop's own answer when it
    // resumes reaches a promise that has already been settled, which ignores it.
    update(record, {
      generation,
      state: "Spawning",
      pid: null,
      exitCode: null,
      error: null,
      dimensions,
      // A new shell: nothing it reported before is true of this one. Command ids go on.
      shell: initialShellState(record.integration, record.view.shell.nextCommand),
    });
    const current = () => !disposed && !record.closed && record.view.generation === generation;
    const request = openRequestFor(
      id,
      record.view.profile,
      record.view.cwd,
      dimensions,
      generation,
      workspaceId,
      record.killProcessTreeOnClose,
    );
    const opening = closeLeftoverShells(() => native.closeAll())
      .then(() =>
        native.open({
          request,
          subscriptionId,
          events: native.channel((message) => applyEvent(message)),
        }),
      )
      .then(
        (answer) => {
          if (!current()) {
            // Started after it was closed, restarted or its workspace disposed: nobody would
            // ever end it.
            void native.kill({ sessionId: id, generation }).catch(() => undefined);
            return;
          }
          record.spawned = true;
          // Resized while it was starting: it opened at the old size, so it is told the new one.
          const wanted = record.view.dimensions;
          if (wanted.cols !== dimensions.cols || wanted.rows !== dimensions.rows)
            void native
              .resize({ sessionId: id, generation, dimensions: wanted })
              .catch(() => undefined);
          // The answer says it runs; its `Running` message may already have said so.
          if (record.lifecycle.state === "Spawning") {
            record.lifecycle = { ...record.lifecycle, state: "Running" };
            const pid = (answer as { pid?: unknown } | null)?.pid;
            update(record, {
              state: "Running",
              pid: typeof pid === "number" ? pid : null,
            });
          }
        },
        (error) => {
          if (!current()) return;
          record.lifecycle = { ...record.lifecycle, state: "Failed" };
          update(record, { state: "Failed", error: asTerminalError(error).message });
        },
      )
      .then(() => {
        if (record.opening === opening) record.opening = null;
        for (const attachment of record.attachments) begin(record, attachment);
      });
    record.opening = opening;
  };

  function applyEvent(message: unknown): boolean {
    if (disposed) return false;
    const event = parseTerminalMessage(message);
    if (!event) return false;
    const record = sessions.get(event.sessionId as TerminalId);
    // Not this workspace's (or closed): the id alone never makes a session ours.
    if (!record || record.view.workspaceId !== workspaceId) return false;
    if (event.generation !== record.view.generation) return false;
    // The service's subscription is a lifecycle one: output never belongs here.
    if (event.kind === "output" || event.kind === "detached") return false;
    const verdict = applyProtocol(record.lifecycle, event);
    if (!verdict.accepted) {
      rejected(event.sessionId as TerminalId, event.kind, verdict.reason);
      return false;
    }
    record.lifecycle = verdict.stream;
    if (event.kind === "shell") {
      const shell = reduceShell(record.view.shell, event);
      if (shell !== record.view.shell) update(record, { shell });
    } else if (event.kind === "state") {
      update(
        record,
        event.state === "Running"
          ? { state: "Running", pid: event.pid ?? null }
          : { state: "Exiting" },
      );
    } else if (event.kind === "exit") {
      update(record, { state: "Exited", exitCode: event.exitCode });
    } else {
      update(record, { state: "Failed", error: event.error.message });
    }
    return true;
  }

  /** Ends a session natively and forgets it; its views are detached. */
  const end = async (id: TerminalId, how: "close" | "kill") => {
    const record = recordOf(id);
    record.closed = true;
    sessions.delete(id);
    for (const attachment of record.attachments) unsubscribe(attachment);
    record.attachments.clear();
    changed();
    const request = { sessionId: id, generation: record.view.generation };
    // Still starting: the open's own answer ends it (see `launch`).
    if (!record.spawned) return;
    await (how === "close" ? native.close(request) : native.kill(request)).catch(() => undefined);
  };

  return {
    workspaceId,
    getSnapshot: () => snapshot,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    get: (id) => sessions.get(id)?.view,
    list: () => snapshot.sessions,

    open(spec) {
      if (disposed)
        throw new TerminalError("InvalidWorkspace", "This workspace's terminals have been closed.");
      const id = createTerminalId() as TerminalId;
      const record: SessionRecord = {
        view: Object.freeze({
          sessionId: id,
          workspaceId,
          generation: 0 as Generation,
          state: "Spawning" as TerminalState,
          title: spec.title,
          profile: spec.profile
            ? Object.freeze({
                ...spec.profile,
                args: [...spec.profile.args],
                env: spec.profile.env.map(([k, v]) => [k, v] as [string, string]),
              })
            : null,
          profileId: spec.profile?.id ?? null,
          profileName: spec.profile?.name ?? null,
          cwd: spec.cwd || null,
          shell: initialShellState(spec.integration),
          pid: null,
          dimensions: DEFAULT_DIMENSIONS,
          exitCode: null,
          error: null,
          createdAt: Date.now(),
          attached: 0,
        }),
        lifecycle: openStream(id, 0 as Generation, { joined: true }),
        spawned: false,
        opening: null,
        closed: false,
        attachments: new Set(),
        integration: spec.integration,
        killProcessTreeOnClose: spec.killProcessTreeOnClose ?? false,
        nextSequence: 0,
        input: [],
        draining: false,
      };
      sessions.set(id, record);
      const dimensions = spec.dimensions ?? DEFAULT_DIMENSIONS;
      launch(record, usableSize(dimensions.cols, dimensions.rows));
      return id;
    },

    attach(id, handlers) {
      const record = recordOf(id);
      const attachment: Attachment = {
        subscriptionId: createSubscriptionId(id),
        generation: record.view.generation,
        handlers,
        stream: openStream(id, record.view.generation, { joined: true }),
        subscribed: false,
        detached: false,
        ended: false,
        attempts: 0,
        retry: null,
      };
      record.attachments.add(attachment);
      update(record, { attached: record.attachments.size });
      // While its generation is starting, the open's own completion begins it (see `launch`).
      if (!record.opening) begin(record, attachment);
      return {
        // Its current one: a re-attach replaces it (TERM-1).
        get subscriptionId() {
          return attachment.subscriptionId;
        },
        detach() {
          if (attachment.detached) return;
          unsubscribe(attachment);
          record.attachments.delete(attachment);
          if (!record.closed) update(record, { attached: record.attachments.size });
        },
      };
    },

    async write(id, data) {
      const record = recordOf(id);
      if (record.view.state === "Spawning")
        throw new TerminalError("ProtocolError", "That terminal is still starting.");
      if (record.view.state !== "Running")
        throw new TerminalError("SessionEnded", "That terminal has ended.");
      const generation = record.view.generation;
      // Queued, not sent (TERM-4.2). The pieces used to go as one `Promise.all` fan-out, with
      // a comment claiming the native side ran them in the order they arrived -- which was
      // true, and was the problem: the order they *arrived* is the order the webview happened
      // to deliver concurrent invokes. One queue per session gives keystrokes and pastes one
      // order that does not depend on IPC delivery, and the sequence each piece carries
      // (TERM-4.1) is what lets the session refuse anything that reaches it out of that order.
      return new Promise<void>((resolve, reject) => {
        record.input.push({
          pieces: chunkInput(data),
          index: 0,
          generation,
          waited: 0,
          settle: (problem) => (problem ? reject(problem) : resolve()),
        });
        void drainInput(record);
      });
    },

    async resize(id, dimensions) {
      const record = recordOf(id);
      const size = usableSize(dimensions.cols, dimensions.rows);
      // The recorded size is what deduplicates: a fit to the size already recorded does nothing.
      if (size.cols === record.view.dimensions.cols && size.rows === record.view.dimensions.rows)
        return;
      // Nothing running to resize, so there is no native call that could fail: the size is the
      // view's and is recorded as it is.
      if (record.view.state !== "Running") {
        update(record, { dimensions: size });
        return;
      }
      await native
        .resize({ sessionId: id, generation: record.view.generation, dimensions: size })
        .catch((error) => {
          throw asTerminalError(error);
        });
      // Recorded only now (TERM-7.2). Recording it first meant a native resize that failed was
      // never retried: the record already claimed the new size, so the next fit to that same
      // size -- the one the view keeps asking for -- was deduplicated away, and the shell went
      // on wrapping its output at the old width for as long as the terminal lived.
      update(record, { dimensions: size });
    },

    rename(id, title) {
      const record = recordOf(id);
      if (title.trim()) update(record, { title: title.trim() });
    },

    restart(id, dimensions) {
      const record = recordOf(id);
      // The views of the generation being replaced are let go; they attach to the new one.
      for (const attachment of record.attachments) unsubscribe(attachment);
      record.attachments.clear();
      const size = dimensions ?? record.view.dimensions;
      launch(record, usableSize(size.cols, size.rows));
      update(record, { attached: 0 });
    },

    close: (id) => end(id, "close"),
    kill: (id) => end(id, "kill"),
    applyEvent,

    async dispose() {
      if (disposed) return;
      const all = [...sessions.values()];
      disposed = true;
      sessions.clear();
      for (const record of all) {
        record.closed = true;
        for (const attachment of record.attachments) unsubscribe(attachment);
        record.attachments.clear();
      }
      changed();
      listeners.clear();
      await Promise.allSettled(
        all
          .filter((record) => record.spawned)
          .map((record) =>
            native.kill({ sessionId: record.view.sessionId, generation: record.view.generation }),
          ),
      );
    },
  };
}

/**
 * The window's terminal services: one per WorkspaceId, kept across switches.
 *
 * Switching workspace disposes the workspace's *context* but not its terminals: its views
 * detach, its shells go on, and opening the workspace again finds them here. They end when the
 * window does (reload or exit, natively) or when `dispose` is called for the workspace.
 */
export interface TerminalServices {
  forWorkspace(id: WorkspaceId): TerminalService;
  dispose(id: WorkspaceId): Promise<void>;
  disposeAll(): Promise<void>;
  workspaces(): WorkspaceId[];
}

export function createTerminalServices(native: TerminalNative): TerminalServices {
  const services = new Map<WorkspaceId, TerminalService>();
  return {
    forWorkspace(id) {
      let service = services.get(id);
      if (!service) {
        const own = createTerminalService(id, native, {
          isForeign: (terminal) =>
            [...services.values()].some((other) => other !== own && !!other.get(terminal)),
        });
        service = own;
        services.set(id, own);
      }
      return service;
    },
    async dispose(id) {
      const service = services.get(id);
      if (!service) return;
      services.delete(id);
      await service.dispose();
    },
    async disposeAll() {
      const all = [...services.values()];
      services.clear();
      await Promise.allSettled(all.map((service) => service.dispose()));
    },
    workspaces: () => [...services.keys()],
  };
}
