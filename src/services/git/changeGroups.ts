import type { GitEntry } from "./parsers/status.ts";
import { sortChanges } from "./changesSort.ts";
import type { ChangesSort } from "./changesSort.ts";

/**
 * How Source Control shows the changed files: grouped into Conflicts, Staged and Unstaged (a
 * partly staged file is in both, each row showing its own half), or as one list where a
 * checkbox says whether each file is staged. Either way, filtered by what is typed in the
 * filter box. Pure: the panel draws what this returns.
 */

/** Whether the index holds a staged change for this entry (conflicts are never "staged"). */
export const hasStagedPart = (e: GitEntry) => !e.conflict && !e.untracked && e.index !== " ";
/** Whether the working tree still has changes the index does not (untracked counts). */
export const hasUnstagedPart = (e: GitEntry) => !e.conflict && (e.untracked || e.worktree !== " ");
/**
 * What "Discard" restores: a tracked file whose working tree differs from the index in a way
 * `git restore --worktree` can put back -- modified ("M"), deleted from disk ("D", the file
 * comes back) or changed type ("T", a file that became a symlink or the other way round). One
 * command covers all three; nothing here is a per-state special case.
 *
 * Left out, because restoring is not what they need: an untracked file has nothing in the
 * index to go back to, a staged-only change (added, renamed, or modified and fully staged) has
 * nothing left in the working tree to restore and is unstaged instead, and a conflicted file
 * is resolved by taking a side, never discarded.
 */
export const isDiscardable = (e: GitEntry) =>
  // GIT-12.3: a discard has to name the file, and this one's name cannot be expressed as a
  // pathspec. Excluded here rather than at each call site so Discard All's count, its question
  // and its per-row button all agree about what is being discarded.
  !e.unsupportedName &&
  !e.conflict &&
  !e.untracked &&
  (e.worktree === "M" || e.worktree === "D" || e.worktree === "T");

/**
 * What "Delete Untracked File" may remove: a file Git has never seen (GIT-11.2).
 *
 * The complement of `isDiscardable` for the untracked case -- Discard has nothing to restore
 * for these, and deleting is what the user actually wants -- but a narrower set than "every
 * untracked entry":
 *
 * - **Not a `dir/` entry.** With `-unormal`, Git reports a wholly untracked folder as one entry
 *   ending in `/` rather than listing what is inside it, and deleting that would mean deleting a
 *   tree from an action whose name and confirmation are about one file. `Repository.status()`
 *   passes `-uall` (`repository.ts:188`), so no such entry reaches here today -- the condition
 *   is what keeps a later change to `-unormal` from silently widening a one-file delete into a
 *   recursive one, and `discardWorktree.realgit.test.ts` records that it is defensive.
 * - **Not an unreadable name** (GIT-12.3), for the same reason `isDiscardable` excludes them:
 *   the delete has to name the file and this one's name cannot be expressed.
 * - **Not a conflict**, which is resolved by taking a side; `UU` files are not untracked, but
 *   `AA` and `DU` carry `untracked` in some status spellings, so it is stated rather than
 *   assumed.
 *
 * Here rather than at the call sites so the row's menu item, the group header's count, its
 * title and the question it asks all agree about what is being deleted.
 */
export const isDeletableUntracked = (e: GitEntry) =>
  !e.unsupportedName && !e.conflict && e.untracked && !e.path.endsWith("/");

export type ChangeGroup = "conflicts" | "staged" | "unstaged" | "all";

export interface GroupedChanges {
  conflicts: GitEntry[];
  staged: GitEntry[];
  unstaged: GitEntry[];
  /** Every entry once, conflicts first: the single-list view. */
  all: GitEntry[];
}

/** Whether `entry` matches `filter`: every word of it appears in its repo-relative path. */
export function matchesFilter(relativePath: string, filter: string): boolean {
  const words = filter.trim().toLowerCase().split(/\s+/).filter(Boolean);
  if (!words.length) return true;
  const haystack = relativePath.toLowerCase();
  return words.every((word) => haystack.includes(word));
}

export function groupChanges(
  entries: readonly GitEntry[],
  order: ChangesSort,
  filter = "",
  relativePath: (path: string) => string = (path) => path,
): GroupedChanges {
  const shown = entries.filter((entry) => matchesFilter(relativePath(entry.path), filter));
  const all = sortChanges(shown, order);
  return {
    all,
    conflicts: all.filter((entry) => entry.conflict),
    staged: all.filter(hasStagedPart),
    unstaged: all.filter(hasUnstagedPart),
  };
}

/** Which diff a row opens: a Staged row its staged change, an Unstaged row what is left. */
export function opensStagedDiff(entry: GitEntry, group: ChangeGroup): boolean {
  if (group === "staged") return true;
  if (group === "unstaged" || group === "conflicts") return false;
  // The single list: a fully staged file shows its staged change; anything else what is left.
  return hasStagedPart(entry) && !hasUnstagedPart(entry);
}
