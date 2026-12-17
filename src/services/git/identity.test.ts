import assert from "node:assert/strict";
import test from "node:test";
import { attachWorktree } from "./identity.ts";
import type { RepoEntry, RepositoryEntry } from "./registry.ts";

function worktree(root: string): RepoEntry {
  return { repoId: root, root, status: "ready", store: {} as RepoEntry["store"] };
}

test("attachWorktree groups two worktrees that share a repository identity", () => {
  const main = worktree("/work/main");
  const feature = worktree("/work/feature");

  let repositories: RepositoryEntry[] = [];
  repositories = attachWorktree(repositories, "/work/main/.git", main);
  repositories = attachWorktree(repositories, "/work/main/.git", feature);

  assert.equal(repositories.length, 1, "one repository, not two");
  assert.deepEqual(repositories[0].worktrees, [main, feature]);
});

test("attachWorktree keeps two different repositories as separate entries", () => {
  const a = worktree("/work/a");
  const b = worktree("/work/b");

  let repositories: RepositoryEntry[] = [];
  repositories = attachWorktree(repositories, "/work/a/.git", a);
  repositories = attachWorktree(repositories, "/work/b/.git", b);

  assert.equal(repositories.length, 2);
  assert.deepEqual(
    repositories.map((r) => r.worktrees),
    [[a], [b]],
  );
});

test("attachWorktree does not mutate the repositories array it was given", () => {
  const original: RepositoryEntry[] = [
    { repositoryId: "/work/main/.git", worktrees: [worktree("/work/main")], knownWorktrees: [] },
  ];
  attachWorktree(original, "/work/main/.git", worktree("/work/feature"));
  assert.equal(original[0].worktrees.length, 1, "the input array is untouched");
});
