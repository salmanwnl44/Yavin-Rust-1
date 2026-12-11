import type { Repository } from "../repository.ts";
import { parseGraphLog } from "../parsers/log.ts";
import type { RawCommit } from "../parsers/log.ts";
import { appendCommitGraph } from "./model.ts";
import type { GraphChunk, GraphLayout } from "./model.ts";

export const GRAPH_PAGE_SIZE = 300;

/**
 * How many commits one walk will name on the command line, matching `MAX_LOG_TIPS` in
 * `src-tauri/src/git.rs`, which refuses more (GIT-9).
 *
 * A repository with thousands of remote-tracking branches would otherwise build an argument
 * list long enough for the operating system to refuse it. Two different walks run into this.
 * For the *first* page, whose starting points are the scope's tips, passing the cap means
 * giving up on naming them and walking the scope symbolically instead, as Yavin did before
 * the ids were resolved at all -- the tips are still resolved and compared, so a history that
 * moves under the loader is still noticed. For a *later* page, whose starting points are the
 * frontier (see `loadMore`), the frontier is the set of open lanes, which is small in any real
 * repository; a repository that somehow exceeded the cap is walked a capped slice of the
 * frontier at a time instead, which is slower but loses nothing -- what is left out of one
 * slice is still unloaded, so it stays in the frontier and a later page walks it.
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
 * Loads one repository's commit history a page at a time.
 *
 * Each page is walked from the *frontier*: the commits the pages already loaded name as
 * parents and have not themselves loaded (GIT-9.2). The first page's frontier is the scope's
 * own tips; after that it is a set difference over the parent lists the log already returned,
 * so `git log --topo-order -n <page> <frontier…>` walks only history that is not on screen
 * yet. The cost of a page is therefore the page size plus the width of the frontier, however
 * deep the history already loaded is. The `--skip <offset>` form this replaces made Git walk
 * and topologically sort every commit already shown before it could emit the first new one,
 * so page ten cost ten times page one; worse, the offset is a position in a walk, so a ref
 * that moved between two pages shifted the window and the next page came back misaligned.
 *
 * Walking from several starting points has one consequence worth knowing. Within one walk a
 * parent never precedes its own child: Git's topological order holds a parent back until every
 * child reachable from the starting points it was given has been shown. It cannot hold back a
 * child it was never given a starting point for, though -- and when the scope has more tips
 * than a command line will hold, or the frontier is wider than `MAX_GRAPH_TIPS`, some are left
 * for a later page. A commit can then load *after* its own parent. `appendCommitGraph` handles
 * it -- the child opens a lane of its own and its parent edge points back up the list -- and
 * the rows above it do not move, which is the property the graph actually depends on.
 *
 * The layout is extended a page at a time rather than rebuilt, carrying the lane state
 * forward: rows already on screen keep the lanes and colors they were drawn with, because the
 * lane algorithm only ever looks forward. The one thing a page changes about an earlier row is
 * an edge whose parent has now loaded, and that edge is replaced rather than written to, so a
 * snapshot React is holding never changes underneath it.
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
  // Bumped by reset() so a loadMore() that was already in flight -- and whose frontier and
  // accumulated commits are now stale -- discards its result on resolution instead of
  // appending onto the freshly-cleared snapshot.
  private generation = 0;
  /**
   * The commit ids the loaded pages were walked from, so the loader can tell that the history
   * moved while it was paging through it (GIT-9). Null until the first page has been applied.
   */
  private tips: readonly string[] | null = null;
  /** Set while a restart is under way, so a burst of `loadMore()` calls restarts once. */
  private restarting = false;
  /**
   * Every commit id loaded so far, and the ids the loaded commits name as parents but have
   * not loaded -- the frontier the next page is walked from. Kept rather than derived so that
   * a page costs the size of the page and not the size of everything before it.
   */
  private loaded = new Set<string>();
  private frontier = new Set<string>();
  /** The lane state the next page's layout continues from; null until the first page. */
  private chunk: GraphChunk | null = null;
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
    // The tips belong to the pages that were loaded; a reload resolves them again, and the
    // frontier and lane state are rebuilt from the first page up.
    this.tips = null;
    this.loaded.clear();
    this.frontier.clear();
    this.chunk = null;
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
      // The first page starts from the scope's tips; every page after it starts from the
      // frontier, which is already a list of ids and so needs no scope of its own. Sorted so
      // that a capped slice of an over-wide frontier is the same slice every time, rather than
      // a different arbitrary one per page that would leave some of it never walked.
      const firstPage = this.loaded.size === 0;
      const resolved = tips ?? [];
      const walkFrom = firstPage
        ? resolved.length <= MAX_GRAPH_TIPS
          ? resolved
          : []
        : [...this.frontier].sort().slice(0, MAX_GRAPH_TIPS);
      const [raw, checked] = await Promise.all([
        this.repository.graphLog(GRAPH_PAGE_SIZE, walkFrom, asked),
        shallowResult,
      ]);
      if (generation !== this.generation) return;
      if (tips) this.tips = tips;
      const shallow = checked ?? this.snapshot.shallow;
      if (checked !== null) this.shallowKnown = true;
      const page = parseGraphLog(raw);
      // A commit that is already loaded is dropped rather than appended again: two rows with
      // one hash would share a React key, and the graph's row lookup would keep only the
      // second of them. The first occurrence is the one already on screen, so it stays. This
      // is not belt-and-braces for a frontier walk -- a commit reachable from two frontier
      // tips is genuinely emitted twice, once per page that reaches it.
      const added = page.filter((commit) => {
        if (this.loaded.has(commit.fullHash)) return false;
        this.loaded.add(commit.fullHash);
        return true;
      });
      if (firstPage) {
        // A tip this page did not reach -- because its line of history sorted past the limit,
        // or because there were too many tips to name and the walk was symbolic -- is still
        // owed, and nothing else would remember it: it is not the parent of anything loaded.
        // Seeding it here is what lets a symbolic first page be followed by frontier pages
        // that do reach the refs it could not name.
        for (const tip of resolved) this.frontier.add(tip);
      }
      for (const commit of added) {
        this.frontier.delete(commit.fullHash);
        for (const parent of commit.parents) {
          if (!this.loaded.has(parent)) this.frontier.add(parent);
        }
      }
      if (added.length === 0) {
        // Nothing this page named led anywhere new. A walk emits every starting point it is
        // given before that point's own ancestors, so an unloaded one would have appeared
        // here; these cannot be walked any further and stop being owed. That is how a
        // starting point `git log` will not produce leaves the frontier -- `scopeTips`
        // reports an annotated tag as the id of the tag object, which a walk peels to a
        // commit and never emits -- rather than being asked for on every page from now on.
        for (const tip of walkFrom) this.frontier.delete(tip);
        // A symbolic walk names no starting point at all, so the seeded tips are what it
        // would otherwise be asked to produce again, page after page.
        if (firstPage) for (const tip of resolved) this.frontier.delete(tip);
      }
      if (added.length > 0) this.chunk = appendCommitGraph(this.chunk, added);
      this.patch({
        commits: [...this.snapshot.commits, ...added],
        layout: this.chunk?.layout ?? EMPTY_LAYOUT,
        // An empty frontier is the end of the history, exactly: nothing loaded, and no tip the
        // scope named, refers to a commit that is not loaded too. That is a stronger answer
        // than "the page came back short", and it is right even when the last page happens to
        // be exactly one page long.
        hasMore: this.frontier.size > 0,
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
