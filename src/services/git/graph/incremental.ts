import type { Repository } from "../repository.ts";
import { parseGraphLog } from "../parsers/log.ts";
import type { RawCommit } from "../parsers/log.ts";
import { buildCommitGraph } from "./model.ts";
import type { GraphLayout } from "./model.ts";

export const GRAPH_PAGE_SIZE = 300;

/**
 * How many tips the walk will name on the command line before giving up and walking the scope
 * symbolically instead (GIT-9).
 *
 * A repository with thousands of remote-tracking branches would otherwise build an argument
 * list long enough for the operating system to refuse it. Past the cap the pages are a window
 * into whatever the refs say at the time, as they were before this -- but the tips are still
 * resolved and compared, so a history that moves under the loader is still noticed.
 */
export const MAX_GRAPH_TIPS = 256;

/** `"auto"`: HEAD's own history (the default). `"all"`: every ref. A branch name: that
 * branch's history instead of HEAD's. Mirrors `Repository.graphLog`'s own `scope` param. */
export type GraphScope = "auto" | "all" | string;

export interface GraphSnapshot {
  commits: RawCommit[];
  layout: GraphLayout;
  loading: boolean;
  hasMore: boolean;
  notice: string;
  /** Whether this repository's history has been truncated by a shallow clone --
   * checked once, on the first page load, since a repository's shallow-ness cannot
   * change without an explicit deepen operation Yavin doesn't currently expose. */
  shallow: boolean;
  scope: GraphScope;
}

const EMPTY_LAYOUT: GraphLayout = { nodes: [], edges: [], laneCount: 0 };

/** Whether two resolved tip lists describe the same history. Both come sorted from
 * `scopeTips`, so this is a straight comparison. */
const sameTips = (a: readonly string[], b: readonly string[]): boolean =>
  a.length === b.length && a.every((tip, at) => tip === b[at]);

/** Git's message for `git log` on a branch that has no commits yet. */
export const isUnbornHistory = (error: unknown): boolean =>
  /does not have any commits yet|bad default revision 'HEAD'/i.test(String(error));

/**
 * Loads one repository's commit history a page at a time and rebuilds the graph
 * layout over the full accumulated list each time. Recomputing from scratch (rather
 * than threading lane state between pages) is deliberate: `buildCommitGraph` is a
 * pure, purely-forward function of the ordered commit list, so already-rendered rows
 * come out byte-identical every time -- no lane jitter -- without the complexity of
 * carrying lane state across page boundaries. This is a straightforward place to
 * revisit if profiling ever shows full recomputation is too slow for very deep history.
 */
export class GraphLoader {
  private snapshot: GraphSnapshot = {
    commits: [],
    layout: EMPTY_LAYOUT,
    loading: false,
    hasMore: true,
    notice: "",
    shallow: false,
    scope: "auto",
  };
  private listeners = new Set<() => void>();
  private loadingMore = false;
  private disposed = false;
  /**
   * Whether `snapshot.shallow` is an answer rather than the default. Set only once a
   * result has actually been applied: a load superseded by `reset()` (or one whose
   * `isShallow()` failed) leaves it false, so the next load asks again instead of
   * keeping the default "not shallow" forever.
   */
  private shallowKnown = false;
  // Bumped by reset() so a loadMore() that was already in flight -- and whose
  // `skip`/accumulated commits are now stale -- discards its result on resolution
  // instead of appending onto the freshly-cleared snapshot.
  private generation = 0;
  /**
   * The commit ids the loaded pages were walked from, so the loader can tell that the history
   * moved while it was paging through it (GIT-9). Null until the first page has been applied.
   */
  private tips: readonly string[] | null = null;
  /** Set while a restart is under way, so a burst of `loadMore()` calls restarts once. */
  private restarting = false;
  private readonly repository: Repository;

  // Not a parameter-property shorthand -- see the matching note in repository.ts.
  constructor(repository: Repository) {
    this.repository = repository;
  }

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  getSnapshot = (): GraphSnapshot => this.snapshot;

  private patch(next: Partial<GraphSnapshot>) {
    if (this.disposed) return;
    this.snapshot = { ...this.snapshot, ...next };
    for (const listener of this.listeners) listener();
  }

  /** Reloads from the top -- used after Fetch/Pull/Push, when HEAD may have moved. */
  async reset(): Promise<void> {
    if (this.disposed) return;
    // Invalidate any load already in flight and free the in-flight lock immediately,
    // rather than leaving it held by a request whose result is about to be discarded.
    this.generation++;
    this.loadingMore = false;
    // shallow/shallowKnown deliberately survive a reset -- a repository's
    // shallow-ness doesn't change just because its history is being reloaded, and
    // there is no deepen operation Yavin exposes that would invalidate it.
    // The tips belong to the pages that were loaded; a reload resolves them again.
    this.tips = null;
    this.snapshot = {
      commits: [],
      layout: EMPTY_LAYOUT,
      loading: false,
      hasMore: true,
      notice: "",
      shallow: this.snapshot.shallow,
      scope: this.snapshot.scope,
    };
    for (const listener of this.listeners) listener();
    await this.loadMore();
  }

  /** Changes the ref scope ("Auto"/"All"/a branch name) and reloads from the top. */
  async setScope(scope: GraphScope): Promise<void> {
    if (scope === this.snapshot.scope) return;
    this.patch({ scope });
    await this.reset();
  }

  async loadMore(): Promise<void> {
    if (this.loadingMore || this.disposed || !this.snapshot.hasMore) return;
    const generation = this.generation;
    this.loadingMore = true;
    this.patch({ loading: true, notice: "" });
    try {
      const skip = this.snapshot.commits.length;
      const checkShallow = !this.shallowKnown;
      // A failing `isShallow()` must not fail the page: history is still perfectly
      // showable, and the check is simply retried by the next load.
      const shallowResult: Promise<boolean | null> = checkShallow
        ? this.repository.isShallow().catch(() => null)
        : Promise.resolve(null);
      const scope = this.snapshot.scope;
      const asked = scope === "auto" ? undefined : scope;
      // The tips first: a page has to be walked from the same commits as the pages before it,
      // and if they have moved there is no point fetching a page that cannot be appended to
      // what is already loaded (GIT-9). A failure to resolve them is not a failure of the
      // page -- the walk then falls back to the symbolic scope, as it did before -- which is
      // the same rule the shallow check follows, and for the same reason: the history is
      // still perfectly showable.
      const tips = await Promise.resolve()
        .then(() => this.repository.scopeTips(asked))
        .catch(() => null);
      if (generation !== this.generation) return;
      if (this.tips && tips && !sameTips(this.tips, tips)) {
        // Not patched incrementally: a topologically ordered window cannot be repaired by
        // adding to one end of it, and reloading from the top is what this loader does well.
        if (!this.restarting) {
          this.restarting = true;
          this.loadingMore = false;
          try {
            await this.reset();
          } finally {
            this.restarting = false;
          }
        }
        return;
      }
      const walkFrom = tips && tips.length <= MAX_GRAPH_TIPS ? tips : [];
      const [raw, checked] = await Promise.all([
        this.repository.graphLog(skip, GRAPH_PAGE_SIZE, walkFrom, asked),
        shallowResult,
      ]);
      if (generation !== this.generation) return;
      if (tips) this.tips = tips;
      const shallow = checked ?? this.snapshot.shallow;
      if (checked !== null) this.shallowKnown = true;
      const page = parseGraphLog(raw);
      // A commit that is already loaded is dropped rather than appended again: two rows with
      // one hash would share a React key, and the graph's row lookup would keep only the
      // second of them. The first occurrence is the one already on screen, so it stays.
      const loaded = new Set(this.snapshot.commits.map((commit) => commit.fullHash));
      const added = page.filter((commit) => {
        if (loaded.has(commit.fullHash)) return false;
        loaded.add(commit.fullHash);
        return true;
      });
      const commits = [...this.snapshot.commits, ...added];
      this.patch({
        commits,
        layout: buildCommitGraph(commits),
        // A page that added nothing cannot be paged past: asking again would return the same
        // commits and the list would never grow.
        hasMore: page.length === GRAPH_PAGE_SIZE && added.length > 0,
        loading: false,
        shallow,
      });
    } catch (error) {
      if (generation !== this.generation) return;
      // A repository with no commits yet (a freshly created one) makes `git log` exit
      // non-zero -- that is an empty history, not a failure worth showing the user.
      if (isUnbornHistory(error)) {
        this.patch({ hasMore: false, loading: false });
        return;
      }
      this.patch({ notice: String(error), loading: false });
    } finally {
      if (generation === this.generation) this.loadingMore = false;
    }
  }

  dispose(): void {
    this.disposed = true;
    this.listeners.clear();
  }
}
