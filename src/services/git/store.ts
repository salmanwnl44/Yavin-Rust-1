import type { Repository } from "./repository.ts";
import type { GitOperation } from "./backend.ts";
import { categorizeGitError } from "./parsers/errors.ts";
import type { Branch } from "./parsers/branch.ts";
import { parseBranch } from "./parsers/branch.ts";
import type { GitEntry } from "./parsers/status.ts";
import { parseGitEntries } from "./parsers/status.ts";
import type { StashEntry } from "./parsers/stash.ts";
import { parseStashList } from "./parsers/stash.ts";

const EMPTY_BRANCH: Branch = {
  name: "",
  detached: false,
  upstream: "",
  ahead: 0,
  behind: 0,
  upstreamGone: false,
};

// Actions that rewrite the working tree or HEAD are refused while an editor has
// unsaved changes -- otherwise those edits could be silently overwritten or orphaned.
export const DIRTY_BLOCKED = new Set([
  "switch",
  "branch",
  "pull",
  "pullRebase",
  "pullMerge",
  "pullFrom",
  "mergeBranch",
  "rebaseOnto",
  // Both write the commit's content into the working tree, and can stop mid-way on a
  // conflict, exactly like a merge.
  "cherryPick",
  "revertCommit",
  "undoLastCommit",
  "abort",
  "continue",
  "skip",
  // The stash family rewrites tracked files on disk exactly like a pull does. Without
  // these, stashing with an unsaved editor open reverted the file on disk while the stale
  // buffer survived, so the next save wrote the stashed-away content straight back -- the
  // change then existed both in the stash and in the working tree.
  "stash",
  "stashApply",
  "stashPop",
  // `git apply -R` against the working-tree file, for the same reason. (`stage-hunk` and
  // `unstage-hunk` are deliberately absent: they only ever touch the index.)
  "discard-hunk",
]);

export interface RepoSnapshot {
  entries: GitEntry[];
  branch: Branch;
  branches: string[];
  /** Remote-tracking branches, as `origin/main`. Fetched with `branches`. */
  remoteBranches: string[];
  remotes: string[];
  stashes: StashEntry[];
  operationInProgress: GitOperation;
  loading: boolean;
  busy: boolean;
  notice: string;
  /** Set when `notice` is the current operation being cancelled, not a real
   * failure -- the UI renders this distinctly (informational, not an error). */
  cancelled: boolean;
  /**
   * Set when the most recent `refresh()` failed, so every field above is
   * last-known-good rather than freshly confirmed -- never cleared to `[]`/empty
   * on failure (see `refresh()`'s `catch`, which never touches the data fields on
   * error), only flagged. Cleared on the next successful `refresh()`.
   */
  stale: boolean;
  /**
   * Set when an operation failed because of a leftover `index.lock` that looks removable:
   * how old the file is, for the offer to say (GIT-03). Git leaves that file behind when a
   * command is killed, and until it goes every command that writes the index refuses --
   * which the panel could report and nothing more, leaving the repository unusable until
   * the user went looking for the file.
   */
  staleLock: { ageSeconds: number } | null;
}

/** One of `refresh()`'s independently-fetchable pieces of worktree state. */
export type RefreshField =
  "entries" | "branch" | "branches" | "remotes" | "stashes" | "operationInProgress";

const ALL_REFRESH_FIELDS: readonly RefreshField[] = [
  "entries",
  "branch",
  "branches",
  "remotes",
  "stashes",
  "operationInProgress",
];

/**
 * Which of `refresh()`'s six independent fetches can actually go stale after each
 * `kind` of mutation -- derived from the Git Operation Engine plan's Section H
 * matrix (which ref category each operation actually touches), not "run everything,
 * always". A `kind` with no entry here (a future mutation this table hasn't been
 * taught about yet) falls back to a full refresh -- the safe default.
 *
 * `pushTags`/`createTag`/`deleteTag` invalidate nothing here: a tag isn't part of
 * `RepoSnapshot` at all.
 *
 * `"branches"` is the field that fetches BOTH branch lists -- `refresh()` reads
 * `repository.refs()` once and fills `branches` from `refs.local` and
 * `remoteBranches` from `refs.remote` (see `fetchAndApply`). So every kind that
 * moves a remote-tracking ref has to name it: `fetch`/`pull*` write
 * `refs/remotes/**`, `push`/`pushTo`/`publish` move `refs/remotes/<remote>/<branch>`
 * to what was just pushed, and `deleteRemoteRef` (`push --delete`) removes that ref
 * here as well as on the server -- the reason it used to invalidate nothing was that
 * "a remote-only deletion", which it is not. Without them the graph's scope picker
 * kept offering the remote branches the repository had before the operation.
 *
 * `commit` names `"branches"` too: the first commit in an unborn repository creates
 * `refs/heads/<name>`, so until it is re-read the branch list stays empty and the UI
 * keeps saying there are no branches. `undoLastCommit` does not -- a soft reset moves
 * a ref it did not create.
 */
const INVALIDATES: Readonly<Record<string, readonly RefreshField[]>> = {
  stage: ["entries"],
  unstage: ["entries"],
  discard: ["entries"],
  "stage-hunk": ["entries"],
  "unstage-hunk": ["entries"],
  "discard-hunk": ["entries"],
  switch: ["entries", "branch"],
  branch: ["entries", "branch", "branches"],
  deleteBranch: ["branches"],
  renameBranch: ["branch", "branches"],
  commit: ["entries", "branch", "branches", "operationInProgress"],
  undoLastCommit: ["entries", "branch", "operationInProgress"],
  mergeBranch: ["entries", "branch", "operationInProgress"],
  rebaseOnto: ["entries", "branch", "operationInProgress"],
  cherryPick: ["entries", "branch", "operationInProgress"],
  revertCommit: ["entries", "branch", "operationInProgress"],
  abort: ["entries", "branch", "operationInProgress"],
  continue: ["entries", "branch", "operationInProgress"],
  skip: ["entries", "branch", "operationInProgress"],
  stash: ["entries", "stashes"],
  stashApply: ["entries", "stashes"],
  stashPop: ["entries", "stashes"],
  stashDrop: ["stashes"],
  stashClear: ["stashes"],
  pushTags: [],
  deleteRemoteRef: ["branches"],
  createTag: [],
  deleteTag: [],
  fetch: ["branch", "branches"],
  pull: ["entries", "branch", "branches", "operationInProgress"],
  pullFrom: ["entries", "branch", "branches", "operationInProgress"],
  pullRebase: ["entries", "branch", "branches", "operationInProgress"],
  pullMerge: ["entries", "branch", "branches", "operationInProgress"],
  push: ["branch", "branches"],
  pushTo: ["branch", "branches"],
  publish: ["branch", "branches"],
  addRemote: ["remotes"],
  removeRemote: ["remotes"],
};

function isSubsetOf<T>(a: ReadonlySet<T>, b: ReadonlySet<T>): boolean {
  for (const item of a) if (!b.has(item)) return false;
  return true;
}

const initialSnapshot: RepoSnapshot = {
  entries: [],
  branch: EMPTY_BRANCH,
  branches: [],
  remoteBranches: [],
  remotes: [],
  stashes: [],
  operationInProgress: "",
  loading: false,
  busy: false,
  notice: "",
  cancelled: false,
  stale: false,
  staleLock: null,
};

/**
 * Whether a snapshot field's new value is the one it already has. The parsed values a refresh
 * rebuilds every time (the branch, branch lists, remotes, stashes) are compared by content --
 * they are small; `entries` keeps its identity when `git status` printed the same thing, so
 * identity is enough for it.
 */
function sameValue(current: unknown, next: unknown): boolean {
  if (Object.is(current, next)) return true;
  if (typeof current !== "object" || typeof next !== "object" || current === null || next === null)
    return false;
  if (Array.isArray(current) && Array.isArray(next) && current.length !== next.length) return false;
  return JSON.stringify(current) === JSON.stringify(next);
}

/**
 * The reactive state for one open repository, shared by everything that displays it
 * (the active Source Control panel, the repo switcher's badge count, the status bar).
 * `subscribe`/`getSnapshot` are shaped for `useSyncExternalStore`.
 */
export class RepoStore {
  readonly repository: Repository;
  private readonly onAnyChange?: () => void;
  private readonly onRefreshOutcome?: (ok: boolean) => void;
  private snapshot: RepoSnapshot = initialSnapshot;
  private listeners = new Set<() => void>();
  /**
   * One generation per field, not per store. A refresh claims the fields it fetches and may
   * only apply a field while nobody newer has claimed it. With a single store-wide counter,
   * two overlapping refreshes of *different* fields (a watcher's `refs` event refreshing the
   * branch list at the same instant its `head` event refreshes status and branch) made the
   * later one supersede the earlier, throwing away a perfectly good, unrelated result -- the
   * branch dropdown then stayed stale until the next 5-second poll.
   */
  private fieldGeneration: Record<RefreshField, number> = {
    entries: 0,
    branch: 0,
    branches: 0,
    remotes: 0,
    stashes: 0,
    operationInProgress: 0,
  };
  private inFlight = false;
  /** How many refreshes the user can see, which is what `loading` reports. */
  private visibleRefreshes = 0;
  /**
   * The currently-running bare `refresh()` call (if any), and exactly which
   * fields it's fetching -- lets a second, overlapping `refresh()` call (e.g. a
   * watcher event landing right after the 5s poll fires) that asks for a subset
   * of what's already in flight share that same call instead of spawning
   * duplicate `git` processes for fields already being fetched. Not a
   * correctness mechanism (the per-field generation guard already prevents a
   * stale result from ever being applied) -- purely avoids wasted process spawns
   * for the specific overlapping-refresh race the Git State & Synchronization
   * plan's Section N/Race 2 identifies. A request that isn't fully covered by
   * what's in flight (e.g. a full refresh while only `["entries"]` is pending)
   * simply runs as its own independent call, same as today.
   */
  private inFlightRefresh: {
    fields: ReadonlySet<RefreshField>;
    promise: Promise<void>;
    epoch: number;
    silent: boolean;
    /** How much untracked detail it asked for, so a narrower one cannot satisfy a wider. */
    untracked: "all" | "normal";
  } | null = null;
  /**
   * Bumped when a mutation starts and again when it finishes. A refresh may only be
   * shared with an in-flight one from the same epoch: one that began before (or during)
   * a mutation can have read pre-mutation state, so adopting it as the post-mutation
   * refresh would leave the snapshot stale (reads run lock-free, so this overlap is real).
   */
  private mutationEpoch = 0;
  /** Refreshes currently running; `loading` stays true until the last one settles, even
   * when an older one is superseded and its result discarded. */
  private activeRefreshes = 0;
  /** The `notice` text a failed refresh produced, so a later success can clear exactly
   * that text without wiping an operation's own message. */
  private refreshError: string | null = null;
  /**
   * The `git status` output the current `entries` were parsed from.
   *
   * Re-parsing identical output produces an equal array with a new identity, and that
   * identity is what the panel's effects and the explorer's decorations key on -- so a poll
   * that found nothing changed still rebuilt the decoration maps and re-rendered the window,
   * every five seconds, for every open repository.
   */
  private lastStatus: string | null = null;
  /** Set on every successful `refresh()` completion, whatever triggered it --
   * read by `SourceControlPanel.tsx` to skip a redundant refresh right after
   * switching to a worktree whose cached snapshot is already fresh enough. */
  lastRefreshedAt = 0;

  // Not a parameter-property shorthand -- see the matching note in repository.ts.
  constructor(
    repository: Repository,
    onAnyChange?: () => void,
    onRefreshOutcome?: (ok: boolean) => void,
  ) {
    this.repository = repository;
    this.onAnyChange = onAnyChange;
    this.onRefreshOutcome = onRefreshOutcome;
  }

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  getSnapshot = (): RepoSnapshot => this.snapshot;

  private patch(next: Partial<RepoSnapshot>) {
    // A refresh that found nothing new changes nothing: no new snapshot, no notification --
    // otherwise every five-second poll re-rendered the panel, its rows and (through the
    // registry) the whole window for an unchanged repository.
    const changed: Partial<RepoSnapshot> = {};
    let any = false;
    for (const key of Object.keys(next) as (keyof RepoSnapshot)[]) {
      if (!sameValue(this.snapshot[key], next[key])) {
        (changed as Record<string, unknown>)[key] = next[key];
        any = true;
      }
    }
    if (!any) return;
    this.snapshot = { ...this.snapshot, ...changed };
    for (const listener of this.listeners) listener();
    // Lets the registry re-notify its own subscribers (the repo switcher's badge
    // counts, the aggregated activity-bar total) without them each subscribing to
    // every open repo individually.
    this.onAnyChange?.();
  }

  /**
   * Re-fetches only `fields` (everything, by default -- used for the initial load
   * and the panel's periodic/focus-triggered poll). `guarded()` passes the narrower
   * set `INVALIDATES` implies for its `kind`, so e.g. staging one file spawns one
   * `git` process here instead of five.
   *
   * `silent` is for the refreshes nobody asked for -- the five-second poll, the window
   * regaining focus, a file being saved, the watcher reporting a change. Those must not
   * announce themselves: `loading` spins the refresh icon, shows "Refreshing…", and
   * disables every control in the panel, so a background poll made the whole view flicker
   * and go dead for the length of a `git status`, twelve times a minute, for ever.
   */
  async refresh(
    fields: readonly RefreshField[] = ALL_REFRESH_FIELDS,
    { silent = false, untracked = "all" }: { silent?: boolean; untracked?: "all" | "normal" } = {},
  ): Promise<void> {
    const requested = new Set(fields);
    const inFlight = this.inFlightRefresh;
    if (
      inFlight &&
      inFlight.epoch === this.mutationEpoch &&
      isSubsetOf(requested, inFlight.fields) &&
      // A refresh the user asked for does not hide behind a silent one already running:
      // it would finish without ever having said it was working.
      inFlight.silent === silent &&
      // Nor does a request for the expanded untracked listing hide behind one that asked only
      // for folder names (GIT-8.3): it would resolve with less than it asked for. The reverse
      // is fine -- `-uall` is a superset of `-unormal`.
      (inFlight.untracked === untracked || inFlight.untracked === "all")
    ) {
      return inFlight.promise;
    }
    const promise = this.doRefresh(fields, silent, untracked);
    this.inFlightRefresh = {
      fields: requested,
      promise,
      epoch: this.mutationEpoch,
      silent,
      untracked,
    };
    try {
      await promise;
    } finally {
      if (this.inFlightRefresh?.promise === promise) this.inFlightRefresh = null;
    }
  }

  private async doRefresh(
    fields: readonly RefreshField[],
    silent = false,
    untracked: "all" | "normal" = "all",
  ): Promise<void> {
    const claimed = new Map<RefreshField, number>();
    for (const field of fields) claimed.set(field, ++this.fieldGeneration[field]);
    this.activeRefreshes++;
    // Counted apart from `activeRefreshes`: a silent refresh overlapping a visible one must
    // not hold `loading` on after the visible one has finished.
    if (!silent) {
      this.visibleRefreshes++;
      this.patch({ loading: true });
    }
    try {
      await this.fetchAndApply(claimed, untracked);
    } finally {
      this.activeRefreshes--;
      if (!silent) this.visibleRefreshes--;
      // A superseded refresh discards its data, but must still hand `loading` back
      // once nothing newer is running (the newer one may already have finished).
      if (this.visibleRefreshes === 0 && this.snapshot.loading) this.patch({ loading: false });
    }
  }

  private async fetchAndApply(
    claimed: ReadonlyMap<RefreshField, number>,
    untracked: "all" | "normal",
  ): Promise<void> {
    const wants = (field: RefreshField) => claimed.has(field);
    // Still ours: no newer refresh (or mutation) has claimed this field since.
    const live = (field: RefreshField) => this.fieldGeneration[field] === claimed.get(field);
    try {
      const [status, branchInfo, refs, remotes, stashList, operationInProgress] = await Promise.all(
        [
          wants("entries") ? this.repository.statusWithEncoding({ untracked }) : undefined,
          wants("branch") ? this.repository.branchInfo() : undefined,
          wants("branches") ? this.repository.refs() : undefined,
          wants("remotes") ? this.repository.remotes() : undefined,
          wants("stashes") ? this.repository.stashList() : undefined,
          wants("operationInProgress") ? this.repository.state() : undefined,
        ],
      );
      const next: Partial<RepoSnapshot> = {};
      if (status !== undefined && live("entries") && status.text !== this.lastStatus) {
        this.lastStatus = status.text;
        // The encoding flag travels with the very bytes it describes (GIT-12.3): a status cached
        // from an earlier refresh must not be judged by a later call's flag.
        next.entries = parseGitEntries(status.text, this.repository.root, status.notUtf8);
      }
      if (branchInfo !== undefined && live("branch")) next.branch = parseBranch(branchInfo);
      if (refs !== undefined && live("branches")) {
        next.branches = refs.local;
        next.remoteBranches = refs.remote;
      }
      if (remotes !== undefined && live("remotes")) next.remotes = remotes;
      if (stashList !== undefined && live("stashes")) next.stashes = parseStashList(stashList);
      if (operationInProgress !== undefined && live("operationInProgress"))
        next.operationInProgress = operationInProgress;
      // Everything this call fetched was superseded: nothing of it is worth applying. Asked
      // of the claims rather than of `next`, which can now be empty for a refresh that
      // succeeded and simply found the status unchanged -- that one still clears `stale`,
      // clears a stale failure notice, and counts as a successful refresh.
      if (![...claimed.keys()].some(live)) return;
      next.stale = false;
      // A notice that only reported this store's own failed refresh is obsolete now.
      if (this.refreshError !== null && this.snapshot.notice === this.refreshError) {
        next.notice = "";
      }
      this.refreshError = null;
      this.patch(next);
      this.lastRefreshedAt = Date.now();
      this.onRefreshOutcome?.(true);
    } catch (error) {
      // Only report a failure the current state still depends on.
      if (![...claimed.keys()].some(live)) return;
      this.refreshError = String(error);
      this.patch({ notice: this.refreshError, stale: true });
      this.onRefreshOutcome?.(false);
    }
  }

  /**
   * Runs one mutating Git operation with the shared busy/dirty/error handling and
   * refreshes afterward. Returns whether it succeeded, so callers can clear
   * UI-local-only state (a commit message draft, a new-branch input) on success only.
   */
  async guarded(kind: string, dirty: boolean, operation: () => Promise<string>): Promise<boolean> {
    if (this.inFlight) {
      // Previously a silent no-op (see the Git Operation Engine plan's error
      // model, Section G) -- a second click while busy looked like nothing
      // happened at all, rather than telling the user why it was refused.
      this.patch({
        notice: "Another Git operation is already running for this worktree.",
        cancelled: false,
      });
      return false;
    }
    if (DIRTY_BLOCKED.has(kind) && dirty) {
      this.patch({ notice: "Save or close unsaved editors before changing the working tree." });
      return false;
    }
    this.inFlight = true;
    this.patch({ busy: true, notice: "", cancelled: false, staleLock: null });
    for (const field of Object.keys(this.fieldGeneration) as RefreshField[])
      this.fieldGeneration[field]++;
    this.mutationEpoch++;
    let ok = false;
    try {
      const output = await operation();
      this.patch({ notice: output.trim() || "Operation completed." });
      ok = true;
    } catch (error) {
      // Rust's cancellation path (see the Git Operation Engine plan) reports this
      // exact string, never wrapped in Git's own stderr phrasing -- distinguishing
      // it lets the UI show "Cancelled" as informational rather than as a failure.
      const message = String(error);
      this.patch({ notice: message, cancelled: message === "Cancelled" });
      // Git refused because `index.lock` is there. Whether that is a command still running
      // or one that was killed and left the file behind is a question only the native side
      // can answer, so it is asked -- and the offer appears only for the second (GIT-03).
      if (categorizeGitError(message) === "locked") await this.offerStaleLock();
    } finally {
      this.inFlight = false;
      this.mutationEpoch++;
      this.patch({ busy: false });
      // Silent: the operation itself already holds `busy`, which is what the panel shows
      // and what disables its controls. Adding `loading` on top only kept them dead longer.
      await this.refresh(INVALIDATES[kind] ?? ALL_REFRESH_FIELDS, { silent: true });
    }
    return ok;
  }

  /**
   * Stops whatever operation `guarded()` currently has running or lock-queued for
   * this worktree. Since only one can ever be in flight per store (`inFlight`
   * above), there is never more than one candidate to address -- no operation id
   * needs to be tracked here at all; `Repository.cancel()` addresses it by
   * repository on the Rust side instead (see the Git Operation Engine plan).
   */
  /**
   * Asks the native side about `index.lock` and offers to remove it when it is leftover.
   * A lock that is held, or too young to judge, is not offered: the reason is said instead,
   * because "wait" and "this is rubbish, clear it" are different answers and the user
   * should not have to guess which one they are looking at.
   */
  private async offerStaleLock(): Promise<void> {
    try {
      const lock = await this.repository.staleLock();
      if (lock.removable) this.patch({ staleLock: { ageSeconds: lock.ageSeconds } });
      else if (lock.present && lock.reason)
        this.patch({ notice: `${this.snapshot.notice} ${lock.reason}`.trim() });
    } catch {
      // Asking is a courtesy: the failure the user is reading is already on screen.
    }
  }

  /**
   * Removes the leftover lock the offer named. The native side checks again that it is
   * stale -- between the offer and this a command may have started -- so this can be
   * refused, and then says why.
   */
  async removeStaleLock(): Promise<boolean> {
    if (!this.snapshot.staleLock) return false;
    try {
      const said = await this.repository.removeStaleLock();
      this.patch({ staleLock: null, notice: said, cancelled: false });
      await this.refresh();
      return true;
    } catch (error) {
      this.patch({ staleLock: null, notice: String(error), cancelled: false });
      return false;
    }
  }

  cancel(): void {
    if (!this.inFlight) return;
    void this.repository.cancel().catch((error) => this.setNotice(String(error)));
  }

  setNotice(notice: string): void {
    this.patch({ notice, cancelled: false });
  }

  dispose(): void {
    this.listeners.clear();
  }
}
