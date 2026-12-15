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
  const strikes = new Map<string, number>();
  const dropped = new Set<string>();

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
      grammars: grammars.map(({ scopeName, path, text }) => ({ scopeName, path, text })),
    });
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
    const count = (strikes.get(one.scopeName) ?? 0) + 1;
    strikes.set(one.scopeName, count);
    const out = count >= TIMEOUT_STRIKES;
    if (out) dropped.add(one.scopeName);
    // The runaway pattern is still running: the worker is ended, never left to spin, and a fresh
    // one takes the jobs that were waiting behind it.
    const waiting = queue.splice(0);
    stop();
    if (out) options.onStruckOut?.(one.scopeName, one.text.length);
    if (grammars.length) start();
    for (const job of waiting) {
      if (dropped.has(job.scopeName)) answer(job, null);
      else queue.push(job);
    }
    pump();
  };

  /** A worker that never said it started: nothing ran, so no grammar is blamed. */
  const unresponsive = () => {
    const waiting = queue.splice(0);
    stop();
    options.onUnresponsive?.();
    if (grammars.length) start();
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
    /** Replaces the grammars the worker holds; the worker is restarted with them. */
    setGrammars(list: readonly GrammarDefinition[]) {
      grammars = list;
      stop();
      if (list.length) start();
    },
    /** Whether this grammar has struck out and is not used again. */
    isDropped: (scopeName: string) => dropped.has(scopeName),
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
      if (!worker || dropped.has(scopeName) || token?.isCancellationRequested)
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
    strikesOf: (scopeName: string) => strikes.get(scopeName) ?? 0,
    /** Whether a job is at the worker and being timed as execution rather than delivery. */
    running: () => (inFlight && startedInFlight ? inFlight.scopeName : null),
    dispose: stop,
  };
}

export type GrammarWorker = ReturnType<typeof createGrammarWorker>;
