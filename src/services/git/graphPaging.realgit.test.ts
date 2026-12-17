import assert from "node:assert/strict";
import test from "node:test";
import { git, gitStdin, nativeCalls, realRepo } from "./testing/realGit.ts";
import { GitRegistry } from "./registry.ts";
import { Repository as Repo } from "./repository.ts";
import type { RealRepo } from "./testing/realGit.ts";
import { GRAPH_PAGE_SIZE, GraphLoader, MAX_GRAPH_TIPS } from "./graph/incremental.ts";
import { buildCommitGraph } from "./graph/model.ts";
import type { GraphLayout } from "./graph/model.ts";
import type { Repository } from "./repository.ts";

/**
 * Real Git, real `Repository`, a history too deep to load in one page: what the frontier walk
 * in `graph/incremental.ts` costs per page, and that paging through to the end neither loses a
 * commit nor shows one twice (GIT-9.2).
 *
 * Cost is measured in commits -- what each walk was asked to produce plus the number of
 * starting points it was given -- and never in elapsed time, which on a shared CI runner says
 * more about the runner than about the walk.
 */

interface Commit {
  mark: number;
  ref: string;
  /** Committer timestamp. Topological order breaks its ties by date, so these are the knob
   * that decides which line of history a multi-tip walk drains first. */
  when: number;
  /** Marks, first parent first. Empty for a root. */
  parents: number[];
  message: string;
}

/**
 * Writes `commits` into the fixture with one `git fast-import`. Thousands of
 * `git commit --allow-empty` processes take minutes on Windows; this takes a moment, and the
 * commits it produces are ordinary commits with no grafts or replacements.
 */
function importHistory(r: RealRepo, commits: Commit[]): void {
  const stream: string[] = [];
  for (const commit of commits) {
    stream.push(`commit ${commit.ref}\n`);
    stream.push(`mark :${commit.mark}\n`);
    stream.push(`committer Tester <t@example.com> ${commit.when} +0000\n`);
    stream.push(`data ${Buffer.byteLength(commit.message)}\n${commit.message}\n`);
    const [first, ...rest] = commit.parents;
    if (first !== undefined) stream.push(`from :${first}\n`);
    for (const parent of rest) stream.push(`merge :${parent}\n`);
    stream.push("\n");
  }
  stream.push("done\n");
  gitStdin(r.root, stream.join(""), "fast-import", "--quiet", "--done");
}

interface Walk {
  limit: number;
  tips: string[];
  /** Commits this walk actually produced. */
  produced: number;
  /** The argv production code handed to Git. */
  argv: string[];
}

/** The fixture's own `Repository`, with every `graphLog` walk recorded on the way through. */
function recording(r: RealRepo, walks: Walk[]): Repository {
  return {
    graphLog: async (limit: number, tips: readonly string[] = [], scope?: "all" | string) => {
      const before = nativeCalls.length;
      const raw = await r.repository.graphLog(limit, tips, scope);
      const call = nativeCalls.slice(before).find((entry) => entry.command === "git_exec");
      walks.push({
        limit,
        tips: [...tips],
        produced: raw.split("\n").filter(Boolean).length,
        argv: (call?.args.args as string[] | undefined) ?? [],
      });
      return raw;
    },
    scopeTips: (scope?: "all" | string) => r.repository.scopeTips(scope),
    isShallow: () => r.repository.isShallow(),
  } as unknown as Repository;
}

/** What one page cost: the commits the walk produced plus the starting points it was given. */
const cost = (walk: Walk) => walk.produced + walk.tips.length;

/** The property the graph depends on: a page never moves a row that is already drawn. */
function assertRowsNeverMoved(layouts: readonly GraphLayout[]): void {
  for (let page = 1; page < layouts.length; page++) {
    const before = layouts[page - 1]!;
    assert.deepEqual(
      layouts[page]!.nodes.slice(0, before.nodes.length),
      before.nodes,
      `page ${page} moved a row that was already drawn`,
    );
  }
}

test("GIT-9.2: ten pages of a long history each cost one page, not their own depth", async () => {
  const r = realRepo();
  try {
    const depth = 5000;
    importHistory(
      r,
      Array.from({ length: depth }, (_, i) => ({
        mark: i + 1,
        ref: "refs/heads/main",
        when: 1_700_000_000 + i,
        parents: i === 0 ? [] : [i],
        message: `commit ${i + 1}`,
      })),
    );
    r.git("reset", "-q", "--hard", "main");

    const walks: Walk[] = [];
    const loader = new GraphLoader(recording(r, walks));
    for (let page = 0; page < 10; page++) await loader.loadMore();

    assert.equal(walks.length, 10, "ten pages, ten walks");
    for (const [page, walk] of walks.entries()) {
      const at = `page ${page + 1}`;
      assert.equal(walk.limit, GRAPH_PAGE_SIZE, `${at} asked for one page's worth`);
      assert.equal(walk.produced, GRAPH_PAGE_SIZE, `${at} got one page's worth`);
      assert.equal(walk.tips.length, 1, `${at} walked from one commit`);
      assert.ok(!walk.argv.includes("--skip"), `${at} named no offset`);
      assert.deepEqual(walk.argv.slice(0, 5), [
        "log",
        "--topo-order",
        "--decorate=full",
        "-n",
        String(GRAPH_PAGE_SIZE),
      ]);
    }
    // The point of the issue, as a number: the tenth page is the same size of job as the
    // first. Under `--skip` the tenth walk had to order 3,000 commits to emit 300.
    assert.equal(cost(walks[9]!), cost(walks[0]!));
    assert.equal(cost(walks[0]!), GRAPH_PAGE_SIZE + 1);

    // And the ten pages are the newest 3,000 commits, in Git's own order, once each.
    const expected = r
      .git("rev-list", "--topo-order", "-n", String(10 * GRAPH_PAGE_SIZE), "HEAD")
      .split("\n")
      .filter(Boolean);
    assert.deepEqual(
      loader.getSnapshot().commits.map((commit) => commit.fullHash),
      expected,
    );
    assert.equal(loader.getSnapshot().hasMore, true, `${depth} commits is more than ten pages`);
  } finally {
    r.dispose();
  }
});

test("GIT-9.2: a merge-heavy history pages to the end without losing or repeating a commit", async () => {
  const r = realRepo();
  try {
    // A trunk of 900 commits, every tenth of them a merge of its own two-commit side branch,
    // so the walk is never down to a single open lane. Then a branch forked a long way back
    // whose commits are all older than anything on the trunk: topological order breaks ties by
    // date, so the trunk drains first and the fork's commits arrive only once the trunk's
    // frontier is exhausted -- long after the commit they fork from was already shown. That is
    // the parent-before-child case a multi-tip walk at a limit produces.
    const trunkLength = 900;
    const commits: Commit[] = [];
    const trunk: number[] = [];
    let mark = 0;
    for (let i = 0; i < trunkLength; i++) {
      const when = 1_700_000_000 + i * 100;
      const base = i === 0 ? [] : [trunk[i - 1]!];
      const parents = [...base];
      if (i > 0 && i % 10 === 0) {
        // Two commits off to the side, then a merge of them back into the trunk.
        const sideA = ++mark;
        commits.push({
          mark: sideA,
          ref: `refs/heads/side-${i}`,
          when: when - 50,
          parents: [...base],
          message: `side ${i} a`,
        });
        const sideB = ++mark;
        commits.push({
          mark: sideB,
          ref: `refs/heads/side-${i}`,
          when: when - 25,
          parents: [sideA],
          message: `side ${i} b`,
        });
        parents.push(sideB);
      }
      const trunkMark = ++mark;
      commits.push({
        mark: trunkMark,
        ref: "refs/heads/main",
        when,
        parents,
        message: `trunk ${i}`,
      });
      trunk.push(trunkMark);
    }
    const forkFrom = trunk[99]!;
    for (let j = 0; j < 400; j++) {
      commits.push({
        mark: ++mark,
        ref: "refs/heads/ancient",
        when: 1_600_000_000 + j,
        parents: [j === 0 ? forkFrom : mark - 1],
        message: `ancient ${j}`,
      });
    }
    importHistory(r, commits);
    // The side branches were only a way to build merges; the refs would otherwise make the
    // scope's tip list say more about the fixture than about the history.
    for (let i = 10; i < trunkLength; i += 10) r.git("branch", "-qD", `side-${i}`);
    r.git("reset", "-q", "--hard", "main");

    const walks: Walk[] = [];
    const loader = new GraphLoader(recording(r, walks));
    await loader.setScope("all");
    const layouts: GraphLayout[] = [loader.getSnapshot().layout];
    while (loader.getSnapshot().hasMore) {
      await loader.loadMore();
      layouts.push(loader.getSnapshot().layout);
      assert.ok(layouts.length < 50, "paging must terminate");
    }

    // Nothing lost and nothing twice: exactly the repository's commits, exactly once each.
    const loaded = loader.getSnapshot().commits.map((commit) => commit.fullHash);
    assert.equal(new Set(loaded).size, loaded.length, "no commit shown twice");
    assert.deepEqual(
      [...loaded].sort(),
      r.git("rev-list", "--all").split("\n").filter(Boolean).sort(),
      "and every commit in the repository shown once",
    );

    // Every page still cost about a page: the walk's starting points are the open lanes, which
    // a merge-heavy history widens but does not deepen.
    for (const [page, walk] of walks.entries()) {
      assert.equal(walk.limit, GRAPH_PAGE_SIZE, `page ${page + 1} asked for one page's worth`);
      assert.ok(!walk.argv.includes("--skip"), `page ${page + 1} named no offset`);
      assert.ok(
        cost(walk) <= GRAPH_PAGE_SIZE + 16,
        `page ${page + 1} cost ${cost(walk)} commits, which is not a page`,
      );
    }

    assertRowsNeverMoved(layouts);
    assert.deepEqual(
      loader.getSnapshot().layout,
      buildCommitGraph(loader.getSnapshot().commits),
      "the pages built one at a time agree with one pass over the whole list",
    );
  } finally {
    r.dispose();
  }
});

test("GIT-9.2: a frontier too wide to name loads a commit after its own parent", async () => {
  const r = realRepo();
  try {
    // One root with seven hundred children, each its own branch tip -- far more open lanes
    // than one walk may name on a command line, which is the shape that produces the
    // parent-before-child case. The children are the newest commits in the repository, so
    // topological order shows all of them before the root they share.
    const children = 700;
    const commits: Commit[] = [
      { mark: 1, ref: "refs/heads/main", when: 1_700_000_000, parents: [], message: "root" },
      ...Array.from({ length: children }, (_, i) => ({
        mark: 2 + i,
        ref: `refs/heads/b${i}`,
        when: 1_700_001_000 + i,
        parents: [1],
        message: `child ${i}`,
      })),
    ];
    importHistory(r, commits);
    r.git("reset", "-q", "--hard", "main");

    const walks: Walk[] = [];
    const loader = new GraphLoader(recording(r, walks));
    await loader.setScope("all");
    const layouts: GraphLayout[] = [loader.getSnapshot().layout];
    while (loader.getSnapshot().hasMore) {
      await loader.loadMore();
      layouts.push(loader.getSnapshot().layout);
      assert.ok(layouts.length < 20, "paging must terminate");
    }

    // The scope has more tips than may be named, so the first page falls back to the symbolic
    // walk -- and the pages after it still reach every ref it could not name.
    assert.ok(walks[0]!.argv.includes("--all"), "the first page walked the refs symbolically");
    assert.deepEqual(walks[0]!.tips, []);
    for (const [page, walk] of walks.entries()) {
      assert.ok(
        walk.tips.length <= MAX_GRAPH_TIPS,
        `page ${page + 1} named ${walk.tips.length} starting points`,
      );
      assert.ok(!walk.argv.includes("--skip"), `page ${page + 1} named no offset`);
      assert.ok(cost(walk) <= GRAPH_PAGE_SIZE + MAX_GRAPH_TIPS, `page ${page + 1} cost a page`);
    }
    assert.equal(walks[1]!.tips.length, MAX_GRAPH_TIPS, "the second page named a capped slice");

    const loaded = loader.getSnapshot().commits.map((commit) => commit.fullHash);
    assert.equal(loaded.length, 1 + children, "every commit, once");
    assert.deepEqual(
      [...loaded].sort(),
      r.git("rev-list", "--all").split("\n").filter(Boolean).sort(),
    );

    // The case this fixture exists for. The page that named a capped slice of the frontier
    // counted only the children it had been given, so it emitted the root once those were
    // shown -- and the children left over loaded below the parent they point at.
    const root = r.git("rev-parse", "main").trim();
    const rootRow = loaded.indexOf(root);
    assert.ok(rootRow > 0 && rootRow < loaded.length - 1, "the root landed mid-list");
    const layout = loader.getSnapshot().layout;
    const upward = layout.edges.filter((edge) => edge.toRow !== null && edge.toRow < edge.fromRow);
    assert.ok(upward.length > 0, "the fixture is meant to load a parent before a child of it");
    for (const edge of upward) {
      const child = layout.nodes[edge.fromRow]!;
      assert.equal(edge.toRow, rootRow);
      assert.deepEqual(child.commit.parents, [root], "an upward edge joins a child to a parent");
    }

    // And it costs the graph nothing: no row that was drawn moved, and the layout the pages
    // built is the layout one pass over the same list produces.
    assertRowsNeverMoved(layouts);
    assert.deepEqual(layout, buildCommitGraph(loader.getSnapshot().commits));
  } finally {
    r.dispose();
  }
});

test("GIT-9.2: an annotated tag among the scope's tips does not keep the paging open", async () => {
  const r = realRepo();
  try {
    // `scopeTips` reports a ref's own object id, which for an annotated tag is the id of the
    // tag object -- not a commit, and so never a commit any walk emits. It is seeded into the
    // frontier like every other tip, and has to leave it again or the view would offer to load
    // more history for ever.
    importHistory(
      r,
      Array.from({ length: 3 }, (_, i) => ({
        mark: i + 1,
        ref: "refs/heads/main",
        when: 1_700_000_000 + i,
        parents: i === 0 ? [] : [i],
        message: `commit ${i + 1}`,
      })),
    );
    r.git("reset", "-q", "--hard", "main");
    r.git("tag", "-a", "-m", "release", "v1", "main");
    const tips = await r.repository.scopeTips("all");
    const tag = r.git("rev-parse", "v1").trim();
    assert.ok(tips.includes(tag), "the fixture depends on the tag object's id being a tip");

    const walks: Walk[] = [];
    const loader = new GraphLoader(recording(r, walks));
    await loader.setScope("all");
    let pages = 0;
    while (loader.getSnapshot().hasMore) {
      await loader.loadMore();
      assert.ok(++pages < 10, "paging must terminate even with a tip no walk can emit");
    }
    assert.deepEqual(
      loader.getSnapshot().commits.map((commit) => commit.subject),
      ["commit 3", "commit 2", "commit 1"],
    );
    assert.equal(loader.getSnapshot().notice, "");
  } finally {
    r.dispose();
  }
});

/**
 * GIT-13.2: shallow-ness read from a real shallow clone, not from a mocked `rev-parse`.
 *
 * `tests/ui/commit-graph.spec.ts` has two scenarios for the incomplete-history notice, and both
 * serve `--is-shallow-repository` from a boolean in the scenario object. That tests the notice,
 * which is a view question and belongs there. What it cannot test is the half underneath: that a
 * clone Git itself truncated is the one Yavin calls truncated. A clone is what this makes.
 *
 * It matters because the two states are not symmetrical. A full clone that paged to its end has
 * really reached the first commit; a shallow one has reached the grafted boundary and has no way
 * to say so except this flag, so getting it wrong presents a cut-off history as a complete one.
 */
test("GIT-13.2: a real shallow clone reports shallow, and a full clone does not", async () => {
  const r = realRepo();
  try {
    for (let n = 1; n <= 6; n++) r.git("commit", "--allow-empty", "-qm", `commit ${n}`);

    // `--depth` needs a transport, not a plain path copy: `file://` is the local one.
    const clonePath = `${r.root}-shallow`;
    git(r.root, "clone", "-q", "--depth", "2", `file://${r.root.replace(/\\/g, "/")}`, clonePath);

    // Register the clone the way the app does, through the real open path.
    const registry = new GitRegistry({ storageKey: null });
    const opened = await registry.open(clonePath);
    assert.ok(opened, "the clone opened");

    const clone = new Repo(opened.repoId, opened.root);
    assert.equal(await clone.isShallow(), true, "the clone Git truncated is reported truncated");
    assert.equal(await r.repository.isShallow(), false, "and the full fixture is not");

    // The flag is not cosmetic: the clone really does hold less history than the original.
    const deep = (await r.repository.graphLog(50)).split("\n").filter(Boolean).length;
    const shallow = (await clone.graphLog(50)).split("\n").filter(Boolean).length;
    assert.equal(deep, 6);
    assert.equal(shallow, 2, "two commits, which is the depth that was asked for");
    assert.ok(shallow < deep, "so paging to its end is a boundary, not the first commit");
  } finally {
    r.dispose();
  }
});

/**
 * GIT-13.2: and the loader puts that answer in the snapshot the view reads, asked once.
 */
test("GIT-13.2: the graph loader reports a real clone's shallow-ness, and asks Git once", async () => {
  const r = realRepo();
  try {
    for (let n = 1; n <= 6; n++) r.git("commit", "--allow-empty", "-qm", `commit ${n}`);
    const clonePath = `${r.root}-shallow-loader`;
    git(r.root, "clone", "-q", "--depth", "2", `file://${r.root.replace(/\\/g, "/")}`, clonePath);
    const registry = new GitRegistry({ storageKey: null });
    const opened = await registry.open(clonePath);
    assert.ok(opened);
    const clone = new Repo(opened.repoId, opened.root);

    let asked = 0;
    const counting = {
      graphLog: (limit: number, tips: readonly string[] = [], scope?: "all" | string) =>
        clone.graphLog(limit, tips, scope),
      scopeTips: (scope?: "all" | string) => clone.scopeTips(scope),
      isShallow: () => {
        asked++;
        return clone.isShallow();
      },
    } as unknown as Repository;

    const loader = new GraphLoader(counting);
    // `setScope("auto")` would be a no-op -- "auto" is already the scope -- so the first page is
    // asked for directly, which is what the view's own first render does.
    await loader.loadMore();
    assert.equal(loader.getSnapshot().shallow, true, "the snapshot says the history is truncated");
    assert.equal(asked, 1, "asked once, on the first page");
    assert.equal(loader.getSnapshot().commits.length, 2, "and the clone's two commits are loaded");

    // Paging to the end does not ask again, and does not forget.
    let pages = 0;
    while (loader.getSnapshot().hasMore) {
      await loader.loadMore();
      assert.ok(++pages < 10, "paging must terminate");
    }
    assert.equal(loader.getSnapshot().shallow, true, "still truncated at the end of the history");
    assert.equal(asked, 1, "and Git was not asked a second time");
  } finally {
    r.dispose();
  }
});
