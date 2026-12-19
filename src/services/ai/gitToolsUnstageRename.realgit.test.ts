import assert from "node:assert/strict";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import test from "node:test";
import { RepoStore } from "../git/store.ts";
import type { RepoEntry } from "../git/registry.ts";
import { realRepo } from "../git/testing/realGit.ts";
import { createGitMutatingTools } from "./gitToolsMutating.ts";

/**
 * GIT-15.1, against real Git.
 *
 * The unit test beside this one proves the tool *passes* both paths. This one proves that both
 * paths are what Git needs: a staged rename is one index entry with two paths, and
 * `git reset HEAD <new path>` unstages the addition while leaving the deletion of the old path
 * staged. The tool reported success either way, so the agent was told it had unstaged a file it
 * had half unstaged -- and a commit made next would have carried the deletion.
 *
 * Real Git rather than a double because the claim is about Git's own index behaviour; a double
 * would only repeat whatever this test's author believed about it.
 */
test("GIT-15.1 unstaging a staged rename through the tools leaves nothing staged", async (t) => {
  const repo = realRepo();
  t.after(() => repo.dispose());

  writeFileSync(join(repo.root, "a.txt"), "one\n");
  repo.git("add", "a.txt");
  repo.git("commit", "-q", "-m", "first");
  repo.git("mv", "a.txt", "b.txt");

  // Git reports it as a rename, which is the state the tool must handle.
  assert.match(repo.git("status", "--porcelain"), /^R\s+a\.txt -> b\.txt/m);

  const store = new RepoStore(repo.repository);
  await store.refresh();
  const entry: RepoEntry = { repoId: repo.root, root: repo.root, status: "ready", store };
  const tools = createGitMutatingTools({
    isDirty: () => false,
    registry: { getSnapshot: () => ({ repos: [entry] }) },
  });

  const result = await tools.unstage({ repoId: repo.root }, { paths: ["b.txt"] });
  assert.ok(result.ok, result.ok ? "" : result.message);

  // Nothing staged: not the addition of the new path, and not the deletion of the old one.
  // Before this, `git diff --cached --name-only` still answered `a.txt`.
  assert.equal(repo.git("diff", "--cached", "--name-only").trim(), "");

  // And the rename is still there in the working tree -- unstaging moves nothing on disk.
  const worktree = repo.git("status", "--porcelain");
  assert.match(worktree, /^ D a\.txt/m);
  assert.match(worktree, /^\?\? b\.txt/m);
});

test("GIT-15.1 unstaging a plain staged change is unaffected", async (t) => {
  // The same call shape with `undefined` for the original path: the behaviour every non-rename
  // had before, asserted here so the change cannot have altered it.
  const repo = realRepo();
  t.after(() => repo.dispose());

  writeFileSync(join(repo.root, "a.txt"), "one\n");
  repo.git("add", "a.txt");
  repo.git("commit", "-q", "-m", "first");
  writeFileSync(join(repo.root, "a.txt"), "two\n");
  repo.git("add", "a.txt");
  assert.equal(repo.git("diff", "--cached", "--name-only").trim(), "a.txt");

  const store = new RepoStore(repo.repository);
  await store.refresh();
  const entry: RepoEntry = { repoId: repo.root, root: repo.root, status: "ready", store };
  const tools = createGitMutatingTools({
    isDirty: () => false,
    registry: { getSnapshot: () => ({ repos: [entry] }) },
  });

  const result = await tools.unstage({ repoId: repo.root }, { paths: ["a.txt"] });
  assert.ok(result.ok, result.ok ? "" : result.message);
  assert.equal(repo.git("diff", "--cached", "--name-only").trim(), "");
  // The edit is still in the working tree, now unstaged.
  assert.match(repo.git("status", "--porcelain"), /^ M a\.txt/m);
});
