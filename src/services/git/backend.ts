import { native } from "../native.ts";
import type { ToolOutput } from "../native.ts";
import { recordGitEnd, recordGitStart } from "./outputLog.ts";

export interface RepoInfo {
  repoId: string;
  root: string;
  /**
   * The repository this worktree belongs to: its canonicalised common directory (GIT-12.1).
   *
   * Computed natively, where `discover_common_dir` already resolves the relative form Git prints
   * and canonicalises the result. Deriving it from path text here instead cannot be correct on
   * Windows, where a drive letter's case, an 8.3 short name and a UNC spelling all name the same
   * directory -- and two implementations of path canonicalisation is how they drift apart.
   */
  repositoryId: string;
}

/** An operation Git is halfway through, as reported by `git_repo_state`. */
/**
 * What the repository is in the middle of, as `repo_state` reports it.
 *
 * `am`, `bisect` and `sequencer` were added for GIT-12.2. They are not interchangeable with the
 * four above: `bisect` has no commit sequence to continue or skip, and `sequencer` is the *gap*
 * between picks of a range -- no `CHERRY_PICK_HEAD`, but work still listed in `sequencer/todo`.
 */
export type GitOperation =
  "" | "merge" | "rebase" | "cherry-pick" | "revert" | "am" | "bisect" | "sequencer";

/** Resolves any path inside a repository to that repository's real, canonical root. */
export function openRepo(path: string): Promise<RepoInfo> {
  return native("git_open_repo", { path });
}

export function closeRepo(repoId: string): Promise<void> {
  return native("git_close_repo", { repoId });
}

/**
 * Runs one Git subcommand in an already-open repository. `args[0]` is the
 * subcommand; `input` is piped to Git's stdin (used by `apply` for patch content).
 * `id` is the key Rust registers this call under (removed when the call finishes) so
 * `cancelRepoOperations` below can find and cancel it. `Repository` generates a fresh
 * one per call; nothing above it tracks ids, because cancellation is by repository.
 */
export async function gitExec(
  repoId: string,
  args: string[],
  id: string,
  input?: string,
): Promise<ToolOutput> {
  // Every Git invocation in the app passes through here, which is what makes this the one
  // place "Show Git Output" has to hook -- see `outputLog.ts`.
  const logId = recordGitStart(repoId, args, input);
  try {
    const output = await native("git_exec", { repoId, args, id, input });
    recordGitEnd(logId, { code: output.code, stderr: output.stderr });
    return output;
  } catch (reason) {
    recordGitEnd(logId, { error: String(reason) });
    throw reason;
  }
}

/**
 * Cancels every operation currently running or lock-queued for `repoId` -- the whole
 * repository, not one specific call. Correct because `RepoStore` only ever has one
 * mutation in flight at a time, so "cancel this repository's operations" and "cancel
 * the current operation" are the same thing, without needing to plumb an id from
 * `RepoStore.guarded()` through whatever `Repository` method(s) its caller's closure
 * happens to invoke.
 */
export function cancelRepoOperations(repoId: string): Promise<void> {
  return native("git_cancel_repo", { repoId });
}

/**
 * What the leftover-lock offer needs: whether `index.lock` is there, and whether it is old
 * enough -- with nothing of Yavin's running -- to be worth offering to remove (GIT-03).
 */
export function staleLock(repoId: string): Promise<{
  present: boolean;
  removable: boolean;
  ageSeconds: number;
  reason: string;
}> {
  return native("git_stale_lock", { repoId });
}

/** Removes a leftover `index.lock`, after the native side checks again that it is one. */
export function removeStaleLock(repoId: string): Promise<string> {
  return native("git_remove_stale_lock", { repoId });
}

export async function repoState(repoId: string): Promise<GitOperation> {
  return (await native("git_repo_state", { repoId })) as GitOperation;
}

/**
 * Starts (or, called again with an updated list, restarts) the narrow `.git`-ref
 * watcher for one repository -- see the Git State & Synchronization plan's
 * Section G/H. `worktreeRepoIds` is every currently-*opened* worktree of this
 * repository (never `knownWorktrees`'s discovered-but-unopened entries, which
 * must stay unwatched per Module 1's lazy-worktree invariant). Called again with
 * the same repository id whenever that set changes (a worktree is opened or
 * closed) rather than tracking "is this the first worktree" on the TS side.
 */
export function watchRepo(repositoryId: string, worktreeRepoIds: string[]): Promise<void> {
  return native("git_watch_repo", { repositoryId, worktreeRepoIds });
}

export type WorktreeStatus = "ready" | "missing" | "invalid";

/**
 * Whether an open worktree's folder can still be used: `missing` (deleted, moved, drive gone)
 * or `invalid` (exists, but Git no longer treats it as this work tree). Cheap; called when a
 * refresh fails so "Git said no" can be told apart from "the folder is gone".
 */
export function probeWorktree(repoId: string): Promise<WorktreeStatus> {
  return native("git_probe_worktree", { repoId });
}

/** Stops watching a repository -- called once its last open worktree closes. */
export function unwatchRepo(repositoryId: string): Promise<void> {
  return native("git_unwatch_repo", { repositoryId });
}
