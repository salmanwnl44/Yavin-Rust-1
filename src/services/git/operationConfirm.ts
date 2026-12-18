import type { DialogRequest } from "../../components/ui/AppDialog";

/**
 * Asking before an interrupted operation is abandoned (GIT-12).
 *
 * Abort and Skip ran on one click. Aborting a rebase or merge throws away every conflict
 * already resolved in it; skipping drops the commit being applied from the result. Discard,
 * dropping a stash and deleting a remote branch all asked first, and these lose more.
 *
 * The question is the app's own dialog rather than the platform's (ED-4.3). Both acts throw
 * away work that nothing kept aside, so both are `danger`: focus starts on Cancel and a
 * reflexive Enter does not abandon the operation. Each returns a request instead of a
 * boolean, because the dialog answers through `submit` and not to the next line.
 */
const files = (count: number) => `${count} file${count === 1 ? " is" : "s are"}`;

/**
 * `operation` as the banner names it: "Merge", "Rebase", "Cherry-pick", "Revert", and since
 * GIT-12.2 also "Patch application", "Bisect" and "Cherry-pick sequence".
 *
 * `kind` is the state's own name, because two of the new states do not undo what the old
 * sentence promises they do:
 *
 * - **bisect** resolves nothing and undoes nothing; `git bisect reset` returns the branch to
 *   where the search started. Telling the user their resolved conflicts are about to be thrown
 *   away would be a lie about an operation that has none.
 * - **sequencer** does not rewind a commit the user made by hand. Aborting the gap between
 *   picks clears the remaining sequence and warns "You seem to have moved HEAD. Not rewinding"
 *   -- measured, not assumed. The commits already landed stay.
 */
export function abortQuestion(
  operation: string,
  conflictsLeft: number,
  kind?: "bisect" | "sequencer",
): string {
  if (kind === "bisect")
    return "Reset the bisect? The branch goes back to where the search started. Nothing else is undone.";
  if (kind === "sequencer")
    return "Abandon the rest of this sequence? The commits it has already applied stay; the ones still waiting are dropped.";
  const left = conflictsLeft > 0 ? ` ${files(conflictsLeft)} still in conflict.` : "";
  return `Abort the ${operation.toLowerCase()}? Everything done in it so far is undone, including conflicts you have already resolved.${left}`;
}

export function skipQuestion(operation: string): string {
  return `Skip this commit? The ${operation.toLowerCase()} continues without it: its changes are left out of the result.`;
}

export const abortRequest = (
  operation: string,
  conflictsLeft: number,
  abort: () => void | Promise<unknown>,
  kind?: "bisect" | "sequencer",
): DialogRequest => ({
  title: kind === "bisect" ? "Reset bisect" : `Abort ${operation.toLowerCase()}`,
  message: abortQuestion(operation, conflictsLeft, kind),
  confirmLabel: kind === "bisect" ? "Reset Bisect" : `Abort ${operation}`,
  danger: true,
  submit: () => void abort(),
});

export const skipRequest = (
  operation: string,
  skip: () => void | Promise<unknown>,
): DialogRequest => ({
  title: "Skip this commit",
  message: skipQuestion(operation),
  confirmLabel: "Skip Commit",
  danger: true,
  submit: () => void skip(),
});
