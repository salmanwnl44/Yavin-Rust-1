import { native } from "./native.ts";
import { TEST_HOOKS } from "../editor/testHooks.ts";
import { folderKey } from "./paths.ts";
import {
  createSessionCoordinator,
  snapshotSession,
  type SessionParts,
} from "./workspaceSession.ts";

/**
 * The session on the UI side: which folder to reopen, what was open in it, and the recent
 * list the welcome page offers.
 *
 * The file itself is owned by the native side (`src-tauri/src/session.rs`), which is also
 * where the caps live. This module is the shape the UI works with, the guard that stops a
 * hand-edited file from reaching the components, and the writer that keeps a busy editor
 * from writing the file on every keystroke.
 */

/**
 * Where the editor was in one open file (IDE-06): the cursor, the selection's anchor and the
 * scroll position -- plain numbers, never the engine's object. 1-based lines and columns.
 */
export interface FileView {
  file: string;
  line: number;
  column: number;
  /** Where the selection starts, when there is one; the cursor is its other end. */
  anchorLine?: number;
  anchorColumn?: number;
  /** The first line in view, and how far (px) the view is scrolled past its top. */
  topLine: number;
  topDelta: number;
  scrollLeft: number;
}

/**
 * An editor tab for a document that has never been saved anywhere (ED-1.2): the key the
 * document service had for it, and the name the tab showed.
 *
 * Only identity: the text is the backup store's (`services/backups.ts`), which is matched to
 * this entry by `key` when the folder is opened again. A session never holds document content.
 */
export interface UntitledTab {
  key: string;
  name: string;
}

/**
 * How one Markdown document was being shown (ED-1.2) -- its source, its preview, or both.
 *
 * `file` is the tab's key: a file's path, or an untitled document's key. `mode` is left as the
 * bounded string it was written as; which modes exist is the editor's vocabulary, not the
 * session's, and a mode this build does not know is simply not applied.
 */
export interface MarkdownView {
  file: string;
  mode: string;
}

/** How the window was laid out around the editor: which side view, and whether each part showed. */
export interface WindowLayout {
  /** The Activity Bar view in the side bar ("explorer", "search", "git", "run", "debug"...). */
  sidebarView: string;
  sidebarOpen: boolean;
  /** The bottom panel (its view is the panel's own, `yavin.panel.view`). */
  panelOpen: boolean;
}

export interface WorkspaceSession {
  folder: string;
  /**
   * The workspace it belongs to (`workspaceIdOf`), written since IDE-06. A record whose id is
   * not the folder's own is someone else's and is not restored.
   */
  workspaceId?: string;
  /** Open editor tabs, in tab order. */
  files: string[];
  /** The tab that was in front: one of `files`, or one of `untitled`'s keys, or null. */
  active: string | null;
  /** Directories the explorer had unfolded. */
  expanded: string[];
  /** Where the explorer was scrolled, in pixels. */
  scroll: number;
  /** What the explorer had selected. Missing from sessions written before it was kept. */
  selected?: string[];
  /** The explorer entry that had keyboard focus. */
  focused?: string | null;
  /** Where the editor was in each open file, for those it had shown (IDE-06). */
  views?: FileView[];
  /** The side bar and panel (IDE-06). */
  layout?: WindowLayout | null;
  /**
   * Tabs for documents never saved anywhere, in tab order (ED-1.2). Missing from sessions
   * written before they were kept, when such a tab simply did not come back.
   */
  untitled?: UntitledTab[];
  /** How each Markdown document was shown, for those not in the editor's default view (ED-1.2). */
  markdown?: MarkdownView[];
  /** Read-only files the user chose to edit anyway (ED-1.2), by tab key. */
  editAnyway?: string[];
}

export interface Session {
  /** Recently opened folders, most recent first. The head is the folder to reopen. */
  folders: string[];
  workspaces: WorkspaceSession[];
}

export const EMPTY_SESSION: Session = { folders: [], workspaces: [] };

/**
 * How many folders the recent list holds. The cap that matters is the native one
 * (`MAX_FOLDERS` in `src-tauri/src/session.rs`); this exists so that the list shown between
 * a folder being opened and the file being written cannot be longer than the list that
 * comes back next time.
 */
export const RECENT_FOLDERS = 15;

const strings = (value: unknown): string[] =>
  Array.isArray(value) ? value.filter((entry): entry is string => typeof entry === "string") : [];

const position = (value: unknown): value is number =>
  typeof value === "number" && Number.isInteger(value) && value >= 1 && value <= 10_000_000;
const offset = (value: unknown): value is number =>
  typeof value === "number" && Number.isFinite(value) && value >= 0;

/** One file's view, or null when it is not one (a hand-edited or damaged entry). */
function asFileView(value: unknown, files: readonly string[]): FileView | null {
  const raw = (value ?? {}) as Partial<Record<keyof FileView, unknown>>;
  if (typeof raw.file !== "string" || !files.includes(raw.file)) return null;
  if (!position(raw.line) || !position(raw.column)) return null;
  const view: FileView = {
    file: raw.file,
    line: raw.line,
    column: raw.column,
    topLine: position(raw.topLine) ? raw.topLine : raw.line,
    topDelta: typeof raw.topDelta === "number" && Number.isFinite(raw.topDelta) ? raw.topDelta : 0,
    scrollLeft: offset(raw.scrollLeft) ? raw.scrollLeft : 0,
  };
  if (position(raw.anchorLine) && position(raw.anchorColumn)) {
    view.anchorLine = raw.anchorLine;
    view.anchorColumn = raw.anchorColumn;
  }
  return view;
}

/** The key the document service gives a document that has never been saved: `untitled:<n>`. */
const UNTITLED_KEY = /^untitled:[0-9]{1,9}$/;
/** A tab's name, as it is drawn: one line, and short enough to be one. */
const TAB_NAME = /^[^\u0000-\u001f\u007f]{1,120}$/;
/** A view mode, as the editor spells its own: a short word, never a sentence. */
const VIEW_MODE = /^[a-z]{1,32}$/;

/** One untitled tab, or null when the entry is not one (hand-edited, or from a newer build). */
function asUntitledTab(value: unknown): UntitledTab | null {
  const raw = (value ?? {}) as Partial<Record<keyof UntitledTab, unknown>>;
  if (typeof raw.key !== "string" || !UNTITLED_KEY.test(raw.key)) return null;
  if (typeof raw.name !== "string" || !TAB_NAME.test(raw.name)) return null;
  return { key: raw.key, name: raw.name };
}

/** One Markdown view mode, or null. `open` is the tabs that came back: others have nothing to set. */
function asMarkdownView(value: unknown, open: ReadonlySet<string>): MarkdownView | null {
  const raw = (value ?? {}) as Partial<Record<keyof MarkdownView, unknown>>;
  if (typeof raw.file !== "string" || !open.has(raw.file)) return null;
  if (typeof raw.mode !== "string" || !VIEW_MODE.test(raw.mode)) return null;
  return { file: raw.file, mode: raw.mode };
}

/** The entries of `values` that `open` holds, each once, in the order they were written. */
function openOnly(values: readonly string[], open: ReadonlySet<string>): string[] {
  const kept = new Set<string>();
  for (const value of values) if (open.has(value)) kept.add(value);
  return [...kept];
}

/** A built-in view (`explorer`, `source-control`), or an extension's (`ext:publisher.name-view`). */
const SIDEBAR_VIEW = /^(?:[a-z-]{1,32}|ext:[A-Za-z0-9._-]{1,96})$/;

function asLayout(value: unknown): WindowLayout | null {
  const raw = value as Partial<Record<keyof WindowLayout, unknown>> | null | undefined;
  if (!raw || typeof raw !== "object") return null;
  // Each field on its own (ED-10). An extension's own view is `ext:<container id>`, which the
  // pattern for built-in views refused -- and with it the whole layout, so a window closed on
  // an extension's view also forgot whether its sidebar and panel were open.
  const sidebarView =
    typeof raw.sidebarView === "string" && SIDEBAR_VIEW.test(raw.sidebarView)
      ? raw.sidebarView
      : "explorer";
  return {
    sidebarView,
    sidebarOpen: raw.sidebarOpen !== false,
    panelOpen: raw.panelOpen === true,
  };
}

/**
 * The session as the UI may use it, from whatever was actually in the file.
 *
 * The file is in the user's config directory and is meant to be editable by hand, so it can
 * hold anything at all. Everything is filtered to the expected shape rather than trusted:
 * one bad entry drops out instead of breaking the window that reads it.
 */
export function asSession(value: unknown): Session {
  const raw = (value ?? {}) as Partial<Record<keyof Session, unknown>>;
  const folders = strings(raw.folders);
  const workspaces = (Array.isArray(raw.workspaces) ? raw.workspaces : [])
    .map((entry) => {
      const state = (entry ?? {}) as Partial<Record<keyof WorkspaceSession, unknown>>;
      if (typeof state.folder !== "string" || !state.folder) return null;
      const files = strings(state.files);
      const active = typeof state.active === "string" ? state.active : null;
      // Untitled tabs are remembered by key, not by path (ED-1.2); one key is one tab.
      const untitledByKey = new Map<string, UntitledTab>();
      for (const entry of Array.isArray(state.untitled) ? state.untitled : []) {
        const tab = asUntitledTab(entry);
        if (tab && !untitledByKey.has(tab.key)) untitledByKey.set(tab.key, tab);
      }
      const untitled = [...untitledByKey.values()];
      /** Every tab that came back, by the key the window will have for it. */
      const open = new Set([...files, ...untitledByKey.keys()]);
      const markdownByFile = new Map<string, MarkdownView>();
      for (const entry of Array.isArray(state.markdown) ? state.markdown : []) {
        const view = asMarkdownView(entry, open);
        if (view && !markdownByFile.has(view.file)) markdownByFile.set(view.file, view);
      }
      const result: WorkspaceSession = {
        folder: state.folder,
        files,
        // A tab that is not open cannot be the one in front.
        active: active && open.has(active) ? active : null,
        expanded: strings(state.expanded),
        scroll: typeof state.scroll === "number" && state.scroll >= 0 ? state.scroll : 0,
        selected: strings(state.selected),
        focused: typeof state.focused === "string" ? state.focused : null,
        views: (Array.isArray(state.views) ? state.views : [])
          .map((view) => asFileView(view, files))
          .filter((view): view is FileView => view !== null),
        layout: asLayout(state.layout),
        untitled,
        markdown: [...markdownByFile.values()],
        // Read-only is a property of a file on disk, so only a file can be unlocked.
        editAnyway: openOnly(strings(state.editAnyway), new Set(files)),
      };
      if (typeof state.workspaceId === "string" && state.workspaceId)
        result.workspaceId = state.workspaceId;
      return result;
    })
    .filter((state): state is WorkspaceSession => state !== null);
  return { folders, workspaces };
}

/** What was open in `folder` last time, however either path is spelled. */
export function workspaceIn(session: Session, folder: string): WorkspaceSession | undefined {
  const key = folderKey(folder);
  return session.workspaces.find((state) => folderKey(state.folder) === key);
}

/** The folder to reopen: the most recent one, or null on a first run. */
export const lastFolder = (session: Session): string | null => session.folders[0] ?? null;

export const readSession = async (): Promise<Session> => asSession(await native("read_session"));

export const forgetFolder = async (folder: string): Promise<Session> =>
  asSession(await native("forget_workspace", { folder }));

/**
 * The window's sessions (IDE-06, `workspaceSession.ts`): one at a time, saved -- debounced, the
 * last state within the window winning -- to the native session file. The window reports what
 * it holds through `provideSessionParts`; nothing in React reads or writes the file.
 */
let parts: (() => SessionParts) | null = null;
let written: ((state: WorkspaceSession) => void) | null = null;
export const provideSessionParts = (
  provider: () => SessionParts,
  onRecord?: (state: WorkspaceSession) => void,
) => {
  parts = provider;
  written = onRecord ?? null;
};
// Reasons already said, so that a failure the debounce retries is not said over and over.
const saidAlready = new Set<string>();

export const windowSessions = createSessionCoordinator({
  write: (state) => native("save_workspace_session", { state }),
  // The user's operation is never failed by this (WS-6.2 step 5): the save is a background
  // record of where they are, and a folder reopened by hand is the whole cost of losing one.
  // Each distinct reason is reported once -- the writes are debounced and retried, and a
  // session file that cannot be written stays unwritable, so reporting every attempt would
  // bury everything else in the log.
  onWriteFailed: (error) => {
    const reason = error instanceof Error ? error.message : String(error);
    if (saidAlready.has(reason)) return;
    saidAlready.add(reason);
    console.error(`The session was not saved: ${reason}`);
  },
  written: (state) => written?.(state),
  snapshot: (owner) => {
    if (!parts) throw new Error("The window has not said what it holds.");
    return snapshotSession(owner, parts());
  },
});

// The window going away is the one moment the debounce would lose a change that matters, and
// an event handler cannot wait for the write it starts (ED-10): so the session is written at
// the first sign the window is leaving rather than only at the last. `visibilitychange` to
// hidden comes while the page is still live, which is what gives that write time to reach the
// native side; `pagehide` is the last word for a webview already being torn down, where
// `beforeunload` is not guaranteed to fire at all.
if (typeof window !== "undefined" && typeof document !== "undefined") {
  const save = () => {
    // The cursor and scroll move without marking anything: taken now, as the window goes.
    windowSessions.current()?.markDirty();
    void windowSessions.flush();
  };
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "hidden") save();
  });
  window.addEventListener("pagehide", save);

  // Development builds only, and only for the UI tests: the same drain, as a promise.
  // `save()` cannot be awaited -- an event handler returns before the write it starts -- so a
  // test that needs a session with nothing pending had to dispatch `visibilitychange` and then
  // guess at a quiet window. There is no quiet window to find: a starved timer has no bound,
  // and a write owed from before carries the cursor, which moves without marking anything
  // (ED-10), so it is a real write that arrives looking like one the test's own typing caused.
  // `flush` resolving is exactly the condition those tests want, and it is the only thing that
  // states it. The release build drops this entirely.
  if (TEST_HOOKS) {
    const hook = window as unknown as { __yavinFlushSession?: () => Promise<void> };
    hook.__yavinFlushSession = async () => {
      windowSessions.current()?.markDirty();
      await windowSessions.flush();
    };
  }
}
