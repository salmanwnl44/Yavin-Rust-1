import assert from "node:assert/strict";
import test from "node:test";
import { platform } from "node:os";
import { parseWorktreeList } from "./parsers/worktree.ts";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { GitRegistry } from "./registry.ts";
import { realRepo } from "./testing/realGit.ts";

test("real Git: worktree discovery returns exact paths for spaces and non-ASCII names", async () => {
  const r = realRepo();
  const linked = [`${r.root}-with space`, `${r.root}-wt-é-日本`];
  // A newline in a directory name is only possible off Windows.
  if (platform() !== "win32") linked.push(`${r.root}-new\nline`);
  try {
    r.git("commit", "--allow-empty", "-qm", "base");
    linked.forEach((path, i) => r.git("worktree", "add", "-q", "-b", `wt${i}`, path));

    const found = parseWorktreeList(await r.repository.listWorktrees());
    // Git reports forward slashes; compare on that form.
    const normalise = (p: string) => p.replace(/\\/g, "/");
    assert.equal(found.length, linked.length + 1);
    assert.equal(found[0].isMain, true);
    assert.deepEqual(
      found
        .slice(1)
        .map((w) => normalise(w.path))
        .sort(),
      linked.map(normalise).sort(),
    );
    assert.deepEqual(
      found
        .slice(1)
        .map((w) => w.branch)
        .sort(),
      linked.map((_, i) => `wt${i}`),
    );
  } finally {
    r.dispose();
  }
});

test("GIT-12.1 real Git: two worktrees land in one repository, whatever the path is spelled like", async () => {
  // The identity was `--git-common-dir`'s raw stdout normalised as text: from the main worktree
  // Git prints the *relative* `.git`, from a linked worktree an absolute path, and the
  // normalisation resolved the relative form against the worktree root and stopped there. Two
  // spellings of one directory therefore only matched when they agreed character for character.
  //
  // **Honest about what this fixture proves.** The temp root here is already canonical, so the
  // old textual form would have grouped these two as well; what it would *not* do is guarantee
  // it. This asserts the grouping holds through the native identity, including when the caller
  // spells the path differently -- and the assertion below pins the part the move actually buys,
  // that the value is a canonical path rather than whatever Git printed. Defeating the shared
  // identity (reading `repository.root` instead) fails this test.
  const r = realRepo();
  const registry = new GitRegistry({ storageKey: null });
  try {
    writeFileSync(join(r.root, "a.txt"), "one\n");
    r.git("add", "-A");
    r.git("commit", "-qm", "base");
    const linked = join(r.root, "..", "linked");
    r.git("worktree", "add", "-q", "-b", "feature", linked);

    const main = await registry.open(r.root);
    assert.ok(main, "the main worktree opened");

    // Spelled differently on purpose. On Windows a lower-cased drive letter is the same
    // directory; elsewhere this is the same string and the test still asserts the grouping.
    const respelled = linked.replace(
      /^([A-Za-z]):/,
      (_m, drive: string) => `${drive.toLowerCase()}:`,
    );
    const feature = await registry.open(respelled);
    assert.ok(feature, "the linked worktree opened");

    const repositories = registry.getSnapshot().repositories;
    assert.equal(
      repositories.length,
      1,
      `two worktrees of one repository must be one entry, got ${repositories.length}: ${repositories
        .map((entry) => entry.repositoryId)
        .join(", ")}`,
    );
    assert.equal(repositories[0].worktrees.length, 2, "both worktrees are in it");
    // And they are still two worktrees with their own roots -- grouped, not merged.
    assert.notEqual(repositories[0].worktrees[0].root, repositories[0].worktrees[1].root);

    // The identity is a canonical absolute path, not Git's relative `.git`. This is what the
    // textual normalisation could not promise, and it is checked here rather than trusted.
    const id = repositories[0].repositoryId;
    assert.match(id, /^([A-Za-z]:[\\/]|\/)/, `the identity must be absolute: ${id}`);
    assert.ok(id.endsWith(".git"), `and name the common directory: ${id}`);
    assert.notEqual(id, main.root, "a worktree root is not a repository identity");
  } finally {
    registry.dispose();
    r.dispose();
  }
});
