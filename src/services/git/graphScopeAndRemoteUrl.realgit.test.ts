import assert from "node:assert/strict";
import test from "node:test";
import { realRepo } from "./testing/realGit.ts";
import { parseGraphLog } from "./parsers/log.ts";

/** Real Git, real `Repository`: graphLog's ref-scope parameter and remoteUrl(), added for the
 * graph's ref-scope picker and the commit hover card's "Open on GitHub" link. */

test("graphLog with no scope shows only HEAD's own history", async () => {
  const r = realRepo();
  try {
    r.git("commit", "--allow-empty", "-qm", "on main");
    r.git("switch", "-qc", "other");
    r.git("commit", "--allow-empty", "-qm", "on other");
    r.git("switch", "-q", "main");

    const commits = parseGraphLog(await r.repository.graphLog(0, 50));
    assert.deepEqual(
      commits.map((c) => c.subject),
      ["on main"],
    );
  } finally {
    r.dispose();
  }
});

test('graphLog({scope: "all"}) shows every branch\'s history', async () => {
  const r = realRepo();
  try {
    r.git("commit", "--allow-empty", "-qm", "on main");
    r.git("switch", "-qc", "other");
    r.git("commit", "--allow-empty", "-qm", "on other");
    r.git("switch", "-q", "main");

    const tips = await r.repository.scopeTips("all");
    const commits = parseGraphLog(await r.repository.graphLog(0, 50, tips, "all"));
    assert.deepEqual(commits.map((c) => c.subject).sort(), ["on main", "on other"].sort());
  } finally {
    r.dispose();
  }
});

test("graphLog(scope: <branch>) shows that branch's history instead of HEAD's", async () => {
  const r = realRepo();
  try {
    r.git("commit", "--allow-empty", "-qm", "on main");
    r.git("switch", "-qc", "other");
    r.git("commit", "--allow-empty", "-qm", "on other");
    r.git("switch", "-q", "main");

    const tips = await r.repository.scopeTips("other");
    assert.equal(tips.length, 1, "a branch scope is one tip");
    const commits = parseGraphLog(await r.repository.graphLog(0, 50, tips, "other"));
    assert.deepEqual(
      commits.map((c) => c.subject),
      ["on other", "on main"],
    );
  } finally {
    r.dispose();
  }
});

test("GIT-9: the tips a scope resolves to are the commits its pages are walked from", async () => {
  const r = realRepo();
  try {
    // An unborn branch has no tips, and `graphLog` then has no history to show.
    assert.deepEqual(await r.repository.scopeTips(), [], "an unborn HEAD resolves to nothing");
    assert.deepEqual(await r.repository.scopeTips("all"), []);

    r.git("commit", "--allow-empty", "-qm", "on main");
    r.git("switch", "-qc", "other");
    r.git("commit", "--allow-empty", "-qm", "on other");
    r.git("switch", "-q", "main");
    r.git("tag", "a-tag");

    const head = (await r.repository.scopeTips())[0]!;
    assert.match(head, /^[0-9a-f]{40}$/, "a full commit id, which is what pins the walk");
    const branch = (await r.repository.scopeTips("other"))[0]!;
    assert.notEqual(branch, head, "the branch's own tip, not HEAD's");

    const all = await r.repository.scopeTips("all");
    assert.ok(all.includes(head) && all.includes(branch), "every branch, and HEAD");
    assert.deepEqual([...all].sort(), all, "sorted, so the value does not depend on ref order");

    // A tag is a ref `--all` walks, so it is one of the tips too.
    r.git("switch", "-qc", "tagged");
    r.git("commit", "--allow-empty", "-qm", "only a tag points here");
    const tagged = (await r.repository.scopeTips("tagged"))[0]!;
    r.git("tag", "only-tag");
    r.git("switch", "-q", "main");
    r.git("branch", "-qD", "tagged");
    assert.ok(
      (await r.repository.scopeTips("all")).includes(tagged),
      "history reachable only from a tag is still in the scope",
    );

    // Walking from the ids gives the same history as the symbolic form it replaces.
    const byTips = parseGraphLog(
      await r.repository.graphLog(0, 50, await r.repository.scopeTips("all"), "all"),
    );
    const bySymbol = parseGraphLog(await r.repository.graphLog(0, 50, [], "all"));
    assert.deepEqual(byTips.map((c) => c.subject).sort(), bySymbol.map((c) => c.subject).sort());
  } finally {
    r.dispose();
  }
});

test("remoteUrl reads back exactly what addRemote configured", async () => {
  const r = realRepo();
  try {
    await r.repository.addRemote("origin", "https://example.com/owner/repo.git");
    assert.equal(await r.repository.remoteUrl("origin"), "https://example.com/owner/repo.git");
  } finally {
    r.dispose();
  }
});

test("refs lists local heads and remote-tracking refs, and leaves origin/HEAD out", async () => {
  // The scope picker asks a different question from everything else that wants a branch
  // list: "whose history do I want to see", for which `origin/main` is a real answer.
  const r = realRepo();
  try {
    r.git("commit", "--allow-empty", "-qm", "first");
    // A remote with real refs, without needing a network: clone this repo into another and
    // fetch back from it, so refs/remotes/origin/* genuinely exists.
    const other = realRepo();
    try {
      other.git("commit", "--allow-empty", "-qm", "theirs");
      other.git("switch", "-qc", "feature");
      other.git("commit", "--allow-empty", "-qm", "their feature");
      r.git("remote", "add", "origin", other.root);
      r.git("fetch", "-q", "origin");
      r.git("remote", "set-head", "origin", "-a");

      const { local, remote } = await r.repository.refs();
      assert.ok(remote.includes("origin/feature"), `expected origin/feature in ${remote}`);
      assert.ok(
        !remote.some((name: string) => name.endsWith("/HEAD")),
        `origin/HEAD is a pointer, not a branch to pick: ${remote}`,
      );
      // The local list is unaffected: the two are not interchangeable.
      assert.deepEqual(local, ["main"]);
    } finally {
      other.dispose();
    }
  } finally {
    r.dispose();
  }
});

test("graphLog can be scoped to a remote-tracking branch", async () => {
  const r = realRepo();
  try {
    r.git("commit", "--allow-empty", "-qm", "mine");
    const other = realRepo();
    try {
      other.git("commit", "--allow-empty", "-qm", "theirs");
      r.git("remote", "add", "origin", other.root);
      r.git("fetch", "-q", "origin");

      const tips = await r.repository.scopeTips("origin/main");
      const commits = parseGraphLog(await r.repository.graphLog(0, 50, tips, "origin/main"));
      assert.deepEqual(
        commits.map((c) => c.subject),
        ["theirs"],
        "the remote branch's history, not this worktree's",
      );
    } finally {
      other.dispose();
    }
  } finally {
    r.dispose();
  }
});
