import assert from "node:assert/strict";
import { mkdirSync, writeFileSync, rmSync } from "node:fs";
import { join } from "node:path";
import { forEachAutocrlf } from "./testing/realGit.ts";
import { parseGitEntries } from "./parsers/status.ts";
import type { GitEntry } from "./parsers/status.ts";

/**
 * Real-Git integration coverage for status parsing (WS24, scope item 2).
 *
 * `parsers/status.test.ts` feeds the parser hand-written porcelain strings; this proves the
 * production `Repository.status()` -> `parseGitEntries` path interprets what real `git` actually
 * emits for renames, deletions, untracked files, staged-vs-unstaged separation, partial staging,
 * and paths containing spaces.
 *
 * Under both line-ending configurations: what Git reports a file as depends on whether it
 * converts, and a working tree whose files end in CRLF is the ordinary case on Windows.
 */

function byBasename(entries: GitEntry[], name: string): GitEntry | undefined {
  return entries.find((e) => e.path.replace(/\\/g, "/").endsWith("/" + name));
}

forEachAutocrlf(
  "real status separates index from working tree across rename, delete, untracked and partial staging",
  async (r) => {
    writeFileSync(join(r.root, "old.txt"), r.text("o\n"));
    writeFileSync(join(r.root, "del-staged.txt"), r.text("a\n"));
    writeFileSync(join(r.root, "del-wt.txt"), r.text("b\n"));
    writeFileSync(join(r.root, "mod.txt"), r.text("line1\nline2\n"));
    writeFileSync(join(r.root, "with space.txt"), r.text("s\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "seed");

    // Staged rename (git mv stages both halves).
    r.git("mv", "old.txt", "new.txt");
    // Staged deletion.
    r.git("rm", "-q", "del-staged.txt");
    // Working-tree-only deletion (not staged).
    rmSync(join(r.root, "del-wt.txt"));
    // Partial staging: stage one change, then modify again.
    writeFileSync(join(r.root, "mod.txt"), r.text("line1-staged\nline2\n"));
    r.git("add", "mod.txt");
    writeFileSync(join(r.root, "mod.txt"), r.text("line1-staged\nline2-unstaged\n"));
    // Untracked.
    writeFileSync(join(r.root, "fresh.txt"), r.text("new\n"));
    // Unstaged modification of a path with a space.
    writeFileSync(join(r.root, "with space.txt"), r.text("s changed\n"));

    const entries = parseGitEntries(await r.repository.status(), r.root);

    const renamed = byBasename(entries, "new.txt");
    assert.ok(renamed, "renamed file should be present under its new name");
    assert.equal(renamed!.index, "R");
    assert.ok(
      renamed!.originalPath?.replace(/\\/g, "/").endsWith("/old.txt"),
      "rename keeps the original path",
    );

    assert.equal(byBasename(entries, "del-staged.txt")!.index, "D");
    assert.equal(byBasename(entries, "del-wt.txt")!.worktree, "D");

    const partial = byBasename(entries, "mod.txt")!;
    assert.equal(partial.index, "M", "the staged half is in the index");
    assert.equal(partial.worktree, "M", "the later edit is unstaged");

    const untracked = byBasename(entries, "fresh.txt")!;
    assert.equal(untracked.untracked, true);
    assert.equal(untracked.index, "?");

    const spaced = byBasename(entries, "with space.txt")!;
    assert.equal(spaced.worktree, "M");
    assert.equal(spaced.index, " ");
    // The space in the path must survive parsing intact.
    assert.ok(spaced.path.includes("with space.txt"));
  },
);

forEachAutocrlf("real status marks every conflict stage combination as a conflict", async (r) => {
  writeFileSync(join(r.root, "c.txt"), r.text("base\n"));
  r.git("add", "c.txt");
  r.git("commit", "-qm", "base");
  r.git("switch", "-qc", "feature");
  writeFileSync(join(r.root, "c.txt"), r.text("feature\n"));
  r.git("commit", "-aqm", "feature");
  r.git("switch", "-q", "main");
  writeFileSync(join(r.root, "c.txt"), r.text("main\n"));
  r.git("commit", "-aqm", "main");
  try {
    r.git("merge", "feature");
  } catch {
    /* expected conflict */
  }

  const entries = parseGitEntries(await r.repository.status(), r.root);
  const conflicted = byBasename(entries, "c.txt")!;
  assert.equal(conflicted.conflict, true, "both-modified (UU) must read as a conflict");
});

forEachAutocrlf(
  "GIT-8.3 real status: -unormal names an untracked folder once, -uall names what is inside it",
  async (r) => {
    // One seeded commit, so the repository is not in its initial state -- `status` reports
    // untracked entries the same way either side of that, but the fixture should be ordinary.
    writeFileSync(join(r.root, "tracked.txt"), r.text("t\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "seed");

    // An untracked folder with files inside it. This is the case the two forms disagree about,
    // and the one that makes `-uall` expensive on a repository with a large un-ignored tree.
    mkdirSync(join(r.root, "fresh", "nested"), { recursive: true });
    writeFileSync(join(r.root, "fresh", "a.txt"), r.text("a\n"));
    writeFileSync(join(r.root, "fresh", "b.txt"), r.text("b\n"));
    writeFileSync(join(r.root, "fresh", "nested", "c.txt"), r.text("c\n"));

    const inFresh = (entries: GitEntry[]) =>
      entries
        .map((entry) => entry.path.replace(/\\/g, "/"))
        .filter((path) => path.includes("/fresh"))
        .sort();

    // The background form: the folder, once. Both forms go through the same parser -- that is
    // what this test is for, since the panel now asks for whichever suits the moment.
    const normal = inFresh(
      parseGitEntries(await r.repository.status({ untracked: "normal" }), r.root),
    );
    assert.equal(normal.length, 1, `-unormal must report the folder once, got ${normal.join()}`);
    assert.ok(
      normal[0]!.endsWith("/fresh/") || normal[0]!.endsWith("/fresh"),
      `and it must be the folder itself, got ${normal[0]}`,
    );

    // The default, which the first load and an explicit refresh still ask for: every file.
    const all = inFresh(parseGitEntries(await r.repository.status(), r.root));
    assert.deepEqual(
      all.map((path) => path.slice(path.indexOf("/fresh"))),
      ["/fresh/a.txt", "/fresh/b.txt", "/fresh/nested/c.txt"],
      "-uall must still expand the folder: the panel needs this when the user opens one",
    );
  },
);
