/**
 * Which contributed grammars have stopped colouring documents, and the action that gives one
 * another go (FEXT-5.2).
 *
 * A grammar that times out `TIMEOUT_STRIKES` times is dropped for the window (FEXT-5.1). That is
 * the right thing to do -- one runaway pattern must not cost the window its responsiveness --
 * but it used to be silent and permanent: the file simply stopped being coloured, nothing in the
 * Extensions view said why, and only restarting Yavin brought it back.
 *
 * This is the half of the answer that is not the editor's: a small store the Extensions view
 * reads, and a retry it can call. The editor's attachment (`editor/declarativeMonaco.ts`) fills
 * it in and provides the retry, so the view needs to know nothing about Monaco or the worker --
 * and so this, unlike the attachment, can be tested (#627).
 *
 * The store holds only what the window cannot work out for itself. Whether a grammar is
 * *currently* dropped is the worker's business, and a strike expires on its own
 * (`STRIKE_FORGIVEN_MS`); an entry here is the report of what happened, and it is removed when
 * the grammar is retried or when its extension's grammars are published again.
 */

/** A grammar that has run out of chances, as the Extensions view shows it. */
export interface StruckOutGrammar {
  scopeName: string;
  /** Whose grammar it is, so the view can file it under that extension. */
  extensionId: string;
  /** What to tell the user: how long, how many documents, how big the last one was. */
  detail: string;
}

export interface GrammarStatus {
  subscribe(listener: () => void): () => void;
  /** Every grammar that has struck out, oldest first. Stable until something changes. */
  getSnapshot(): readonly StruckOutGrammar[];
  /** Just this extension's, for the Extensions view's own row. */
  forExtension(extensionId: string): readonly StruckOutGrammar[];
  /** The editor reports one: a grammar has run out of chances. */
  record(entry: StruckOutGrammar): void;
  /** The editor provides the retry; returns a function that takes it away again. */
  provide(retry: (scopeName: string) => void): () => void;
  /**
   * Whether the retry can be called at all -- false before an editor has ever been open, which
   * is when the view must not offer a button that would do nothing.
   */
  canRetry(): boolean;
  /** "Retry highlighting". Clears the entry and asks the editor to try the grammar again. */
  retry(scopeName: string): void;
  /** Forgets entries for grammars no longer contributed (an update, a disable, an uninstall). */
  keepOnly(scopeNames: Iterable<string>): void;
}

export function createGrammarStatus(): GrammarStatus {
  const listeners = new Set<() => void>();
  let entries: readonly StruckOutGrammar[] = [];
  let retryGrammar: ((scopeName: string) => void) | null = null;
  const announce = () => {
    for (const listener of [...listeners])
      try {
        listener();
      } catch {
        /* One listener's failure is not the others'. */
      }
  };
  const without = (scopeName: string) => {
    const next = entries.filter((one) => one.scopeName !== scopeName);
    if (next.length === entries.length) return false;
    entries = next;
    return true;
  };
  return {
    subscribe(listener) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    getSnapshot: () => entries,
    forExtension: (extensionId) => entries.filter((one) => one.extensionId === extensionId),
    record(entry) {
      // The newest account of the same grammar replaces the last: a retry that struck out again
      // is one problem with a later story, not two problems.
      without(entry.scopeName);
      entries = [...entries, entry];
      announce();
    },
    provide(retry) {
      retryGrammar = retry;
      announce();
      return () => {
        if (retryGrammar === retry) {
          retryGrammar = null;
          announce();
        }
      };
    },
    canRetry: () => retryGrammar !== null,
    retry(scopeName) {
      // Cleared whether or not an editor is listening, so the view never shows a problem the
      // user has already acted on; with no editor the grammar is simply tried on the next one.
      const changed = without(scopeName);
      retryGrammar?.(scopeName);
      if (changed) announce();
    },
    keepOnly(scopeNames) {
      const kept = new Set(scopeNames);
      const next = entries.filter((one) => kept.has(one.scopeName));
      if (next.length === entries.length) return;
      entries = next;
      announce();
    },
  };
}

/** The window's own, shared by the editor that fills it and the view that shows it. */
export const grammarStatus = createGrammarStatus();
