import { useSyncExternalStore } from "react";

/**
 * "Something happened that Git should be asked about again."
 *
 * Saving a file, refreshing the tree, a watcher event, the window regaining focus: each means
 * the repository may have moved under us, and each is raised from a different corner of the
 * application. This is a subscription rather than state on the root component because that is
 * what it was before -- and a counter held at the root re-rendered the entire window every
 * time anything bumped it, including the file saves that happen while typing.
 *
 * Only what actually asks Git anything subscribes. Everything else is unaffected by a bump.
 *
 * ## Bumps are coalesced (TERM-5.2)
 *
 * There are thirteen call sites, and the busiest of them arrive in bursts: a shell's
 * command-end path fires one per finished command, and saving while typing fires one per save.
 * Every bump used to advance the counter and walk every listener, and each listener's answer to
 * a bump is to ask Git something -- so a burst of twenty bumps became twenty refreshes of the
 * same unchanged repository.
 *
 * A bump now notifies at most twice per burst: once immediately, and once more on a trailing
 * `COALESCE_MS` timer if anything else arrived meanwhile. The counter advances once per
 * *notification*, not once per bump.
 *
 * **Both edges, not just the trailing one.** The issue (TERM-5.2) called for trailing only, on
 * the grounds that every caller means "ask Git again now that this has settled" -- a leading
 * edge asks at the start of a burst and misses what the rest of it does. That is right about a
 * *burst*, and wrong about the common case, which is a single bump with nothing following it: a
 * save, a watcher event, a focus. Trailing-only delays every one of those by 300 ms, and two UI
 * tests caught the consequence -- a bump that used to land while the first refresh was still in
 * flight (where `RepoStore` coalesces it for free) now lands after it finished and becomes a
 * second refresh. So an isolated bump cost *more* under trailing-only, not less.
 *
 * Leading plus trailing keeps the immediate answer for the isolated case and still collapses a
 * flood of a thousand into two refreshes rather than a thousand. The trailing edge is what
 * answers the issue's point: whatever the rest of the burst did is picked up by it.
 *
 * The counter advancing per notification rather than per bump matters for the consumers that
 * use it as a cache token (the editor's blame cache): a token that moved without a notification
 * would be a cache invalidated with nothing to invalidate it for.
 */
let revision = 0;
const listeners = new Set<() => void>();

/**
 * How long after a notification further bumps are collected before the next one.
 *
 * Below the point where a refresh feels late, and above the burst a single command-end flood
 * produces.
 */
export const COALESCE_MS = 300;

/** The open window after a notification: further bumps are collected rather than sent. */
let pending: ReturnType<typeof setTimeout> | null = null;
/** A bump arrived during that window, so the trailing notification has something to deliver. */
let collected = false;

/**
 * Advances the counter and notifies, if anything asked for it since the last flush.
 *
 * Idempotent when nothing is pending, so a caller that flushes "just in case" costs nothing and
 * -- more importantly -- does not advance the revision for a consumer using it as a token.
 */
/** Advances the counter and tells every subscriber. */
function notify(): void {
  revision += 1;
  // Iterated live, as it always was: a listener that unsubscribes mid-notification is skipped,
  // which is what `Set` iteration already does and what the consumers were written against.
  for (const listener of listeners) listener();
}

function openWindow(): void {
  pending = setTimeout(closeWindow, COALESCE_MS);
}

/**
 * Notifies, with a fresh window already open around it.
 *
 * The window opens *before* the notification, not after, so a listener that bumps from inside
 * one -- a consumer whose refresh itself touches the repository -- is collected for the next
 * window rather than re-entering this notification. (It did re-enter, briefly: `bump` saw
 * `pending` still null and took the leading edge again, which also leaked the outer timer.)
 */
function send(): void {
  openWindow();
  notify();
}

/** Closes the collecting window, delivering a notification if anything arrived during it. */
function closeWindow(): void {
  pending = null;
  if (!collected) return;
  collected = false;
  // Something was happening right up to the end of the window, so `send` opens another: a burst
  // that is still running must not have its tail dropped, and must not notify per bump either.
  send();
}

/**
 * Delivers a pending trailing notification now, rather than when its window closes.
 *
 * For a test, or a path that must see Git refreshed before it goes on. Costs nothing when
 * nothing has been collected -- which matters, because a caller that flushes "just in case"
 * must not advance the revision for a consumer using it as a cache token.
 */
export function flushGitRevision(): void {
  if (pending === null || !collected) return;
  clearTimeout(pending);
  closeWindow();
}

export function bumpGitRevision(): void {
  if (pending !== null) {
    // Inside the window opened by a recent notification: collected, and sent when it closes.
    // The window is *not* slid forward, so an unbroken stream of command-ends -- the #50 flood
    // -- is refreshed every `COALESCE_MS` rather than postponed for as long as it lasts.
    collected = true;
    return;
  }
  // The leading edge: nothing has been sent recently, so this is answered at once. The common
  // case is a lone bump, and delaying it buys nothing.
  send();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

const snapshot = () => revision;

export function useGitRevision(): number {
  return useSyncExternalStore(subscribe, snapshot, snapshot);
}

/** The current revision count, for non-React consumers (e.g. the editor blame cache's token). */
export const gitRevision = (): number => revision;

/** Subscribe outside React (returns an unsubscribe), for the same consumers. */
export function subscribeGitRevision(listener: () => void): () => void {
  return subscribe(listener);
}

/** Test seam: forgets the count, its subscribers and any flush not yet delivered. */
export function resetGitRevision(): void {
  if (pending !== null) clearTimeout(pending);
  pending = null;
  collected = false;
  revision = 0;
  listeners.clear();
}
