import assert from "node:assert/strict";
import test from "node:test";
import {
  appendCommitGraph,
  buildCommitGraph,
  GRAPH_LANE_WIDTH,
  graphDrawLane,
  graphLaneOverflows,
  gutterWidthFor,
  MAX_GRAPH_LANES,
} from "./model.ts";
import type { GraphChunk, GraphLayout } from "./model.ts";
import type { RawCommit } from "../parsers/log.ts";

/** A minimal commit fixture -- only `fullHash`/`parents` matter to the lane algorithm. */
function commit(fullHash: string, parents: string[]): RawCommit {
  return {
    fullHash,
    hash: fullHash.slice(0, 7),
    parents,
    authorName: "Test",
    authorEmail: "test@example.invalid",
    date: "",
    relativeTime: "",
    subject: fullHash,
    refs: [],
  };
}

const laneOf = (layout: GraphLayout, hash: string) =>
  layout.nodes.find((n) => n.commit.fullHash === hash)?.lane;

test("linear history stays on a single lane", () => {
  const commits = [commit("c3", ["c2"]), commit("c2", ["c1"]), commit("c1", [])];
  const layout = buildCommitGraph(commits);
  assert.deepEqual(
    layout.nodes.map((n) => n.lane),
    [0, 0, 0],
  );
  assert.equal(layout.laneCount, 1);
  assert.deepEqual(
    layout.edges.map((e) => [e.fromRow, e.toRow, e.kind]),
    [
      [0, 1, "parent"],
      [1, 2, "parent"],
    ],
  );
});

test("a feature branch and its merge form a diamond that reconverges onto one lane", () => {
  // M merges A and B, both of which descend from X.
  const commits = [
    commit("M", ["A", "B"]),
    commit("A", ["X"]),
    commit("B", ["X"]),
    commit("X", []),
  ];
  const layout = buildCommitGraph(commits);

  // The first-parent line (M -> A -> X) stays on one lane throughout.
  assert.equal(laneOf(layout, "M"), laneOf(layout, "A"));
  assert.equal(laneOf(layout, "A"), laneOf(layout, "X"));
  // B is a genuinely separate lane while the branch is open...
  assert.notEqual(laneOf(layout, "B"), laneOf(layout, "A"));
  assert.equal(layout.laneCount, 2);

  // ...but both of X's incoming edges land on the same lane: the diamond closes.
  const intoX = layout.edges.filter((e) => e.toRow === layout.nodes.length - 1);
  assert.equal(intoX.length, 2);
  assert.deepEqual(new Set(intoX.map((e) => e.toLane)), new Set([laneOf(layout, "X")]));

  // The merge edge (M's second parent) is tagged distinctly from first-parent edges.
  const fromM = layout.edges.filter((e) => e.fromRow === 0);
  assert.deepEqual(fromM.map((e) => e.kind).sort(), ["merge", "parent"]);
});

test("two unrelated branch tips occupy separate lanes without ever crossing", () => {
  const commits = [commit("a2", ["a1"]), commit("b2", ["b1"]), commit("a1", []), commit("b1", [])];
  const layout = buildCommitGraph(commits);
  assert.notEqual(laneOf(layout, "a2"), laneOf(layout, "b2"));
  assert.equal(laneOf(layout, "a1"), laneOf(layout, "a2"));
  assert.equal(laneOf(layout, "b1"), laneOf(layout, "b2"));
  assert.equal(layout.laneCount, 2);
});

test("an octopus merge fans out to every parent", () => {
  const commits = [
    commit("octopus", ["p1", "p2", "p3"]),
    commit("p1", []),
    commit("p2", []),
    commit("p3", []),
  ];
  const layout = buildCommitGraph(commits);
  const fromOctopus = layout.edges.filter((e) => e.fromRow === 0);
  assert.equal(fromOctopus.length, 3);
  // Three distinct destination lanes: first parent reuses the octopus's own lane,
  // the other two each open their own.
  assert.equal(new Set(fromOctopus.map((e) => e.toLane)).size, 3);
});

test("a lane freed once its chain ends is reused, with a new color, by a later unrelated tip", () => {
  const commits = [commit("x2", ["x1"]), commit("x1", []), commit("y1", [])];
  const layout = buildCommitGraph(commits);
  // y1 reuses x1/x2's lane index (no wider than necessary)...
  assert.equal(laneOf(layout, "y1"), laneOf(layout, "x1"));
  assert.equal(layout.laneCount, 1);
  // ...but is drawn as a logically distinct lane via a different color.
  const colorOf = (hash: string) => layout.nodes.find((n) => n.commit.fullHash === hash)?.color;
  assert.notEqual(colorOf("y1"), colorOf("x1"));
});

test("a parent beyond the loaded window produces a dangling (null toRow) edge", () => {
  const commits = [commit("head", ["missing-parent"])];
  const layout = buildCommitGraph(commits);
  assert.equal(layout.edges.length, 1);
  assert.equal(layout.edges[0].toRow, null);
});

test("appending more history never changes already-rendered rows (stability)", () => {
  const first = [commit("c3", ["c2"]), commit("c2", ["c1"])];
  const appended = [...first, commit("c1", ["c0"]), commit("c0", [])];

  const before = buildCommitGraph(first);
  const after = buildCommitGraph(appended);

  assert.deepEqual(after.nodes.slice(0, 2), before.nodes.slice(0, 2));
  // c2's edge to c1 was dangling before c1 loaded, and now resolves to a real row --
  // the one legitimate change, not a jitter in anything already drawn.
  assert.equal(before.edges[1].toRow, null);
  assert.equal(after.edges[1].toRow, 2);
});

test("GIT-9.2: three pages laid out one at a time equal one pass over the concatenation", () => {
  // A merge whose two sides reconverge two pages later, so the page boundaries fall in the
  // middle of open lanes rather than between tidy independent chunks.
  const page1 = [commit("M", ["A", "B"]), commit("A", ["A2"]), commit("B", ["B2"])];
  const page2 = [commit("A2", ["X"]), commit("B2", ["X"])];
  const page3 = [commit("X", ["R"]), commit("R", [])];

  const chunked = [page1, page2, page3].reduce<GraphChunk | null>(
    (carried, page) => appendCommitGraph(carried, page),
    null,
  )!;
  const single = buildCommitGraph([...page1, ...page2, ...page3]);

  assert.deepEqual(chunked.layout, single);
});

test("GIT-9.2: a parent that arrives before its child across a page boundary lays out the same", () => {
  // The frontier walk's third ordering case: a limit can cut off the frontier tip a commit
  // is reachable from, so its parent is already on screen when it finally loads.
  const page1 = [commit("tip", ["fork"]), commit("fork", ["root"]), commit("root", [])];
  const page2 = [commit("late", ["fork"])];

  const chunked = appendCommitGraph(appendCommitGraph(null, page1), page2);
  const single = buildCommitGraph([...page1, ...page2]);
  assert.deepEqual(chunked.layout, single);

  // `late` sits at row 3 and its parent at row 1: the edge points back up the list.
  const upward = chunked.layout.edges.find((e) => e.fromRow === 3);
  assert.equal(upward?.toRow, 1);
  // No lane was waiting for `late`, so it opens one of its own -- a distinct color, whatever
  // index the freed lanes let it reuse.
  const colorOf = (hash: string) =>
    chunked.layout.nodes.find((n) => n.commit.fullHash === hash)?.color;
  assert.notEqual(colorOf("late"), colorOf("fork"));
});

test("GIT-9.2: resolving a dangling edge replaces it rather than mutating the drawn one", () => {
  const first = appendCommitGraph(null, [commit("c2", ["c1"])]);
  const drawn = first.layout.edges[0];
  const second = appendCommitGraph(first, [commit("c1", [])]);

  assert.equal(drawn.toRow, null, "the edge React was handed must not change underneath it");
  assert.equal(first.layout.edges[0], drawn, "nor the array it came in");
  assert.equal(second.layout.edges[0].toRow, 1);
  assert.notEqual(second.layout.edges[0], drawn, "the resolved edge is a new object");
  assert.notEqual(second.layout.edges, first.layout.edges);
});

test("GIT-9.2: a page of nothing leaves the layout it was given alone", () => {
  const built = appendCommitGraph(null, [commit("c1", [])]);
  const again = appendCommitGraph(built, []);
  assert.deepEqual(again.layout, built.layout);
});

/**
 * The gutter's width, and the overflow lane (GIT-9.3).
 *
 * The gutter was sized at `min(laneCount, 4)` lanes while the coordinate function kept
 * multiplying the raw lane out, so a fifth concurrent branch was painted past the SVG's own
 * width: the commits were listed with no dot and no connector. These pin both halves of the
 * fix -- the width follows what is on screen, and no lane can produce an x beyond it.
 */

const at = (lane: number) => ({ lane });
const between = (fromLane: number, toLane: number) => ({ fromLane, toLane });

test("GIT-9.3 the gutter is as wide as the lanes in view, up to the cap", () => {
  // One lane: the minimum, and never zero -- a zero-width gutter would let the first row's
  // text sit where the dots belong.
  assert.equal(gutterWidthFor([at(0)], []), 1 * GRAPH_LANE_WIDTH + 6);
  assert.equal(gutterWidthFor([], []), 1 * GRAPH_LANE_WIDTH + 6, "an empty graph still has one");

  // Four, which is where the old hard cap sat, and six, which it used to clip.
  assert.equal(gutterWidthFor([at(0), at(3)], []), 4 * GRAPH_LANE_WIDTH + 6);
  assert.equal(gutterWidthFor([at(0), at(5)], []), 6 * GRAPH_LANE_WIDTH + 6);

  // Beyond the cap the width stops growing: the lanes fold instead.
  assert.equal(gutterWidthFor([at(19)], []), MAX_GRAPH_LANES * GRAPH_LANE_WIDTH + 6);
  assert.equal(
    gutterWidthFor([at(MAX_GRAPH_LANES - 1)], []),
    gutterWidthFor([at(200)], []),
    "every lane past the cap shares the same drawn lane, so the width is the same",
  );
});

test("GIT-9.3 an edge's own lanes widen the gutter, not just the nodes'", () => {
  // An edge can reach a lane no visible *node* occupies -- a merge whose parent is below the
  // window is drawn to the window's bottom edge in its parent's lane. Sizing from nodes alone
  // would clip exactly those lines.
  assert.equal(gutterWidthFor([at(0)], [between(0, 4)]), 5 * GRAPH_LANE_WIDTH + 6);
  assert.equal(gutterWidthFor([at(0)], [between(7, 0)]), 8 * GRAPH_LANE_WIDTH + 6);
});

test("GIT-9.3 no lane is ever drawn outside the gutter it was sized for", () => {
  // The invariant the finding names, asserted directly rather than inferred: for any set of
  // lanes, every drawn centre plus the node radius is inside the width.
  const NODE_RADIUS = 3.5;
  for (const lanes of [[0], [0, 1, 2, 3], [0, 5], [0, 11], [0, 12], [0, 40], [99, 100]]) {
    const nodes = lanes.map(at);
    const width = gutterWidthFor(nodes, []);
    for (const lane of lanes) {
      const centre = graphDrawLane(lane) * GRAPH_LANE_WIDTH + GRAPH_LANE_WIDTH / 2;
      assert.ok(
        centre + NODE_RADIUS <= width,
        `lane ${lane} is drawn at ${centre} in a gutter ${width} wide`,
      );
      assert.ok(centre - NODE_RADIUS >= 0, `lane ${lane} is drawn at a negative x`);
    }
  }
});

test("GIT-9.3 only the lanes past the cap are marked as folded", () => {
  assert.equal(graphLaneOverflows(0), false);
  assert.equal(graphLaneOverflows(MAX_GRAPH_LANES - 2), false);
  // The last drawn lane is the overflow lane: it carries its own commits *and* everything
  // beyond, so it is marked whether or not anything was actually folded into it. Marking it
  // only when something folded would mean the mark appeared and disappeared as rows scrolled.
  assert.equal(graphLaneOverflows(MAX_GRAPH_LANES - 1), true);
  assert.equal(graphLaneOverflows(MAX_GRAPH_LANES + 50), true);
  // A negative lane is not a thing the layout produces, but it must not escape the gutter if
  // one ever arrives.
  assert.equal(graphDrawLane(-3), 0);
});
