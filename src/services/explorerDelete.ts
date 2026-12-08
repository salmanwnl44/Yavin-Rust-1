/**
 * Deleting several Explorer entries (ED-4).
 *
 * A selection can hold a folder and things inside it. Deleting the folder first made the
 * delete of its child fail with "does not exist", and that failure -- like any later entry
 * being locked -- ended the whole operation before tabs and the tree were brought up to date:
 * documents already closed kept their tabs, and an editor went on showing a file that no
 * longer had a document, so typing in it threw and nothing could be saved.
 *
 * Here every entry is tried, what was deleted and what was not are both returned, and the
 * caller brings the window up to date for whatever was deleted.
 */
export interface DeleteEntry {
  readonly path: string;
  readonly isDir: boolean;
}

export interface DeleteOutcome<E extends DeleteEntry> {
  readonly done: readonly E[];
  readonly failed: readonly { readonly entry: E; readonly reason: string }[];
}

/** The entries with nothing above them in the same list: a folder takes what is inside it. */
export function outermost<E extends DeleteEntry>(
  entries: readonly E[],
  isWithin: (path: string, parent: string) => boolean,
): E[] {
  const kept: E[] = [];
  for (const entry of entries) {
    const covered = entries.some(
      (other) => other !== entry && other.path !== entry.path && isWithin(entry.path, other.path),
    );
    if (!covered && !kept.some((one) => one.path === entry.path)) kept.push(entry);
  }
  return kept;
}

const reasonOf = (error: unknown) => (error instanceof Error ? error.message : String(error));

/** Deletes each entry; a failure is recorded and the rest are still deleted. */
export async function deleteEach<E extends DeleteEntry>(
  entries: readonly E[],
  remove: (entry: E) => Promise<unknown>,
): Promise<DeleteOutcome<E>> {
  const done: E[] = [];
  const failed: { entry: E; reason: string }[] = [];
  for (const entry of entries) {
    try {
      await remove(entry);
      done.push(entry);
    } catch (error) {
      failed.push({ entry, reason: reasonOf(error) });
    }
  }
  return { done, failed };
}

const nameOf = (path: string) => path.split("/").pop() || path;

/** What to tell the user about a delete that did not delete everything, or null if it did. */
export function deleteProblem(outcome: DeleteOutcome<DeleteEntry>): string | null {
  if (!outcome.failed.length) return null;
  const total = outcome.done.length + outcome.failed.length;
  const list = outcome.failed.map((one) => `${nameOf(one.entry.path)}: ${one.reason}`).join(" ");
  return `Deleted ${outcome.done.length} of ${total} items. Not deleted -- ${list}`;
}
