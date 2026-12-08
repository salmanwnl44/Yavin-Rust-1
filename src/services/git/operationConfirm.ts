/**
 * Asking before an interrupted operation is abandoned (GIT-12).
 *
 * Abort and Skip ran on one click. Aborting a rebase or merge throws away every conflict
 * already resolved in it; skipping drops the commit being applied from the result. Discard,
 * dropping a stash and deleting a remote branch all asked first, and these lose more.
 */
const files = (count: number) => `${count} file${count === 1 ? " is" : "s are"}`;

/** `operation` as the banner names it: "Merge", "Rebase", "Cherry-pick", "Revert". */
export function abortQuestion(operation: string, conflictsLeft: number): string {
  const left = conflictsLeft > 0 ? ` ${files(conflictsLeft)} still in conflict.` : "";
  return `Abort the ${operation.toLowerCase()}? Everything done in it so far is undone, including conflicts you have already resolved.${left}`;
}

export function skipQuestion(operation: string): string {
  return `Skip this commit? The ${operation.toLowerCase()} continues without it: its changes are left out of the result.`;
}

export const confirmAbort = (operation: string, conflictsLeft: number): boolean =>
  window.confirm(abortQuestion(operation, conflictsLeft));

export const confirmSkip = (operation: string): boolean => window.confirm(skipQuestion(operation));
