/**
 * Hot exit: a copy of every document's unsaved text, kept outside the file it belongs to, so
 * that unsaved work is never the only copy (ED-1).
 *
 * Yavin kept nothing. An editor with unsaved changes that ended any way but through the save
 * prompt -- a crash, a power cut, Task Manager, a Windows restart -- lost the text, and an
 * untitled document that had never been saved anywhere lost all of it.
 *
 * This keeps the text as it is typed, a second behind: the native store holds one record per
 * document (see `src-tauri/src/backups.rs`), the record goes as soon as the document is saved,
 * discarded or closed, and `restore` offers what is left the next time the folder is opened.
 * It never stands between a document and its file: a backup that cannot be written is
 * reported, not thrown, because the editor must keep working either way.
 */

import type { DocumentService, TextDocument } from "./documents";

/** One document's unsaved text, as the native store keeps it. */
export interface BackupRecord {
  /** The folder the document belongs to; empty for a window with no folder open. */
  readonly workspace: string;
  /** The document's key: its path, or `untitled:<n>` for one never saved. */
  readonly key: string;
  readonly name: string;
  readonly text: string;
  /** The fingerprint of the file this text was edited from; null if there is no file. */
  readonly base: string | null;
  readonly encoding: string;
  readonly lineEnding: string;
  /** Milliseconds since the epoch, decided natively. */
  readonly written: number;
}

/** The native store, or a fake in tests. */
export interface BackupIO {
  write(record: BackupRecord): Promise<void>;
  list(workspace: string): Promise<readonly BackupRecord[]>;
  clear(workspace: string, key: string): Promise<void>;
}

export interface BackupOptions {
  /** The folder the documents belong to, read whenever a record is written. */
  workspace: () => string;
  /** How long after a change the text is kept. Default 1000 ms. */
  delay?: number;
  /** Where a failed backup is reported; it is never thrown at the editor. */
  report?: (error: unknown) => void;
}

/** How `restore` is told which document a record belongs to, when the window already has one. */
export interface RestoreOptions {
  /**
   * The document this record's text belongs in, if the window already holds it. The session
   * reopens the untitled tabs it remembers (ED-1.2), so by the time a restore runs, the tab is
   * usually already there under a new key, waiting for its characters. Returning null -- or
   * offering no `adopt` at all, as a window with no saved session does -- makes a new document.
   */
  adopt?(record: BackupRecord): TextDocument | null;
}

/** What `restore` found and brought back. */
export interface Restored {
  readonly document: TextDocument;
  readonly record: BackupRecord;
  /** Whether the text came back as unsaved work (false when the file already held it). */
  readonly unsaved: boolean;
}

const DELAY = 1000;

/** Whether this document has text worth keeping a copy of. */
const worthKeeping = (doc: TextDocument): boolean =>
  doc.source.kind !== "proposed" && (doc.dirty || (doc.source.kind === "untitled" && !!doc.text));

const recordOf = (doc: TextDocument, workspace: string): BackupRecord => ({
  workspace,
  key: doc.key,
  name: doc.name,
  text: doc.text,
  base: doc.base?.fingerprint ?? null,
  encoding: doc.encoding,
  lineEnding: doc.lineEnding,
  // The native side decides the time; this is only what a fake in tests would see.
  written: 0,
});

export type BackupKeeper = ReturnType<typeof createBackupKeeper>;

export function createBackupKeeper(
  documents: DocumentService,
  io: BackupIO,
  options: BackupOptions,
) {
  const delay = options.delay ?? DELAY;
  const report = options.report ?? (() => {});
  /** Documents whose latest text is not in the store yet, and their timers. */
  const pending = new Map<string, ReturnType<typeof setTimeout>>();
  let stopped = false;

  const failed = (error: unknown) => {
    report(error);
  };

  const keep = async (key: string) => {
    pending.delete(key);
    if (stopped) return;
    const doc = documents.get(key);
    const workspace = options.workspace();
    if (!doc) {
      // Closed before its timer ran: there is nothing to keep, and whatever is in the store
      // for it was already forgotten by `closed`.
      return;
    }
    try {
      if (worthKeeping(doc)) await io.write(recordOf(doc, workspace));
      else await io.clear(workspace, key);
    } catch (error) {
      failed(error);
    }
  };

  const schedule = (key: string) => {
    if (stopped || pending.has(key)) return;
    pending.set(
      key,
      setTimeout(() => void keep(key), delay),
    );
  };

  const forget = (key: string) => {
    const timer = pending.get(key);
    if (timer !== undefined) clearTimeout(timer);
    pending.delete(key);
    io.clear(options.workspace(), key).catch(failed);
  };

  const unsubscribe = documents.subscribe((event) => {
    if (stopped) return;
    switch (event.type) {
      case "changed":
      case "conflict":
      case "saveFailed": {
        // A failed save is exactly when a copy matters most.
        const doc = documents.all().find((one) => one.id === event.id);
        if (doc) schedule(doc.key);
        return;
      }
      case "saved":
      case "reloaded":
      case "closed": {
        const key =
          event.type === "closed"
            ? event.key
            : documents.all().find((one) => one.id === event.id)?.key;
        if (key) forget(key);
        return;
      }
      case "sourceChanged": {
        // Save As, or a rename by Yavin: the record under the old key is stale, and the
        // document is clean under its new one.
        forget(event.previousKey);
        forget(event.key);
        return;
      }
      default:
        return;
    }
  });

  return {
    /** Writes every document that is waiting for its timer, now. For pagehide and the like. */
    async flush(): Promise<void> {
      const waiting = [...pending.keys()];
      for (const timer of pending.values()) clearTimeout(timer);
      pending.clear();
      await Promise.all(waiting.map((key) => keep(key)));
    },

    /**
     * Brings back what the last session did not save, as unsaved documents the user can look
     * at and decide about. A file whose text already matches its backup needs no rescuing, so
     * its record is simply forgotten; one that cannot be opened at all (deleted, or on a drive
     * that is not there) comes back as an untitled document rather than being dropped.
     *
     * Identity and order are the session's (`workspaceSession.ts`): where the session has
     * already put a tab back, `into.adopt` hands over the document it made and this fills
     * in the text, so the two layers produce one tab rather than two.
     */
    async restore(into: RestoreOptions = {}): Promise<Restored[]> {
      const workspace = options.workspace();
      let records: readonly BackupRecord[] = [];
      try {
        const listed = await io.list(workspace);
        // Whatever comes back is data, not a promise of a list: a store that answers with
        // anything else has nothing to bring back.
        if (Array.isArray(listed)) records = listed;
      } catch (error) {
        failed(error);
        return [];
      }
      const brought: Restored[] = [];
      for (const record of records) {
        if (stopped) break;
        try {
          const file = !record.key.startsWith("untitled:");
          // A tab the session already put back takes the text; otherwise the file is reopened,
          // and an untitled record with no tab waiting makes a document of its own.
          const adopted = file ? null : (into.adopt?.(record) ?? null);
          const opened =
            adopted ?? (file ? await documents.open(record.key).catch(() => null) : null);
          const document = opened
            ? documents.edit(opened.key, record.text)
            : documents.edit(
                documents.createUntitled({ name: record.name, text: "" }).key,
                record.text,
              );
          const unsaved = document.dirty || document.source.kind === "untitled";
          if (!unsaved) {
            // The file already holds it: nothing was lost, so nothing is kept.
            forget(record.key);
            continue;
          }
          if (document.key !== record.key) {
            // An untitled document comes back under a new number: its text is kept under that
            // one before the old record goes, so a crash in between loses nothing.
            await keep(document.key);
            forget(record.key);
          }
          brought.push({ document, record, unsaved });
        } catch (error) {
          failed(error);
        }
      }
      return brought;
    },

    /** How many documents are waiting to be kept -- for tests and diagnostics. */
    waiting(): number {
      return pending.size;
    },

    stop(): void {
      stopped = true;
      for (const timer of pending.values()) clearTimeout(timer);
      pending.clear();
      unsubscribe();
    },
  };
}
