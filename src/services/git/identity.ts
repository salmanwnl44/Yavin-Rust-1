import type { RepoEntry, RepositoryEntry } from "./registry.ts";

/**
 * Attaches `worktree` to the existing `RepositoryEntry` sharing `repositoryId`, or
 * creates a new one -- the actual fix the identity re-keying makes: a second
 * worktree of an already-tracked repository is never registered as an unrelated, independent
 * repository.
 *
 * `repositoryId` is the native side's canonicalised common directory (GIT-12.1). This module used
 * to normalise `--git-common-dir`'s raw stdout itself, and documented that it did not resolve
 * `..` or symlinks the way Rust's `discover_common_dir` does; that normalisation is gone, because
 * the only place both halves can agree is the one that can call `canonicalize`.
 */
export function attachWorktree(
  repositories: RepositoryEntry[],
  repositoryId: string,
  worktree: RepoEntry,
): RepositoryEntry[] {
  const existing = repositories.find((r) => r.repositoryId === repositoryId);
  if (!existing)
    return [...repositories, { repositoryId, worktrees: [worktree], knownWorktrees: [] }];
  return repositories.map((r) =>
    r === existing ? { ...r, worktrees: [...r.worktrees, worktree] } : r,
  );
}
