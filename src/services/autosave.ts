/**
 * Autosave: a changed file reaches its own file on its own, so that the editor's memory is
 * never the only copy of the user's work (ED-1).
 *
 * The hot-exit store (`backups.ts`) keeps a copy of unsaved text beside the file; this puts it
 * *in* the file, which is what the user, their compiler, their test runner and their Git all
 * read. It is off by default, because writing a file the user did not ask to write is a choice
 * they make: `files.autoSave` turns it on, either a delay after typing stops (`afterDelay`) or
 * when the window loses the user's focus (`onFocusChange`).
 *
 * It never fights anything that is already happening to the file:
 *
 * - A save already on its way wins. A document being written is skipped, and `documents.save`
 *   joins a save whose before-save step (EXT-29) is still running, so one autosave falling due
 *   beside the user's Ctrl+S is one write, not two.
 * - A file that changed on disk under the user is never written over. The Document Model has
 *   already refused such a save and said so (`conflict`); an autosave must not keep asking.
 * - A read-only file is left alone unless the user chose Edit Anyway for it.
 * - An untitled document has nowhere to go, and a proposal is not its file. Both are skipped:
 *   the Save As dialog stays something the user opens, and the backup store keeps the text
 *   meanwhile.
 *
 * It is a service of its own rather than policy inside `DocumentService`, for the reason
 * `backups.ts` is: the document event stream plus a per-document timer is all it needs, and the
 * Document Model should not decide when a file is written.
 */

import type { DocumentService, TextDocument } from "./documents.ts";
import { enumSetting, numberSetting, type SettingsRegistry } from "./settings/settings.ts";
import type { WorkspaceId } from "./terminalProtocol.ts";
import type { WindowFocus } from "./windowFocus.ts";

const SECTION = "Files";

/** When a changed file is written back without being asked. */
export type AutoSaveMode = "off" | "afterDelay" | "onFocusChange";

export const AUTO_SAVE = enumSetting<AutoSaveMode>({
  id: "files.autoSave",
  title: "Auto save",
  description:
    "Write a changed file back without being asked. A file that changed on disk, a read-only " +
    "one and a file that has never been saved are always left for you to deal with.",
  section: SECTION,
  default: "off",
  options: [
    { value: "off", label: "Off" },
    { value: "afterDelay", label: "After a delay" },
    { value: "onFocusChange", label: "When the window loses focus" },
  ],
});

export const AUTO_SAVE_DELAY = numberSetting({
  id: "files.autoSaveDelay",
  title: "Auto save delay",
  description:
    "How long after the last change an auto save happens, in milliseconds. Each change starts " +
    "the wait again, so a file is written when typing stops rather than while it goes on.",
  section: SECTION,
  default: 1000,
  min: 100,
  max: 300_000,
  integer: true,
});

/** Both of autosave's settings, for the registry. */
export const AUTO_SAVE_SETTING_LIST = [AUTO_SAVE, AUTO_SAVE_DELAY] as const;

export interface AutoSaveOptions {
  /** The folder whose settings apply; the user's own when null. Read at every decision. */
  workspace?: () => WorkspaceId | null;
  /** Whether the user chose Edit Anyway for this read-only document. */
  unlocked?: (doc: TextDocument) => boolean;
  /** Where a failed autosave is reported. It is never thrown at the editor. */
  report?: (error: unknown) => void;
}

export type AutoSaver = ReturnType<typeof createAutoSaver>;

export function createAutoSaver(
  documents: DocumentService,
  settings: SettingsRegistry,
  /** The window's focus, for `onFocusChange`; null where there is none (tests, workers). */
  focus: Pick<WindowFocus, "onChange"> | null,
  options: AutoSaveOptions = {},
) {
  const workspace = options.workspace ?? (() => null);
  const unlocked = options.unlocked ?? (() => false);
  const report = options.report ?? (() => {});
  /** Documents whose latest change has not been written yet, and the timer that will. */
  const timers = new Map<string, ReturnType<typeof setTimeout>>();
  let stopped = false;

  const cancel = (key: string) => {
    const timer = timers.get(key);
    if (timer !== undefined) clearTimeout(timer);
    timers.delete(key);
  };

  const cancelAll = () => {
    for (const timer of timers.values()) clearTimeout(timer);
    timers.clear();
  };

  const mode = (): AutoSaveMode => settings.get(AUTO_SAVE, workspace());

  /**
   * Hears the two settings change, for the folder they are being resolved for. The registry
   * tells one workspace at a time, and the window's folder changes, so the subscription moves
   * with it -- checked wherever a decision is about to be made.
   */
  let watched: WorkspaceId | null | undefined;
  let unwatch: (() => void) | null = null;
  const watchSettings = () => {
    const now = workspace();
    if (watched === now) return;
    watched = now;
    unwatch?.();
    unwatch = settings.subscribe(now, (change) => {
      if (change.id !== AUTO_SAVE.id && change.id !== AUTO_SAVE_DELAY.id) return;
      // Off, or a different delay: what was waiting was waiting under the old answer.
      cancelAll();
    });
  };
  watchSettings();

  /**
   * Whether writing this document would be writing what the user asked for, where they asked
   * for it. Everything autosave declines to decide for them is here.
   */
  const savable = (doc: TextDocument | undefined): doc is TextDocument =>
    !!doc &&
    // Untitled has no path and a proposal is not its file: neither has anywhere to go.
    doc.source.kind === "disk" &&
    doc.dirty &&
    // A save already on its way carries the text; a second write would race it.
    doc.save.kind !== "saving" &&
    // Changed, gone or unreadable under the user: theirs to resolve, never ours to overwrite.
    doc.external === null &&
    (!doc.readOnly || unlocked(doc));

  const write = async (key: string) => {
    if (stopped || !savable(documents.get(key))) return;
    try {
      await documents.save(key);
    } catch (error) {
      // Reported, and not tried again until the user types: a disk that refuses the write --
      // a permission, a lock, a full volume -- would otherwise be asked every delay forever.
      report(error);
    }
  };

  /**
   * Waits again from this change rather than the first one, so that a file is written when
   * typing stops. One document has at most one wait; the mode is read again when it is up,
   * because the user may have turned autosave off meanwhile.
   */
  const schedule = (key: string) => {
    cancel(key);
    watchSettings();
    if (stopped || mode() !== "afterDelay" || !savable(documents.get(key))) return;
    timers.set(
      key,
      setTimeout(
        () => {
          timers.delete(key);
          if (mode() === "afterDelay") void write(key);
        },
        settings.get(AUTO_SAVE_DELAY, workspace()),
      ),
    );
  };

  /** Every document that can be written, written now: what losing the window means. */
  const writeAll = async () => {
    cancelAll();
    const keys = documents
      .all()
      .filter((doc) => savable(doc))
      .map((doc) => doc.key);
    await Promise.all(keys.map((key) => write(key)));
  };

  const keyOf = (id: string) => documents.all().find((doc) => doc.id === id)?.key;

  const unsubscribeDocuments = documents.subscribe((event) => {
    if (stopped) return;
    switch (event.type) {
      case "changed": {
        const key = keyOf(event.id);
        if (key) schedule(key);
        return;
      }
      case "saved":
      case "reloaded": {
        // Typing during a save leaves the document dirty once it lands: that text waits its
        // own delay rather than being forgotten until the next keystroke.
        const key = keyOf(event.id);
        if (key) schedule(key);
        return;
      }
      case "saving":
      case "saveFailed":
      case "conflict": {
        const key = keyOf(event.id);
        if (key) cancel(key);
        return;
      }
      case "externallyChanged": {
        // The disk stopped matching: nothing is written until the user has decided. (It
        // matching again is not a change to write -- the next one they make will be.)
        const key = keyOf(event.id);
        if (key && event.change) cancel(key);
        return;
      }
      case "closed":
        cancel(event.key);
        return;
      case "sourceChanged":
        // Save As, or a rename by Yavin: the old key is nobody's, and the new one is clean.
        cancel(event.previousKey);
        cancel(event.key);
        return;
      default:
        return;
    }
  });

  const unsubscribeFocus =
    focus?.onChange((focused) => {
      if (stopped || focused) return;
      watchSettings();
      if (mode() === "onFocusChange") void writeAll();
    }) ?? null;

  return {
    /** Writes every document that is waiting for its timer, now. For pagehide and the like. */
    async flush(): Promise<void> {
      const waiting = [...timers.keys()];
      cancelAll();
      await Promise.all(waiting.map((key) => write(key)));
    },

    /** How many documents are waiting to be written -- for tests and diagnostics. */
    waiting(): number {
      return timers.size;
    },

    stop(): void {
      stopped = true;
      cancelAll();
      unsubscribeDocuments();
      unsubscribeFocus?.();
      unwatch?.();
    },
  };
}
