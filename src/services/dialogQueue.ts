/**
 * The window's dialog slot, as a queue (FEXT-6.3).
 *
 * There is one modal dialog at a time, and asking for a second used to replace the first. The
 * one replaced was told it had been dismissed -- which, for anything that reads a dismissal as
 * an answer, made an unrelated save prompt or git confirmation cancel a permission review the
 * user had not even read yet. It did not come back.
 *
 * A request made while one is showing now waits its turn, and the one in front is never
 * disturbed: the dialog the user is looking at is always the one their Escape, their Cancel and
 * their reflexive Enter answer. A request that is still waiting when its reason disappears is
 * withdrawn rather than shown three dialogs later.
 *
 * Generic over what a dialog is, and holding no React: the window renders `showing()`, and this
 * decides what that is.
 */
export function createDialogQueue<T>() {
  let showing: T | null = null;
  const waiting: T[] = [];
  const listeners = new Set<() => void>();
  const publish = () => {
    for (const listener of [...listeners]) {
      try {
        listener();
      } catch {
        /* One listener's failure is not the others'. */
      }
    }
  };

  return {
    /** The dialog the window shows, if any. */
    showing: () => showing,
    /** How many are waiting behind it. */
    waiting: () => waiting.length,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    /**
     * Asks for a dialog. It is shown now if nothing is, and waits otherwise.
     *
     * Returns a withdrawal: it takes the request out while it is still waiting and answers true.
     * Once the request is in front of the user it is theirs, and withdrawing answers false --
     * closing it is `close`'s business, and taking it away under their hands is exactly the
     * behaviour this queue exists to stop.
     */
    request(dialog: T): () => boolean {
      if (showing === null) showing = dialog;
      else waiting.push(dialog);
      publish();
      return () => {
        const at = waiting.indexOf(dialog);
        if (at < 0) return false;
        waiting.splice(at, 1);
        publish();
        return true;
      };
    },
    /**
     * A dialog has closed; the next takes its place.
     *
     * Takes the dialog that closed, so a late close from one already replaced -- a dialog
     * element unmounting after its request was superseded -- cannot shift the queue under the
     * one now in front.
     */
    close(dialog: T) {
      if (showing !== dialog) {
        // Not in front: either long gone, or waiting and closing itself.
        const at = waiting.indexOf(dialog);
        if (at < 0) return;
        waiting.splice(at, 1);
        publish();
        return;
      }
      showing = waiting.shift() ?? null;
      publish();
    },
    /** Everything goes: the window is closing, or the workspace it asked for is gone. */
    clear() {
      if (showing === null && !waiting.length) return;
      showing = null;
      waiting.length = 0;
      publish();
    },
  };
}

export type DialogQueue<T> = ReturnType<typeof createDialogQueue<T>>;
