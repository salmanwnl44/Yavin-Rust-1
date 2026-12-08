/**
 * Save All (ED-6): every unsaved document is tried, whatever happens to the others.
 *
 * One document that cannot be saved -- changed on disk, read-only, its folder gone -- used to end
 * the whole command at that tab: the documents after it, and every untitled one, stayed unsaved
 * while the banner named a single file. Each is now saved on its own, and what failed is said
 * once, at the end, with how many did succeed.
 */
export interface SaveAllItem {
  /** What the user knows the document by. */
  readonly name: string;
  readonly save: () => Promise<unknown>;
}

export interface SaveAllOutcome {
  readonly saved: number;
  readonly failures: readonly { readonly name: string; readonly reason: string }[];
}

const reasonOf = (error: unknown) => (error instanceof Error ? error.message : String(error));

/** Saves each item in order; a failure is recorded and the rest are still saved. */
export async function saveEach(items: readonly SaveAllItem[]): Promise<SaveAllOutcome> {
  let saved = 0;
  const failures: { name: string; reason: string }[] = [];
  for (const item of items) {
    try {
      await item.save();
      saved++;
    } catch (error) {
      failures.push({ name: item.name, reason: reasonOf(error) });
    }
  }
  return { saved, failures };
}

/** What to tell the user about a Save All that did not save everything, or null if it did. */
export function saveAllProblem(outcome: SaveAllOutcome): string | null {
  if (!outcome.failures.length) return null;
  const total = outcome.saved + outcome.failures.length;
  const list = outcome.failures.map((one) => `${one.name}: ${one.reason}`).join(" ");
  return `Saved ${outcome.saved} of ${total} files. Not saved -- ${list}`;
}
