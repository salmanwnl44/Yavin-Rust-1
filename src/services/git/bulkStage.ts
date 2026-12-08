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
}

export interface BulkStagePlan {
  /** Ordinary changes: staged as they are. */
  readonly stage: string[];
  /** Conflicted, with no markers left: staged as resolved, and the index verified. */
  readonly resolve: string[];
  /** Conflicted and still holding markers: not staged. */
  readonly refused: string[];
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
  const plan: BulkStagePlan = { stage: [], resolve: [], refused: [] };
  for (const entry of entries) {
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

/** The files a bulk unstage acts on: every one that is not conflicted. */
export function bulkUnstageable<T extends BulkEntry>(entries: readonly T[]): T[] {
  return entries.filter((entry) => !entry.conflict);
}

/** What to tell the user after a bulk stage. */
export function bulkStageSummary(plan: BulkStagePlan): string {
  const staged = plan.stage.length + plan.resolve.length;
  const count = (n: number) => `${n} file${n === 1 ? "" : "s"}`;
  if (!plan.refused.length) return `Staged ${count(staged)}.`;
  const names = plan.refused.slice(0, 5).join(", ") + (plan.refused.length > 5 ? ", ..." : "");
  return `Staged ${count(staged)}. Not staged, because they still have conflict markers: ${names}. Resolve every region in them first.`;
}
