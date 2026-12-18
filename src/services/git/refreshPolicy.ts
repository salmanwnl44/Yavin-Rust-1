import type { RefreshField } from "./store.ts";

/**
 * Which fields a repository should refresh, for a given reason (GIT-8.3).
 *
 * Extracted from `SourceControlPanel`'s polling effect so the policy can be read and tested
 * without a panel, a clock or a repository. The effect decides *when* to ask; this decides
 * *what to ask for*, and `null` means asking for nothing at all -- which, before this, was not
 * an answer the panel could give.
 *
 * The shape of the problem: six fields, and only one of them (`entries`, the working tree) has
 * no watcher behind it for a repository nobody is looking at. A healthy `.git` watcher reports
 * branch, refs, stash and operation state live, and the workspace file watcher bumps
 * `revision` for the active repository's working tree. So what is left to poll is narrow, and
 * polling more than that was costing 60 Git processes every five seconds across ten worktrees.
 */

/** Why a refresh is being considered. */
export type RefreshReason =
  /** The window regained focus: cheap, user-visible, and a good moment to catch up. */
  | "focus"
  /** The slow timer fired. Only repositories whose watcher failed to start are polled at all. */
  | "fallback";

export type RefreshTarget = {
  /** This is the repository the user is looking at. */
  active: boolean;
  /**
   * `syncWatcher` failed to start for it, so nothing reports its changes. Then -- and only
   * then -- a timer is the only thing standing between the user and indefinitely stale data.
   */
  watcherDown: boolean;
  /**
   * Its folder is gone or is no longer this work tree (`RepoEntry.status`), so the panel is
   * showing the last state before that and saying so.
   *
   * This also needs the timer, and for the same reason: a watcher cannot watch a folder that
   * does not exist, so nothing will report the folder coming *back*. The registry does not
   * record the watcher as down here -- it started fine, before the folder vanished -- so
   * `watcherDown` alone would leave such a worktree stuck in its error state until the user
   * happened to change window focus.
   */
  unusable: boolean;
};

/**
 * The fields to refresh, `undefined` for all of them, or `null` to refresh nothing.
 *
 * `undefined` rather than the explicit list because that is what `RepoStore.refresh` already
 * takes for "everything"; `null` is the new answer, and the point of the change.
 */
export type RefreshRequest = readonly RefreshField[] | undefined | null;

/**
 * What `target` should refresh when `reason` happens.
 *
 * - A repository with no watcher, or whose folder is gone, gets everything whatever the reason:
 *   a timer is all it has, and for a missing folder it is the only thing that can notice the
 *   folder coming back.
 * - On focus, the active repository gets everything and the rest get `entries` -- the one field
 *   their watcher does not cover. Across 13 worktrees that is 6 + 12 `git` calls instead of 78.
 * - On the fallback timer, a watched repository gets nothing. That is the finding: it was being
 *   polled every five seconds for data a watcher had already reported.
 */
export const fieldsToRefresh = (reason: RefreshReason, target: RefreshTarget): RefreshRequest => {
  if (target.watcherDown || target.unusable) return undefined;
  if (reason === "fallback") return null;
  return target.active ? undefined : ["entries"];
};

/**
 * How often the fallback timer should run for these repositories, or `null` for not at all.
 *
 * With every watcher healthy and every folder present there is nothing for it to do, and an
 * interval that wakes up to decide it has no work is still an interval -- so the effect asks
 * before creating one rather than creating it and skipping.
 *
 * Two intervals, because the two cases are not the same kind of problem:
 *
 * - A watcher that failed to start means *stale data*, silently. A minute is the floor on how
 *   stale it can get, and the user has no reason to be waiting.
 * - A folder that is gone is a *visible error* the panel is already showing, and the user who
 *   is restoring it is waiting to see it come back. Retrying every few seconds is cheap -- one
 *   repository, failing fast -- and it is the only thing that can notice the folder return.
 *
 * The shorter wins when both are present: the timer is one interval, and running the
 * watcher-down repositories more often than they need costs a `status` a repository.
 */
export const fallbackInterval = (targets: readonly RefreshTarget[]): number | null => {
  if (targets.some((target) => target.unusable)) return UNUSABLE_RETRY;
  if (targets.some((target) => target.watcherDown)) return WATCHER_DOWN_POLL;
  return null;
};

/** See `fallbackInterval`: a folder that is gone is retried quickly, because someone is waiting. */
export const UNUSABLE_RETRY = 5_000;

/** See `fallbackInterval`: a repository with no watcher is a staleness floor, not an error. */
export const WATCHER_DOWN_POLL = 60_000;
