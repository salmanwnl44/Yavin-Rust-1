/**
 * The grammar worker's side of the window (EXT-25, FEXT-5.1): one worker for the window, given
 * every enabled grammar, tokenizing documents off the window's thread.
 *
 * A grammar's patterns are third-party regular expressions, so a runaway one is a matter of when,
 * not whether. What this holds is the accounting that makes ending the worker fair:
 *
 * - **One job at the worker at a time.** The worker answers `started` before it does any work, so
 *   the window knows which grammar is running and can time *that* grammar rather than whichever
 *   caller happened to be waiting. A job still in the window's own queue has not been sent, so a
 *   newer job for the same document can take its place instead of both being run.
 * - **Two clocks, not one.** `QUEUE_TIMEOUT_MS` is a liveness check on a worker that never
 *   answers at all; `TOKENIZE_TIMEOUT_MS` starts at `started` and measures execution, which is
 *   what a per-document budget is sized against.
 * - **Strikes, not one strike.** A grammar is dropped after `TIMEOUT_STRIKES` timeouts, so one
 *   enormous file does not cost a language its colours for the rest of the window.
 *
 * Nothing here is Monaco's: `declarativeMonaco.ts` holds the editor side, and the worker is made
 * through `spawn` so tests can give their own.
 */
import type { GrammarDefinition } from "./declarative.ts";

/** How long a document's tokens may take, measured from the worker saying it started. */
export const TOKENIZE_TIMEOUT_MS = 4_000;
/**
 * How long a job may wait for the worker to say it started: the last-resort check on a worker
 * that is not running at all. Generous, because the window is not waiting on anything but a
 * `postMessage` being delivered, and a slow machine starting a worker is not a wedged one.
 */
export const QUEUE_TIMEOUT_MS = 30_000;
/** How many execution timeouts a grammar is given before it is dropped for the window. */
export const TIMEOUT_STRIKES = 3;
/**
 * How long a strike counts against a grammar (FEXT-5.2). "For the rest of the window" was too
 * long: a grammar that timed out on three enormous files at nine in the morning was still
 * colourless at six, on files it would have tokenized in a millisecond. Strikes older than this
 * are forgotten, so a grammar dropped by a bad afternoon gets its chances back.
 */
export const STRIKE_FORGIVEN_MS = 10 * 60_000;

/** The tokens of one document: per line, triples of start, length and token type. */
export interface GrammarTokens {
  lines: number[][];
}

/** What this needs of a worker -- `Worker`'s own shape, so tests can give a plain object. */
export interface GrammarWorkerPort {
  postMessage(message: unknown): void;
  terminate(): void;
  onmessage: ((event: { data: unknown }) => void) | null;
}

/** What this needs of a cancellation token -- Monaco's own shape, without importing Monaco. */
export interface GrammarCancellation {
  isCancellationRequested: boolean;
  onCancellationRequested(listener: () => void): { dispose(): void };
}

export interface GrammarWorkerOptions {
  /** Makes a worker. Called again after one is ended for taking too long. */
  spawn: () => GrammarWorkerPort;
  /** What the worker said about the grammars it was given (bad patterns, missing includes). */
  onProblems?: (problems: readonly string[]) => void;
  /** A grammar has timed out `TIMEOUT_STRIKES` times and is not used again. */
  onStruckOut?: (scopeName: string, documentLength: number) => void;
  /** A worker that never said it started was ended; no grammar is blamed for it. */
  onUnresponsive?: () => void;
  /** The clock, for the strike window. Tests give their own. */
  now?: () => number;
}

type Job = {
  id: number;
  scopeName: string;
  /** Which document this is for: a newer job for the same one supersedes it. */
  modelKey: string;
  text: string;
  resolve(value: GrammarTokens | null): void;
  /** Its answer is no longer wanted: superseded, or the editor cancelled it. */
  discard: boolean;
  /** Stops listening for cancellation. */
  off?: () => void;
};

export function createGrammarWorker(options: GrammarWorkerOptions) {
  let worker: GrammarWorkerPort | null = null;
  let grammars: readonly GrammarDefinition[] = [];
  let next = 1;
  /** Asked for and not yet sent, oldest first. */
  const queue: Job[] = [];
  /** At the worker now, if anything is. */
  let inFlight: Job | null = null;
  /** Whichever clock is running on `inFlight`: waiting to start, or running. */
  let clock: ReturnType<typeof setTimeout> | null = null;
  /** Whether `inFlight` has said it started (and so is being timed as execution). */
  let startedInFlight = false;
  const now = options.now ?? (() => Date.now());
  /**
   * When each grammar timed out, newest last. Dropped is *derived* from this (a grammar with
   * `TIMEOUT_STRIKES` strikes still inside the window), so forgiveness needs no separate
   * bookkeeping that could disagree with the count (FEXT-5.2).
   */
  const strikes = new Map<string, number[]>();
  /** Which installed copy of each grammar the strikes are against (FEXT-5.2). */
  const copies = new Map<string, string>();

  /** This grammar's strikes, those outside the window dropped. */
  const strikesOf = (scopeName: string) => {
    const times = strikes.get(scopeName);
    if (!times) return 0;
    const since = now() - STRIKE_FORGIVEN_MS;
    const live = times.filter((at) => at > since);
    if (live.length !== times.length) {
      if (live.length) strikes.set(scopeName, live);
      else strikes.delete(scopeName);
    }
    return live.length;
  };
  const isDropped = (scopeName: string) => strikesOf(scopeName) >= TIMEOUT_STRIKES;
  /** The grammars the worker should be given: every one that has not struck out. */
  const live = () => grammars.filter((one) => !isDropped(one.scopeName));

  const answer = (job: Job, value: GrammarTokens | null) => {
    job.off?.();
    job.resolve(value);
  };

  const message = (event: { data: unknown }) => {
    const said = event.data as {
      type?: string;
      id?: number;
      lines?: number[][];
      error?: string;
    } & {
      problems?: string[];
    };
    if (said.type === "problems") return options.onProblems?.(said.problems ?? []);
    const one = inFlight;
    // Anything about a job that is no longer the one at the worker is about a job already
    // answered -- by a timeout, or by the worker that was ended for it.
    if (!one || said.id !== one.id) return;
    if (said.type === "started") {
      // The queue clock did its job; from here the grammar is being timed, not the delivery.
      startedInFlight = true;
      if (clock) clearTimeout(clock);
      clock = setTimeout(() => timedOut(one), TOKENIZE_TIMEOUT_MS);
      return;
    }
    if (said.type !== "tokens") return;
    if (clock) clearTimeout(clock);
    clock = null;
    inFlight = null;
    startedInFlight = false;
    answer(one, one.discard || said.error || !said.lines ? null : { lines: said.lines });
    pump();
  };

  const start = () => {
    worker = options.spawn();
    worker.onmessage = message;
    worker.postMessage({
      type: "grammars",
      grammars: live().map(({ scopeName, path, text }) => ({ scopeName, path, text })),
    });
  };

  /** Whether this has been disposed: nothing starts a worker again after that. */
  let disposed = false;

  /** Starts a worker if there is any grammar left to give one. */
  const restart = () => {
    if (!disposed && live().length) start();
  };

  const stop = () => {
    worker?.terminate();
    worker = null;
    if (clock) clearTimeout(clock);
    clock = null;
    startedInFlight = false;
    const ending = inFlight;
    inFlight = null;
    if (ending) answer(ending, null);
    for (const job of queue.splice(0)) answer(job, null);
  };

  /** A job the worker said it started and then did not answer: its grammar's own fault. */
  const timedOut = (one: Job) => {
    strikes.set(one.scopeName, [...(strikes.get(one.scopeName) ?? []), now()]);
    const out = isDropped(one.scopeName);
    // The runaway pattern is still running: the worker is ended, never left to spin, and a fresh
    // one takes the jobs that were waiting behind it.
    const waiting = queue.splice(0);
    stop();
    if (out) options.onStruckOut?.(one.scopeName, one.text.length);
    restart();
    for (const job of waiting) {
      if (isDropped(job.scopeName)) answer(job, null);
      else queue.push(job);
    }
    pump();
  };

  /** A worker that never said it started: nothing ran, so no grammar is blamed. */
  const unresponsive = () => {
    const waiting = queue.splice(0);
    stop();
    options.onUnresponsive?.();
    restart();
    queue.push(...waiting);
    pump();
  };

  const pump = () => {
    if (!worker || inFlight || !queue.length) return;
    const one = queue.shift()!;
    if (one.discard) {
      answer(one, null);
      return pump();
    }
    inFlight = one;
    startedInFlight = false;
    clock = setTimeout(() => unresponsive(), QUEUE_TIMEOUT_MS);
    worker.postMessage({ type: "tokenize", id: one.id, scopeName: one.scopeName, text: one.text });
  };

  return {
    /**
     * Replaces the grammars the worker holds; the worker is restarted with them.
     *
     * A grammar's strikes are against the installed copy that earned them (FEXT-5.2), so they
     * are cleared when its copy changes -- an update, a reinstall, a rollback -- and when it is
     * not in this list at all, which is how an extension being disabled and enabled again, or
     * uninstalled and installed again, gives its grammar a clean start. There is no need to
     * tell those cases apart: a grammar that is not here now has nothing to answer for.
     */
    setGrammars(list: readonly GrammarDefinition[]) {
      const given = new Map(list.map((one) => [one.scopeName, one.copy]));
      for (const scopeName of [...copies.keys()])
        if (given.get(scopeName) !== copies.get(scopeName)) {
          strikes.delete(scopeName);
          copies.delete(scopeName);
        }
      for (const [scopeName, copy] of given) copies.set(scopeName, copy);
      grammars = list;
      stop();
      restart();
    },
    /**
     * Gives this grammar its chances back and sends it to a worker again: the "Retry
     * highlighting" action (FEXT-5.2). Harmless on a grammar that has not struck out.
     */
    retry(scopeName: string) {
      strikes.delete(scopeName);
      // Restarted rather than merely un-dropped: a worker started while the grammar was out was
      // never given it, so nothing would tokenize with it.
      stop();
      restart();
    },
    /** Whether this grammar has struck out and is not used again (for now). */
    isDropped,
    /**
     * The tokens of one document, or null if there are none to be had -- no worker, a grammar
     * that struck out, a job superseded by a newer one for the same document, a cancelled
     * request, or a failure the worker reported.
     */
    tokenize(
      scopeName: string,
      modelKey: string,
      text: string,
      token?: GrammarCancellation,
    ): Promise<GrammarTokens | null> {
      // A strike expiring does not by itself start a worker -- nothing is listening for the
      // clock -- so the moment a grammar is wanted again is where forgiveness takes effect
      // (FEXT-5.2). Without this, a window whose only grammar struck out would stay colourless
      // however long it waited, because the worker it needs was ended with the last grammar.
      if (!worker) restart();
      if (!worker || isDropped(scopeName) || token?.isCancellationRequested)
        return Promise.resolve(null);
      const id = next++;
      return new Promise<GrammarTokens | null>((resolve) => {
        const job: Job = { id, scopeName, modelKey, text, resolve, discard: false };
        // A newer request for the same document replaces an older one that has not been sent:
        // the editor asked again because what it had is out of date, so running both is work
        // for an answer nobody wants.
        const stale = queue.findIndex((other) => other.modelKey === modelKey);
        if (stale >= 0) answer(queue.splice(stale, 1)[0]!, null);
        // One already at the worker is left to finish -- it cannot be unsent -- but its answer
        // is dropped rather than returned as this document's tokens.
        if (inFlight?.modelKey === modelKey) inFlight.discard = true;
        if (token) {
          const subscription = token.onCancellationRequested(() => {
            const at = queue.indexOf(job);
            if (at >= 0) {
              queue.splice(at, 1);
              answer(job, null);
              return;
            }
            // Running: it finishes (the grammar is still being timed), and its tokens go.
            job.discard = true;
            if (inFlight === job) answer(job, null);
          });
          job.off = () => subscription.dispose();
        }
        queue.push(job);
        pump();
      });
    },
    /** For the tests and the view: how many timeouts this grammar has to its name. */
    strikesOf,
    /** Whether a job is at the worker and being timed as execution rather than delivery. */
    running: () => (inFlight && startedInFlight ? inFlight.scopeName : null),
    dispose() {
      disposed = true;
      stop();
    },
  };
}

export type GrammarWorker = ReturnType<typeof createGrammarWorker>;
