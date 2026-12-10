import assert from "node:assert/strict";
import test from "node:test";
import { GraphLoader, GRAPH_PAGE_SIZE } from "./incremental.ts";
import type { Repository } from "../repository.ts";

/** A line in the graph log format: hash, no parents, minimal other fields. */
function line(hash: string, parents: string[] = []): string {
  return [
    hash,
    hash.slice(0, 7),
    parents.join(" "),
    "Author",
    "a@x.test",
    "d",
    "ago",
    hash,
    "",
  ].join("\x1f");
}

/**
 * A repository that answers with `pages` in order. `tips` is what `scopeTips` answers with,
 * one entry per call (the last entry repeats), which is how a test makes the history move
 * under the loader between two pages.
 */
function fakeRepository(pages: string[][], tips: string[][] = [["tip"]]): Repository {
  let call = 0;
  let asked = 0;
  return {
    graphLog: async (_skip: number, _limit: number) => {
      const page = pages[call] ?? [];
      call++;
      return page.join("\n");
    },
    scopeTips: async () => tips[Math.min(asked++, tips.length - 1)] ?? [],
    isShallow: async () => false,
  } as unknown as Repository;
}

test("loadMore accumulates pages and stops once a short page is returned", async () => {
  const fullPage = Array.from({ length: GRAPH_PAGE_SIZE }, (_, i) => line(`full-${i}`));
  const shortPage = [line("last")];
  const loader = new GraphLoader(fakeRepository([fullPage, shortPage]));

  await loader.loadMore();
  assert.equal(loader.getSnapshot().commits.length, GRAPH_PAGE_SIZE);
  assert.equal(loader.getSnapshot().hasMore, true);

  await loader.loadMore();
  assert.equal(loader.getSnapshot().commits.length, GRAPH_PAGE_SIZE + 1);
  assert.equal(loader.getSnapshot().hasMore, false);

  // hasMore is false; a further call must not fetch again.
  await loader.loadMore();
  assert.equal(loader.getSnapshot().commits.length, GRAPH_PAGE_SIZE + 1);
});

test("the layout is rebuilt after each page and notifies subscribers", async () => {
  // Pad the first page to a full GRAPH_PAGE_SIZE so `hasMore` stays true and a
  // second page is actually fetched (a short page is correctly treated as the end).
  const filler = Array.from({ length: GRAPH_PAGE_SIZE - 1 }, (_, i) => line(`filler-${i}`));
  const page1 = [...filler, line("a", ["b"])];
  const page2 = [line("b", [])];
  const loader = new GraphLoader(fakeRepository([page1, page2]));
  let notifications = 0;
  loader.subscribe(() => notifications++);

  await loader.loadMore();
  const edgeFromA = () =>
    loader.getSnapshot().layout.edges.find((e) => e.fromRow === GRAPH_PAGE_SIZE - 1);
  assert.equal(edgeFromA()?.toRow, null);
  assert.ok(notifications >= 1);

  await loader.loadMore();
  assert.equal(edgeFromA()?.toRow, GRAPH_PAGE_SIZE);
});

test("a failed page surfaces its error without crashing the loader", async () => {
  const loader = new GraphLoader({
    graphLog: async () => {
      throw new Error("Git: fatal: bad revision");
    },
    isShallow: async () => false,
  } as unknown as Repository);
  await loader.loadMore();
  assert.match(loader.getSnapshot().notice, /bad revision/);
  assert.equal(loader.getSnapshot().loading, false);
});

test("reset reloads from the top, replacing what was previously loaded", async () => {
  const loader = new GraphLoader(fakeRepository([[line("old")], [line("new-head", ["old"])]]));
  await loader.loadMore();
  assert.deepEqual(
    loader.getSnapshot().commits.map((c) => c.fullHash),
    ["old"],
  );

  await loader.reset();
  assert.deepEqual(
    loader.getSnapshot().commits.map((c) => c.fullHash),
    ["new-head"],
  );
});

test("reset racing an in-flight loadMore discards the stale page instead of corrupting the list", async () => {
  const firstPage = Array.from({ length: GRAPH_PAGE_SIZE }, (_, i) => line(`stale-${i}`));
  let resolveFirstFetch!: () => void;
  let call = 0;
  const repository = {
    graphLog: async (_skip: number, _limit: number) => {
      call++;
      if (call === 1) {
        // Block the first loadMore() mid-flight, exactly where reset() can interleave.
        await new Promise<void>((resolve) => (resolveFirstFetch = resolve));
        return firstPage.join("\n");
      }
      return [line("fresh-head")].join("\n");
    },
    isShallow: async () => false,
  } as unknown as Repository;
  const loader = new GraphLoader(repository);

  const stalePending = loader.loadMore();
  // The page request is made after the scope's tips are resolved, so let that happen first:
  // the point of the test is a reset arriving while the fetch is in flight.
  await new Promise((resolve) => setImmediate(resolve));
  const resetPending = loader.reset();
  resolveFirstFetch();
  await Promise.all([stalePending, resetPending]);

  // The stale page (fetched with a since-invalidated skip=0) must not have been
  // appended onto the snapshot reset() already cleared.
  assert.deepEqual(
    loader.getSnapshot().commits.map((c) => c.fullHash),
    ["fresh-head"],
  );
});

test("isShallow is checked once, on the first page, and never re-queried on later pages or resets", async () => {
  const fullPage = Array.from({ length: GRAPH_PAGE_SIZE }, (_, i) => line(`full-${i}`));
  const shortPage = [line("last")];
  let shallowCalls = 0;
  let call = 0;
  const repository = {
    graphLog: async () => {
      const page = [fullPage, shortPage, shortPage][call] ?? [];
      call++;
      return page.join("\n");
    },
    isShallow: async () => {
      shallowCalls++;
      return true;
    },
  } as unknown as Repository;
  const loader = new GraphLoader(repository);

  await loader.loadMore();
  assert.equal(loader.getSnapshot().shallow, true);
  assert.equal(shallowCalls, 1);

  await loader.loadMore();
  assert.equal(shallowCalls, 1, "a later page must not re-check shallow-ness");

  await loader.reset();
  assert.equal(
    loader.getSnapshot().shallow,
    true,
    "shallow-ness must survive a reset, not revert to the default",
  );
  assert.equal(shallowCalls, 1, "a reset must not re-check shallow-ness either");
});

test("a first load superseded by reset() does not lose the shallow answer", async () => {
  let releaseFirst: (() => void) | undefined;
  let logCalls = 0;
  let shallowCalls = 0;
  const repository = {
    graphLog: async () => {
      logCalls++;
      // Only the first call is held open, so reset() lands while it is in flight.
      if (logCalls === 1) await new Promise<void>((resolve) => (releaseFirst = resolve));
      return [line("a")].join("\n");
    },
    isShallow: async () => {
      shallowCalls++;
      return true;
    },
  } as unknown as Repository;
  const loader = new GraphLoader(repository);

  const first = loader.loadMore();
  await new Promise((resolve) => setImmediate(resolve));
  await loader.reset(); // e.g. a `git-changed` HEAD event arriving during startup
  releaseFirst?.();
  await first;

  assert.equal(loader.getSnapshot().shallow, true, "a shallow clone must still be reported");
  assert.equal(shallowCalls, 2, "the discarded first load's answer must not count as checked");

  await loader.reset();
  assert.equal(loader.getSnapshot().shallow, true);
  assert.equal(shallowCalls, 2, "once answered, later pages and resets do not ask again");
});

test("a failing isShallow() neither fails the page nor stops a later retry", async () => {
  let shallowCalls = 0;
  const repository = {
    graphLog: async () => [line("a")].join("\n"),
    isShallow: async () => {
      shallowCalls++;
      if (shallowCalls === 1) throw new Error("rev-parse failed");
      return true;
    },
  } as unknown as Repository;
  const loader = new GraphLoader(repository);

  await loader.loadMore();
  assert.equal(loader.getSnapshot().commits.length, 1, "history still shows");
  assert.equal(loader.getSnapshot().notice, "", "no error is shown for the failed check");
  assert.equal(loader.getSnapshot().shallow, false, "unknown, so the default");

  await loader.reset();
  assert.equal(loader.getSnapshot().shallow, true, "the retry on the next load got the answer");
});

test("GIT-9: a page walks from the tips the first page was asked for", async () => {
  const asked: { skip: number; tips: readonly string[] }[] = [];
  const page = (n: number) => Array.from({ length: GRAPH_PAGE_SIZE }, (_, i) => line(`c${n}-${i}`));
  const repository = {
    graphLog: async (skip: number, _limit: number, tips: readonly string[]) => {
      asked.push({ skip, tips: [...tips] });
      return page(asked.length).join("\n");
    },
    scopeTips: async () => ["aaa", "bbb"],
    isShallow: async () => false,
  } as unknown as Repository;
  const loader = new GraphLoader(repository);

  await loader.loadMore();
  await loader.loadMore();
  assert.deepEqual(
    asked.map((a) => a.skip),
    [0, GRAPH_PAGE_SIZE],
  );
  assert.deepEqual(asked[1]!.tips, ["aaa", "bbb"], "the second page walks from the same commits");
  const commits = loader.getSnapshot().commits;
  assert.equal(commits.length, 2 * GRAPH_PAGE_SIZE);
  assert.equal(new Set(commits.map((c) => c.fullHash)).size, commits.length, "no hash twice");
});

test("GIT-9: a history that moved restarts the loader instead of appending to a stale list", async () => {
  const first = Array.from({ length: GRAPH_PAGE_SIZE }, (_, i) => line(`before-${i}`));
  const reloaded = [line("after-the-fetch")];
  // Page one, then the tips move (a fetch landed): the next page is never asked for, so the
  // second answer the repository gives is the reload's own first page.
  const loader = new GraphLoader(fakeRepository([first, reloaded], [["old"], ["new"]]));

  await loader.loadMore();
  assert.equal(loader.getSnapshot().commits.length, GRAPH_PAGE_SIZE);

  await loader.loadMore();
  const commits = loader.getSnapshot().commits;
  assert.deepEqual(
    commits.map((c) => c.fullHash),
    ["after-the-fetch"],
    "the second page was never appended to a list it does not belong to",
  );
  assert.equal(loader.getSnapshot().notice, "", "a restart is not an error to report");
});

test("GIT-9: a page that overlaps the one before it adds only what is new", async () => {
  const first = Array.from({ length: GRAPH_PAGE_SIZE }, (_, i) => line(`c-${i}`));
  // Ten commits the loader already has, then ten it does not.
  const overlapping = [
    ...first.slice(GRAPH_PAGE_SIZE - 10),
    ...Array.from({ length: 10 }, (_, i) => line(`new-${i}`)),
  ];
  const loader = new GraphLoader(fakeRepository([first, overlapping]));

  await loader.loadMore();
  await loader.loadMore();
  const commits = loader.getSnapshot().commits;
  assert.equal(commits.length, GRAPH_PAGE_SIZE + 10, "the ten duplicates were dropped");
  assert.equal(new Set(commits.map((c) => c.fullHash)).size, commits.length);
  assert.equal(
    commits[GRAPH_PAGE_SIZE - 10]!.fullHash,
    `c-${GRAPH_PAGE_SIZE - 10}`,
    "the row already on screen is the one that stayed",
  );
});

test("GIT-9: a page of nothing but commits already loaded ends the paging", async () => {
  const first = Array.from({ length: GRAPH_PAGE_SIZE }, (_, i) => line(`c-${i}`));
  const loader = new GraphLoader(fakeRepository([first, first]));

  await loader.loadMore();
  assert.equal(loader.getSnapshot().hasMore, true);
  await loader.loadMore();
  assert.equal(loader.getSnapshot().commits.length, GRAPH_PAGE_SIZE);
  assert.equal(
    loader.getSnapshot().hasMore,
    false,
    "asking again could only return the same commits",
  );
});

test("GIT-9: tips that cannot be resolved leave the walk as it was", async () => {
  const asked: { tips: readonly string[]; scope?: string }[] = [];
  const repository = {
    graphLog: async (_skip: number, _limit: number, tips: readonly string[], scope?: string) => {
      asked.push({ tips: [...tips], scope });
      return [line("a")].join("\n");
    },
    scopeTips: async () => {
      throw new Error("rev-parse failed");
    },
    isShallow: async () => false,
  } as unknown as Repository;
  const loader = new GraphLoader(repository);
  await loader.setScope("all");

  assert.equal(loader.getSnapshot().commits.length, 1, "the history still shows");
  assert.equal(loader.getSnapshot().notice, "", "and no error is reported for the check");
  assert.deepEqual(asked.at(-1), { tips: [], scope: "all" }, "the symbolic scope, as before");
});

test("dispose stops further notifications", async () => {
  const loader = new GraphLoader(fakeRepository([[line("a")]]));
  let notifications = 0;
  loader.subscribe(() => notifications++);
  loader.dispose();
  await loader.loadMore();
  assert.equal(notifications, 0);
});

test("a repository with no commits yet loads as an empty history, not an error", async () => {
  // Exactly what git prints for `git log` on a freshly created repository.
  const unborn = {
    graphLog: async () => {
      throw new Error("fatal: your current branch 'main' does not have any commits yet");
    },
    isShallow: async () => false,
  } as unknown as Repository;
  const loader = new GraphLoader(unborn);
  await loader.loadMore();
  const snapshot = loader.getSnapshot();
  assert.equal(snapshot.notice, "", "no raw git error is shown for an empty repository");
  assert.equal(snapshot.hasMore, false, "there is nothing more to page through");
  assert.equal(snapshot.loading, false);
  assert.equal(snapshot.commits.length, 0);
});

test("a real git failure is still shown, and does not pretend the history ended", async () => {
  const broken = {
    graphLog: async () => {
      throw new Error("fatal: not a git repository");
    },
    isShallow: async () => false,
  } as unknown as Repository;
  const loader = new GraphLoader(broken);
  await loader.loadMore();
  assert.match(loader.getSnapshot().notice, /not a git repository/);
  assert.equal(loader.getSnapshot().hasMore, true);
});
