import type { RawCommit } from "../parsers/log.ts";

export interface GraphNode {
  commit: RawCommit;
  row: number;
  lane: number;
  color: number;
}

export interface GraphEdge {
  fromRow: number;
  fromLane: number;
  /** The row the parent commit occupies, or `null` if it lies beyond the loaded window. */
  toRow: number | null;
  toLane: number;
  color: number;
  /** `parent`: the first-parent line (a straight branch continuation). `merge`: any additional parent. */
  kind: "parent" | "merge";
}

export interface GraphLayout {
  nodes: GraphNode[];
  edges: GraphEdge[];
  laneCount: number;
}

/** Number of distinct colors to cycle through; the UI maps these to an actual palette. */
export const GRAPH_COLOR_COUNT = 8;

/**
 * The lane bookkeeping one page of layout leaves behind for the next one.
 *
 * It is advanced in place by `appendCommitGraph` and belongs to whoever called it: hold on
 * to the state that call returned and nothing else. Only the `GraphLayout` beside it is a
 * value, and that one is never written to again.
 */
export interface GraphBuildState {
  /** active[lane] = the hash that lane is waiting to reach next, or null if free. */
  active: (string | null)[];
  laneColor: number[];
  nextColor: number;
  /** The row every commit laid out so far sits on, for pointing a parent edge at it. */
  rowOf: Map<string, number>;
  /**
   * For every parent that has not loaded yet, where in `edges` the edges waiting for it are.
   * The hash is not kept on the edge itself because the renderer has no use for it, and the
   * layout is handed to React -- the fewer fields it carries, the less there is to diff.
   */
  pending: Map<string, number[]>;
}

/** A layout and the state the page after it continues from. */
export interface GraphChunk {
  layout: GraphLayout;
  state: GraphBuildState;
}

const freshState = (): GraphBuildState => ({
  active: [],
  laneColor: [],
  nextColor: 0,
  rowOf: new Map(),
  pending: new Map(),
});

/**
 * Lays out `added` onto the layout `previous` already describes, assigning each commit a lane
 * (a vertical column) and each parent link a lane-to-lane edge, the same way
 * `git log --graph`/gitk/most graph viewers do: process commits in the order given (newest
 * first, parents usually after children), track which lane is "waiting" for which hash to
 * appear next, and reuse the lowest free lane when one frees up so the graph stays as narrow
 * as possible.
 *
 * Laying out only the new page is what lets the graph page through deep history: the lanes of
 * rows already on screen are not recomputed, they are carried. They also cannot change -- the
 * algorithm only ever looks forward -- so lanes never jitter as more commits arrive. The one
 * thing a new page does change is an edge whose parent had not loaded yet: it stops dangling
 * and points at a real row. That edge is *replaced* rather than written to, and the arrays are
 * copied rather than appended to, because the previous layout has already been handed to React
 * and a snapshot it is holding must not change underneath it.
 *
 * Pass `null` as `previous` to lay out from nothing; `buildCommitGraph` is exactly that, so
 * there is no second implementation of this that could drift away from it.
 *
 * `added` may contain a commit whose parent is *already* laid out, above it. One walk never
 * does that -- Git's topological order holds a parent back until every child it can reach has
 * been shown -- but a walk cannot hold back a child it was not given a starting point for, and
 * the frontier walk in `graph/incremental.ts` cannot always give it every one: a scope with
 * more tips than a command line will hold, or a frontier wider than the cap, is walked in
 * parts (GIT-9.2). Such a commit finds no lane waiting for it, so it opens its own, and its
 * parent edge points back up the list -- `toRow` less than `fromRow`, which the renderer draws
 * as happily as it draws one pointing down.
 */
export function appendCommitGraph(
  previous: GraphChunk | null,
  added: readonly RawCommit[],
): GraphChunk {
  const state = previous?.state ?? freshState();
  const base = previous ? previous.layout.nodes.length : 0;
  const nodes = previous ? previous.layout.nodes.slice() : [];
  const edges = previous ? previous.layout.edges.slice() : [];

  // The whole page's rows first, so a parent further down this same page resolves straight
  // away -- which is what a single pass over the concatenation would have done.
  added.forEach((commit, at) => state.rowOf.set(commit.fullHash, base + at));

  for (const commit of added) {
    const waiting = state.pending.get(commit.fullHash);
    if (waiting === undefined) continue;
    state.pending.delete(commit.fullHash);
    const toRow = state.rowOf.get(commit.fullHash)!;
    for (const at of waiting) edges[at] = { ...edges[at], toRow };
  }

  const allocateLane = (): number => {
    const free = state.active.indexOf(null);
    if (free !== -1) return free;
    state.active.push(null);
    state.laneColor.push(0);
    return state.active.length - 1;
  };

  for (let at = 0; at < added.length; at++) {
    const commit = added[at];
    const row = base + at;
    let lane = state.active.indexOf(commit.fullHash);
    if (lane === -1) {
      // Nothing pointed here yet: a second branch tip (e.g. logging multiple refs), the very
      // first row, or a commit whose children all load later.
      lane = allocateLane();
      state.laneColor[lane] = state.nextColor++ % GRAPH_COLOR_COUNT;
    }
    const color = state.laneColor[lane];
    nodes.push({ commit, row, lane, color });
    state.active[lane] = null;

    commit.parents.forEach((parentHash, parentIndex) => {
      let parentLane = state.active.indexOf(parentHash);
      if (parentLane === -1) {
        // The first parent continues straight down in the same lane; any other
        // parent (a merge) branches off into a new or reused lane.
        parentLane = parentIndex === 0 ? lane : allocateLane();
        state.active[parentLane] = parentHash;
        state.laneColor[parentLane] =
          parentIndex === 0 ? color : state.nextColor++ % GRAPH_COLOR_COUNT;
      }
      const toRow = state.rowOf.get(parentHash) ?? null;
      if (toRow === null) {
        const waiting = state.pending.get(parentHash);
        if (waiting === undefined) state.pending.set(parentHash, [edges.length]);
        else waiting.push(edges.length);
      }
      edges.push({
        fromRow: row,
        fromLane: lane,
        toRow,
        toLane: parentLane,
        color: state.laneColor[parentLane],
        kind: parentIndex === 0 ? "parent" : "merge",
      });
    });
  }

  return { layout: { nodes, edges, laneCount: state.active.length }, state };
}

/**
 * The whole layout for one ordered commit list, from nothing. A thin wrapper over
 * `appendCommitGraph` so that the paged path and the one-shot path are the same code.
 */
export function buildCommitGraph(commits: readonly RawCommit[]): GraphLayout {
  return appendCommitGraph(null, commits).layout;
}
