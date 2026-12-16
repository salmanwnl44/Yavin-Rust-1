/**
 * The workspace session (IDE-06): how the user left a workspace -- its open editors, the one in
 * front, where each editor was, the Explorer's snapshot and the window's layout -- and the
 * lifecycle that restores and saves it.
 *
 * ```text
 * window (one: "main")
 *   └─ SessionCoordinator          one session at a time, the window's
 *        └─ WorkspaceSessionHandle  created → restoring → active ⇄ saving → disposing → disposed
 *             │ remembers (serializable, `session.ts` WorkspaceSession):
 *             │   files, untitled tabs (key and name), active, views (cursor/selection/scroll),
 *             │   Markdown view modes, Edit-Anyway choices, explorer snapshot, layout
 *             ▼
 *        native session.rs          the one session file: atomic, versioned, set aside if unreadable
 * ```
 *
 * A session remembers UI arrangement; it does not own subsystem runtime state. It never holds
 * document content (DocumentService) -- an untitled tab is remembered as a key and a name, and
 * the characters come back from the backup store (`backups.ts`, ED-1) -- nor terminal sessions
 * or their layout (TerminalService,
 * `terminalSettings`), tasks, debug sessions, Problems, Git, language servers, settings or
 * trust. Restoring goes through those owners: files are opened by DocumentService, the editor
 * restores its own view state from `EditorViews`, the Explorer store is seeded with the
 * snapshot. Nothing here touches Monaco, React or a native handle.
 *
 * Every session has a generation. Restore work runs with a guard that turns false the moment
 * another session begins or this one is disposed, so a late answer from workspace A's restore
 * changes nothing in B; and nothing is saved until a restore has finished, so the empty state a
 * window passes through on its way to restoring is never written over the real one.
 */
import { fileUri, resourceId, type ResourceId } from "./resource.ts";
import { folderKey } from "./paths.ts";
import type {
  FileView,
  MarkdownView,
  Session,
  UntitledTab,
  WindowLayout,
  WorkspaceSession,
} from "./session.ts";
import type { WorkspaceId } from "./workspaceManager.ts";

export type SessionState = "created" | "restoring" | "active" | "saving" | "disposing" | "disposed";

const NEXT: Record<SessionState, readonly SessionState[]> = {
  created: ["restoring", "disposing"],
  restoring: ["active", "disposing"],
  active: ["saving", "disposing"],
  saving: ["active", "disposing"],
  disposing: ["disposed"],
  disposed: [],
};

export const canMoveSession = (from: SessionState, to: SessionState) => NEXT[from].includes(to);

export class SessionError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "SessionError";
  }
}

/** What the window holds now, from which a snapshot is made (nothing live is kept). */
export interface SessionParts {
  /** Open editor tabs, in order: the document key, its file, the name on it, and what it is. */
  tabs: readonly {
    key: string;
    path: string;
    name: string;
    disk: boolean;
    /** Never saved anywhere: remembered by key, and only its identity is (ED-1.2). */
    untitled: boolean;
  }[];
  /** The key of the tab in front. */
  active: string | null;
  explorer: { expanded: string[]; scroll: number; selected: string[]; focused: string | null };
  /** Where the editor was in a document, as the engine saved it (opaque, plain data). */
  viewState(key: string): unknown;
  layout: WindowLayout;
  /** How a Markdown document was shown, by tab key; only those not in the default view (ED-1.2). */
  markdown: readonly { key: string; mode: string }[];
  /** Tab keys of read-only files the user chose to edit anyway (ED-1.2). */
  editAnyway: readonly string[];
}

/** The most a session holds, matching the native caps (`session.rs`). */
export const MAX_SESSION_FILES = 50;
/**
 * And the most untitled tabs it holds: a cap of its own, so that scratch buffers cannot crowd
 * out the files (`MAX_UNTITLED` in `session.rs`). Fewer, because these are working notes
 * rather than a project's files, and every one of them also costs a backup record.
 */
export const MAX_SESSION_UNTITLED = 20;

const identity = (path: string): ResourceId | null => {
  try {
    return resourceId(fileUri(path));
  } catch {
    return null;
  }
};

/**
 * The engine's view state (Monaco's `ICodeEditorViewState`, plain JSON) as a file view, or
 * null when it is not one. Only numbers are kept.
 */
export function fileViewOf(file: string, state: unknown): FileView | null {
  const raw = state as {
    cursorState?: {
      position?: { lineNumber?: unknown; column?: unknown };
      selectionStart?: { lineNumber?: unknown; column?: unknown };
      inSelectionMode?: unknown;
    }[];
    viewState?: {
      scrollLeft?: unknown;
      firstPosition?: { lineNumber?: unknown };
      firstPositionDeltaTop?: unknown;
    };
  } | null;
  const cursor = raw?.cursorState?.[0];
  const line = cursor?.position?.lineNumber;
  const column = cursor?.position?.column;
  const whole = (value: unknown): value is number =>
    typeof value === "number" && Number.isInteger(value) && value >= 1;
  if (!whole(line) || !whole(column)) return null;
  const view: FileView = {
    file,
    line,
    column,
    topLine: whole(raw?.viewState?.firstPosition?.lineNumber)
      ? raw.viewState.firstPosition.lineNumber
      : line,
    topDelta:
      typeof raw?.viewState?.firstPositionDeltaTop === "number"
        ? raw.viewState.firstPositionDeltaTop
        : 0,
    scrollLeft:
      typeof raw?.viewState?.scrollLeft === "number" && raw.viewState.scrollLeft >= 0
        ? raw.viewState.scrollLeft
        : 0,
  };
  const anchor = cursor?.selectionStart;
  if (
    whole(anchor?.lineNumber) &&
    whole(anchor?.column) &&
    (anchor.lineNumber !== line || anchor.column !== column)
  ) {
    view.anchorLine = anchor.lineNumber;
    view.anchorColumn = anchor.column;
  }
  return view;
}

/** A file view as the engine's view state, for the editor to restore when it shows the file. */
export function viewStateOf(view: FileView): unknown {
  const anchor = {
    lineNumber: view.anchorLine ?? view.line,
    column: view.anchorColumn ?? view.column,
  };
  return {
    cursorState: [
      {
        inSelectionMode: view.anchorLine !== undefined,
        selectionStart: anchor,
        position: { lineNumber: view.line, column: view.column },
      },
    ],
    viewState: {
      scrollLeft: view.scrollLeft,
      firstPosition: { lineNumber: view.topLine, column: 1 },
      firstPositionDeltaTop: view.topDelta,
    },
    contributionsState: {},
  };
}

/**
 * What to remember of the window now: serializable data only.
 *
 * Files are the open tabs that are files on disk, one per resource however its path is spelled,
 * in tab order. An untitled document has no path to reopen, so it is remembered by key and
 * name alone (ED-1.2) -- enough to put its tab back where it was, while its text comes from
 * the backup store, which is matched to the entry by that key. A proposed document is not kept
 * at all: it is a suggestion about a file, not a document of the user's.
 */
export function snapshotSession(
  owner: { folder: string; workspaceId: WorkspaceId },
  parts: SessionParts,
): WorkspaceSession {
  const seen = new Set<ResourceId>();
  const files: string[] = [];
  const untitled: UntitledTab[] = [];
  const keys = new Map<string, string>();
  for (const tab of parts.tabs) {
    if (files.length >= MAX_SESSION_FILES && untitled.length >= MAX_SESSION_UNTITLED) break;
    if (tab.untitled) {
      // Each list fills on its own, so a window full of files still remembers its scratch tabs.
      if (untitled.length >= MAX_SESSION_UNTITLED) continue;
      if (untitled.some((one) => one.key === tab.key)) continue;
      untitled.push({ key: tab.key, name: tab.name });
      continue;
    }
    if (!tab.disk || files.length >= MAX_SESSION_FILES) continue;
    const id = identity(tab.path);
    if (!id || seen.has(id)) continue;
    seen.add(id);
    files.push(tab.path);
    keys.set(tab.path, tab.key);
  }
  const activeTab = parts.tabs.find((tab) => tab.key === parts.active);
  let active: string | null = null;
  if (activeTab?.untitled) {
    active = untitled.some((one) => one.key === activeTab.key) ? activeTab.key : null;
  } else if (activeTab) {
    const activeId = identity(activeTab.path);
    active = activeId ? (files.find((file) => identity(file) === activeId) ?? null) : null;
  }
  const views = files
    .map((file) => fileViewOf(file, parts.viewState(keys.get(file)!)))
    .filter((view): view is FileView => view !== null);
  /** The tabs that were kept, by the key the session knows them by. */
  const open = new Set([...files, ...untitled.map((one) => one.key)]);
  const markdown: MarkdownView[] = [];
  for (const entry of parts.markdown) {
    if (!open.has(entry.key) || markdown.some((one) => one.file === entry.key)) continue;
    markdown.push({ file: entry.key, mode: entry.mode });
  }
  return {
    folder: owner.folder,
    workspaceId: owner.workspaceId,
    files,
    active,
    expanded: [...parts.explorer.expanded],
    scroll: Number.isFinite(parts.explorer.scroll) ? Math.max(0, parts.explorer.scroll) : 0,
    selected: [...parts.explorer.selected],
    focused: parts.explorer.focused,
    views,
    layout: { ...parts.layout },
    untitled,
    markdown,
    // Only a file on disk can be read-only, so only a file can have been unlocked.
    editAnyway: [...new Set(parts.editAnyway.filter((key) => files.includes(key)))],
  };
}

/**
 * What to restore for a workspace: the saved record of its folder, if it is really this
 * workspace's (a record written for another workspace id is not), else nothing.
 */
export function savedFor(
  session: Session,
  folder: string,
  workspaceId: WorkspaceId,
): WorkspaceSession | null {
  const key = folderKey(folder);
  const saved = session.workspaces.find((state) => folderKey(state.folder) === key);
  if (!saved) return null;
  if (saved.workspaceId && saved.workspaceId !== workspaceId) return null;
  return saved;
}

export interface WorkspaceSessionHandle {
  readonly sessionId: string;
  readonly workspaceId: WorkspaceId;
  readonly folder: string;
  readonly generation: number;
  /** What was saved last time for this workspace; null for a first visit. */
  readonly saved: WorkspaceSession | null;
  state(): SessionState;
  /** Still the window's session, and not disposed. */
  isCurrent(): boolean;
  /**
   * Runs the restore. `live()` says whether its results may still be applied: false once
   * another session began or this one was disposed. Resolves to whether it completed as the
   * window's session (and is now active).
   */
  restore(work: (live: () => boolean) => Promise<void>): Promise<boolean>;
  /** Something the session remembers changed: saved (debounced) once the session is active. */
  markDirty(): void;
  /** Writes what is pending now. */
  flush(): Promise<void>;
  /** Saves what is pending and ends the session; nothing of it is applied or saved after. */
  dispose(): Promise<void>;
}

/**
 * How many times `flush` will write before giving up on reaching a quiet session.
 *
 * Each round is one write, so this is a bound on how long a closing window can be held, not a
 * retry count: a session that is genuinely quiet leaves after the first.
 */
const FLUSH_ROUNDS = 5;

export interface SessionCoordinatorOptions {
  /** Persists one workspace's record (`save_workspace_session`). */
  write(state: WorkspaceSession): Promise<unknown>;
  /** The snapshot of the window now, for the session being saved. */
  snapshot(owner: { folder: string; workspaceId: WorkspaceId }): WorkspaceSession;
  /**
   * Told of every record as it is made (before the write), to keep the window's in-memory
   * session in step: a folder reopened later in the run comes back as it was a moment ago.
   */
  written?(state: WorkspaceSession): void;
  /**
   * Told why a write failed, when one does.
   *
   * The failure is never passed on to whatever the user was doing -- the cost of a lost
   * session record is reopening a folder by hand, which is not worth interrupting anyone over
   * -- but it is not nothing either, and silence made "my tabs keep coming back wrong"
   * unanswerable. WS-6.2 gave the native side reasons worth telling apart: another window
   * holding the file for a moment is ordinary and passes, while a session file that cannot be
   * read at all means no record will be kept for the rest of this run.
   */
  onWriteFailed?(error: unknown): void;
  /** Debounce for saves (default 400 ms). */
  delay?: number;
}

/** The window's sessions: one at a time, the newest current. */
export function createSessionCoordinator(options: SessionCoordinatorOptions) {
  const delay = options.delay ?? 400;
  let generation = 0;
  let current: WorkspaceSessionHandle | null = null;

  function begin(input: {
    folder: string;
    workspaceId: WorkspaceId;
    saved: WorkspaceSession | null;
  }): WorkspaceSessionHandle {
    const previous = current;
    // The session left is saved as it was and ended before the new one exists.
    if (previous) void previous.dispose();
    const mine = ++generation;
    let state: SessionState = "created";
    let timer: ReturnType<typeof setTimeout> | null = null;
    let dirty = false;
    let writing: Promise<void> = Promise.resolve();
    /** The last record written, as text: one the same as this is already on disk. */
    let onDisk: string | null = null;
    const owner = { folder: input.folder, workspaceId: input.workspaceId };
    const saved =
      input.saved && (!input.saved.workspaceId || input.saved.workspaceId === input.workspaceId)
        ? input.saved
        : null;

    const move = (to: SessionState) => {
      if (!canMoveSession(state, to))
        throw new SessionError(`A session cannot go from ${state} to ${to}.`);
      state = to;
    };
    const live = () =>
      current === handle && mine === generation && state !== "disposing" && state !== "disposed";

    const write = (): Promise<void> => {
      if (timer) {
        clearTimeout(timer);
        timer = null;
      }
      if (!dirty || (state !== "active" && state !== "disposing")) return writing;
      dirty = false;
      const record = options.snapshot(owner);
      // A record the same as the one already written is not written again. The session is
      // asked for one at moments that are not changes -- when the window is hidden, and when a
      // session ends, because the cursor and the scroll positions move without marking it
      // dirty (ED-10) -- and alt-tabbing is no reason to rewrite the session file.
      const text = JSON.stringify(record);
      if (text === onDisk) return writing;
      onDisk = text;
      options.written?.(record);
      const ending = state === "disposing";
      if (!ending) move("saving");
      writing = writing
        .then(() => options.write(record))
        // A failed save is not worth interrupting anyone over: the cost is reopening by hand.
        // It is still said out loud, once per reason, so it can be answered.
        .then(
          () => undefined,
          (error: unknown) => {
            // It was not written after all: the next record is written whatever it says.
            onDisk = null;
            options.onWriteFailed?.(error);
          },
        )
        .finally(() => {
          if (state === "saving") move("active");
          // A change made while this write was on its way (ED-10): its timer fired during the
          // write, found the session saving, and was spent -- leaving the change unsaved, with
          // nothing to write it until something else changed. It is written now.
          if (dirty && !timer && state === "active") timer = setTimeout(() => void write(), delay);
        });
      return writing;
    };

    /**
     * Writes until the session has nothing pending, or until the bound says to stop.
     *
     * One write is not enough and neither are two. A write that settles while something changed
     * *during* it re-arms the debounce in `write`'s `finally`, and any fixed number of rounds can
     * have its last round settle exactly that way -- leaving a caller that has been told the
     * session is drained with a change still waiting on a timer.
     *
     * Whether that is late or lost depends on who asked, and `flush` is the caller that cannot
     * tell. On a live window a change left armed is merely late -- the timer fires and the record
     * catches up. On a window that is closing it is gone: the re-arm is guarded by
     * `state === "active"`, and the window does not live long enough to be active again. `flush`
     * is called on both, so it has to leave nothing armed either way.
     *
     * Bounded, because this runs on the path that closes a window: a session marking itself dirty
     * faster than a write completes must not be able to hold the window open. When the bound is
     * reached it writes once more, so the change on the floor is written rather than dropped.
     */
    const drain = async (): Promise<void> => {
      for (let round = 0; round < FLUSH_ROUNDS; round += 1) {
        await write();
        if (!dirty && !timer) return;
      }
      await write();
    };

    const handle: WorkspaceSessionHandle = {
      sessionId: `session-${mine}`,
      workspaceId: input.workspaceId,
      folder: input.folder,
      generation: mine,
      saved,
      state: () => state,
      isCurrent: live,
      async restore(work) {
        if (state !== "created")
          throw new SessionError(`A session is restored once (it is ${state}).`);
        move("restoring");
        // Read through a call: the state moves under the awaits below.
        const now = (): SessionState => state;
        try {
          await work(() => live() && now() === "restoring");
        } finally {
          if (live() && now() === "restoring") move("active");
        }
        return now() === "active" && live();
      },
      markDirty() {
        if (state === "disposing" || state === "disposed") return;
        dirty = true;
        // Not while restoring: the window's state is half-built and must not replace the record.
        if (state !== "active" && state !== "saving") return;
        if (!timer) timer = setTimeout(() => void write(), delay);
      },
      async flush() {
        // ED-10: until the session is quiet, not a fixed number of writes. See `drain`.
        //
        // Found as an intermittent `ui` failure -- `typing does not rewrite the session` seeing
        // two writes where it had drained to one -- which is this race from the outside.
        await drain();
      },
      async dispose() {
        if (state === "disposing" || state === "disposed") return writing;
        // Only a session that finished restoring has a state worth keeping.
        const keep = state === "active" || state === "saving";
        // Its record is taken afresh rather than only when something asked for a save (ED-10):
        // the cursor and the scroll positions move without marking the session dirty, so
        // leaving a folder with nothing else pending used to forget where the editors were.
        dirty = keep;
        move("disposing");
        if (current === handle) current = null;
        // One write, not `drain`. It looks like the path that would need draining most -- nothing
        // re-arms the debounce for a session that is disposing -- but `markDirty` refuses once
        // disposal has begun, so no new change can appear while this write is out. The change
        // that *was* pending, marked while the session was still saving, is what `write` writes
        // here. Mutation-tested: a drain here passes every test a single write passes.
        await write();
        move("disposed");
      },
    };
    current = handle;
    return handle;
  }

  return {
    begin,
    current: () => current,
    /** Writes the current session's pending state (the window is going away). */
    flush: () => current?.flush() ?? Promise.resolve(),
  };
}

export type SessionCoordinator = ReturnType<typeof createSessionCoordinator>;
