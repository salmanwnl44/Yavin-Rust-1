/**
 * What a bulk stage or unstage (a folder row, a group header) does with each file (GIT-2).
 *
 * A conflicted file is not an ordinary change. Staging it tells Git the conflict is resolved, so
 * it is staged only when it holds no conflict markers, and then through the index-verifying
 * path; one that still has markers is left alone and named. Unstaging it (`restore --staged`)
 * would drop its conflict state and leave the markers in a file Git no longer calls conflicted,
 * so a bulk unstage never touches it.
 */
import { hasConflictMarkers } from "./conflict.ts";

export interface BulkEntry {
  readonly path: string;
  /** Git's unmerged code for the file, if it is conflicted. */
  readonly conflict?: unknown;
  /** GIT-12.3: its name is not valid text, so no pathspec can name it. */
  readonly unsupportedName?: unknown;
}

export interface BulkStagePlan {
  /** Ordinary changes: staged as they are. */
  readonly stage: string[];
  /** Conflicted, with no markers left: staged as resolved, and the index verified. */
  readonly resolve: string[];
  /** Conflicted and still holding markers: not staged. */
  readonly refused: string[];
  /**
   * GIT-12.3: their names are not valid text, so they cannot be staged at all. Kept apart from
   * `refused` because the reason and the remedy are different -- a marker can be resolved, and
   * this cannot be fixed from inside Yavin -- and because a bulk action must never quietly skip
   * a file without saying so.
   */
  readonly unsupported: string[];
}

/**
 * Sorts `entries` for a bulk stage. `read` gives a file's text on disk; a conflicted file that
 * cannot be read (one side deleted it, say) has no markers to find, and the verifying path
 * decides.
 */
export async function planBulkStage(
  entries: readonly BulkEntry[],
  read: (path: string) => Promise<string>,
): Promise<BulkStagePlan> {
  const plan: BulkStagePlan = { stage: [], resolve: [], refused: [], unsupported: [] };
  for (const entry of entries) {
    if (entry.unsupportedName) {
      plan.unsupported.push(entry.path);
      continue;
    }
    if (!entry.conflict) {
      plan.stage.push(entry.path);
      continue;
    }
    let text = "";
    try {
      text = await read(entry.path);
    } catch {
      // Unreadable: nothing to check here.
    }
    (hasConflictMarkers(text) ? plan.refused : plan.resolve).push(entry.path);
  }
  return plan;
}

/**
 * The files a bulk unstage acts on: every one that is not conflicted, and whose name Git can
 * spell (GIT-12.3).
 */
export function bulkUnstageable<T extends BulkEntry>(entries: readonly T[]): T[] {
  return entries.filter((entry) => !entry.conflict && !entry.unsupportedName);
}

/** Those a bulk action has to leave out because nothing can name them (GIT-12.3). */
export function bulkUnsupported<T extends BulkEntry>(entries: readonly T[]): T[] {
  return entries.filter((entry) => Boolean(entry.unsupportedName));
}

/** What to tell the user after a bulk stage. */
export function bulkStageSummary(plan: BulkStagePlan): string {
  const staged = plan.stage.length + plan.resolve.length;
  const count = (n: number) => `${n} file${n === 1 ? "" : "s"}`;
  const some = (paths: string[]) =>
    paths.slice(0, 5).join(", ") + (paths.length > 5 ? ", ..." : "");
  // GIT-12.3: said even when everything else succeeded, so a bulk action never appears to have
  // covered a file it could not touch.
  const unnameable = plan.unsupported.length
    ? ` Not staged, because ${plan.unsupported.length === 1 ? "its name is" : "their names are"} not valid text: ${some(plan.unsupported)}.`
    : "";
  if (!plan.refused.length) return `Staged ${count(staged)}.${unnameable}`;
  return `Staged ${count(staged)}. Not staged, because they still have conflict markers: ${some(plan.refused)}. Resolve every region in them first.${unnameable}`;
}
