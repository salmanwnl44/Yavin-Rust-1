/**
 * How a workspace's terminals are shown (TERMINAL-04): the renderer's view state, apart from
 * the sessions themselves.
 *
 * ```text
 * TerminalService (sessions: identity, state, lifecycle)    <- the canonical owner
 *        ^ reads, commands
 * TerminalUi (view state: panes, focus, split, zoom, find,  <- this module, one per workspace
 *             bells, notices, matches; mounted views)
 *        ^ renders
 * TerminalPanel (tabs, layout) / TerminalView (one xterm)
 * ```
 *
 * It holds no session state of its own -- which sessions exist, and how they are, is always the
 * service's -- only which of them are on screen and how. Whenever the service's sessions change,
 * the panes are reconciled, so a pane never names a session that does not exist and the two
 * panes of a split never name the same one. It outlives the panel (one per workspace, for the
 * window), so leaving a workspace and coming back finds its terminals laid out as they were.
 *
 * The menus, the Explorer and the panel act on terminals through it -- explicitly, on this
 * workspace's terminals -- rather than through a window-wide message channel.
 */
import { nextTerminalName, zoomFontSize, type TerminalKeyAction } from "./terminal.ts";
import { samePathString } from "./resource.ts";
import { DEFAULT_LAYOUT, LAYOUT_LIMITS, type TerminalLayout } from "./terminalSettings.ts";
import type { TerminalId } from "./terminalProtocol.ts";
import type { TerminalService } from "./terminalService.ts";
import type { WorkspaceProfiles } from "./terminalProfiles.ts";
import { TerminalError } from "./terminalProtocol.ts";
import {
  describeShell,
  shellIntegrationHint,
  type ShellIntegrationHint,
  type TerminalShellState,
} from "./terminalShell.ts";

export type Pane = "primary" | "secondary";

/** What a mounted terminal view lets the panel and the menus do to it. */
export interface TerminalViewHandle {
  focus(): void;
  clear(): void;
  search(
    query: string,
    direction: "next" | "previous",
    settings: { caseSensitive: boolean; regex: boolean },
  ): void;
  endSearch(): void;
  copySelection(): void;
  paste(): void;
  selectAll(): void;
  hasSelection(): boolean;
}

export interface TerminalUiState {
  /** The session in the left (or only) pane. */
  readonly primary: TerminalId | null;
  /** The session in the right pane, when split; never the same as `primary`. */
  readonly secondary: TerminalId | null;
  /** Which pane the user is working in; always "primary" when not split. */
  readonly focused: Pane;
  /**
   * The terminal that has the keyboard, `null` when none does (TERMINAL-06). Not the same as
   * the focused pane, nor as the panel being visible: a terminal is shown long before it is
   * typed into. Its view reports it; commands that need a focused terminal read it here.
   */
  readonly keyboard: TerminalId | null;
  readonly splitRatio: number;
  readonly fontSize: number;
  /** The panel's height, in pixels (the window may show less of it). */
  readonly panelHeight: number;
  /** The find bar is open; `findRequest` changes each time it is asked for. */
  readonly finding: boolean;
  readonly findRequest: number;
  /** Changes each time the focused terminal is asked to take the keyboard (Focus Terminal). */
  readonly focusRequest: number;
  /** Terminals that rang while not on screen. */
  readonly bells: ReadonlySet<TerminalId>;
  /** A message about one terminal (the clipboard refused, input failed); never another's. */
  readonly notices: ReadonlyMap<TerminalId, string>;
  /** Each terminal's own search results. */
  readonly matches: ReadonlyMap<TerminalId, { index: number; count: number }>;

  /** Why no shell can be offered (no desktop application, detection failed). */
}

export interface TerminalUi {
  readonly service: TerminalService;
  getSnapshot(): TerminalUiState;
  subscribe(listener: () => void): () => void;
  /** The terminal the user is working in: the focused pane's. */
  focusedId(): TerminalId | null;
  /** The workspace's profiles (TERMINAL-05): how its terminals can be started. */
  readonly profiles: WorkspaceProfiles;
  /** Learns the machine's shells (discovery), once. */
  loadProfiles(): void;

  /** Starts a terminal (the first shell unless one is named) and shows it in the focused pane. */
  /**
   * Starts a terminal with a profile -- the one named, else the default chain (see
   * `WorkspaceProfiles.resolve`) -- and shows it in the focused pane. A profile asked for by
   * name that cannot launch throws its `TerminalError`; nothing is started.
   */
  newTerminal(options?: { profileId?: string; cwd?: string; show?: boolean }): TerminalId;
  /**
   * A terminal in `cwd` for an IDE action ("Open in Integrated Terminal"): one already there
   * -- running, its shell having reported (OSC 7) that it is in that very folder, and not busy
   * with a command -- is shown again; otherwise a new one starts there with the default
   * profile. A shell that does not report its folder is never assumed to still be where it
   * started.
   */
  openIn(cwd: string): TerminalId;
  /** Shows `id` -- focusing its pane if it is on screen, else in the focused pane. */
  activate(id: TerminalId): void;
  focusPane(pane: Pane): void;
  /** Moves the focused pane through the terminals, skipping the one in the other pane. */
  stepTerminal(delta: 1 | -1): void;
  stepPane(): void;
  /** Splits (a second terminal beside the first) or, if split, collapses to one pane. */
  toggleSplit(): void;
  setSplitRatio(ratio: number): void;
  setPanelHeight(height: number): void;
  close(id: TerminalId): void;
  /** Ends a terminal and everything it started, now (Kill Terminal). */
  kill(id: TerminalId): void;
  /**
   * Closes every terminal gently, as `close` does one.
   *
   * Kept beside `killAll` because teardown wants this one: disposing the service and leaving a
   * workspace are not the user asking for anything to be killed. "Kill All Terminals" is
   * `killAll` (TERM-7.2) -- it used to be this, which made it the opposite of the "Kill
   * Terminal" sitting next to it in the same menu.
   */
  closeAll(): void;
  /** Ends every terminal and everything they started, now (Kill All Terminals). */
  killAll(): void;
  rename(id: TerminalId, title: string): void;
  /**
   * Restart (the terminal's menu, the ended terminal's button): offered first to whoever runs
   * what the terminal runs -- a task's terminal is the task's to run again (`TaskService`),
   * through its checks -- and otherwise a new generation of the same shell.
   */
  restart(id: TerminalId): void;
  /**
   * Claims restarts: `handler` answers `true` for a terminal it restarts itself. One at a time
   * (the workspace's current task layer); the returned function lets go, if it is still that.
   */
  interceptRestart(handler: (id: TerminalId) => boolean): () => void;
  zoom(action: TerminalKeyAction): void;
  openFind(): void;
  /** Gives the focused terminal the keyboard once the panel shows it. */
  requestFocus(): void;
  closeFind(): void;
  setMatches(id: TerminalId, matches: { index: number; count: number }): void;
  ring(id: TerminalId): void;
  notice(id: TerminalId, message: string | null): void;
  /** A view saying its terminal took (`true`) or lost the keyboard. */
  setKeyboard(id: TerminalId, has: boolean): void;

  /** A mounted view; the returned function unregisters it (only if it is still that view). */
  registerView(id: TerminalId, handle: TerminalViewHandle): () => void;
  viewOf(id: TerminalId): TerminalViewHandle | undefined;
}

/**
 * What a workspace's terminal UI keeps across restarts (TERMINAL-07), through the workspace's
 * settings: its layout, and whether shells' integration is read. Without it, nothing is kept.
 */
export interface TerminalUiSettings {
  /** The layout to start with; `null` for the defaults. */
  layout: TerminalLayout | null;
  /** Called whenever the layout changes (the store writes it once it settles). */
  saveLayout(layout: TerminalLayout): void;
  /** Whether a terminal started now reads its shell's integration (OSC 7/133). */
  shellIntegration(): boolean;
  /**
   * Whether a terminal started now takes what it started with it on its shell's own exit
   * (TERM-6.2). Read at open, like `shellIntegration`: one already running keeps how it started.
   */
  killProcessTreeOnClose?(): boolean;
}

export function createTerminalUi(
  service: TerminalService,
  profiles: WorkspaceProfiles,
  settings?: TerminalUiSettings,
): TerminalUi {
  const listeners = new Set<() => void>();
  const layout = settings?.layout ?? DEFAULT_LAYOUT;
  const views = new Map<TerminalId, TerminalViewHandle>();
  /** Who restarts the terminals it runs itself (`interceptRestart`). */
  let restartHandler: ((id: TerminalId) => boolean) | null = null;
  let state: TerminalUiState = Object.freeze({
    primary: null,
    secondary: null,
    focused: "primary" as Pane,
    keyboard: null,
    splitRatio: layout.splitRatio,
    fontSize: layout.fontSize,
    panelHeight: layout.panelHeight,
    finding: false,
    findRequest: 0,
    focusRequest: 0,
    bells: new Set<TerminalId>(),
    notices: new Map<TerminalId, string>(),
    matches: new Map<TerminalId, { index: number; count: number }>(),
  });

  const sessionIds = () => service.getSnapshot().sessions.map((session) => session.sessionId);

  /** The panes made consistent with the sessions that exist. */
  const reconcile = (next: TerminalUiState): TerminalUiState => {
    const ids = sessionIds();
    const exists = (id: TerminalId | null): id is TerminalId => id !== null && ids.includes(id);
    let primary = exists(next.primary) ? next.primary : null;
    let secondary = exists(next.secondary) && next.secondary !== primary ? next.secondary : null;
    // The left pane went: the right one takes its place, and the split collapses.
    if (primary === null && secondary !== null) {
      primary = secondary;
      secondary = null;
    }
    if (primary === null) primary = ids.at(-1) ?? null;
    const focused: Pane = secondary === null ? "primary" : next.focused;
    const keep = <V>(map: ReadonlyMap<TerminalId, V>) =>
      [...map.keys()].every((id) => ids.includes(id))
        ? map
        : new Map([...map].filter(([id]) => ids.includes(id)));
    const bells = [...next.bells].every((id) => ids.includes(id))
      ? next.bells
      : new Set([...next.bells].filter((id) => ids.includes(id)));
    return {
      ...next,
      primary,
      secondary,
      focused,
      keyboard: exists(next.keyboard) ? next.keyboard : null,
      bells,
      notices: keep(next.notices),
      matches: keep(next.matches),
    };
  };

  const set = (patch: Partial<TerminalUiState>) => {
    const next = reconcile({ ...state, ...patch });
    const same = (Object.keys(next) as (keyof TerminalUiState)[]).every(
      (key) => next[key] === state[key],
    );
    if (same) return;
    const before = state;
    state = Object.freeze(next);
    if (
      settings &&
      (before.fontSize !== state.fontSize ||
        before.splitRatio !== state.splitRatio ||
        before.panelHeight !== state.panelHeight)
    )
      settings.saveLayout({
        fontSize: state.fontSize,
        splitRatio: state.splitRatio,
        panelHeight: state.panelHeight,
      });
    for (const listener of [...listeners]) {
      try {
        listener();
      } catch {
        /* One listener's failure is not the others'. */
      }
    }
  };

  // Sessions come and go in the service (closed here, exited, another view's action): the
  // panes follow.
  service.subscribe(() => set({}));

  const focusedId = () => (state.focused === "secondary" ? state.secondary : state.primary);

  /** Puts `id` in the focused pane (never making the two panes the same session). */
  const show = (id: TerminalId) => {
    if (id === state.primary) return set({ focused: "primary" });
    if (id === state.secondary) return set({ focused: "secondary" });
    if (state.focused === "secondary" && state.secondary !== null) set({ secondary: id });
    else set({ primary: id });
  };

  const unring = (id: TerminalId | null) => {
    if (id === null || !state.bells.has(id)) return;
    const bells = new Set(state.bells);
    bells.delete(id);
    set({ bells });
  };

  const ui: TerminalUi = {
    service,
    getSnapshot: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    focusedId,

    profiles,
    loadProfiles() {
      profiles.load();
    },

    newTerminal(options = {}) {
      let profile = null;
      let integration: ShellIntegrationHint | undefined;
      try {
        const entry = profiles.resolve(options.profileId);
        profile = entry.profile;
        integration = shellIntegrationHint(entry.kind, entry.profile.executable);
      } catch (error) {
        // A profile asked for by name is never swapped for another.
        if (options.profileId !== undefined) throw error;
        // With none asked for and none launchable (no shell found, or no native side at all),
        // the terminal still opens: the native side says why, in its own typed error.
        if (!(error instanceof TerminalError)) throw error;
      }
      // Turned off (TERMINAL-07): the shell's signals are not read. The setting is read when a
      // terminal starts; one already running keeps how it started.
      if (settings && !settings.shellIntegration())
        integration = { integration: "disabled", pathStyle: integration?.pathStyle ?? "posix" };
      const id = service.open({
        title: nextTerminalName(
          service.getSnapshot().sessions.map((session) => session.title),
          profile?.name ?? "Terminal",
        ),
        profile,
        ...(options.cwd ? { cwd: options.cwd } : {}),
        ...(integration ? { integration } : {}),
        // TERM-6.2, read once here for the same reason integration is: a terminal ends the way
        // it started, so changing the setting does not change terminals already running.
        ...(settings?.killProcessTreeOnClose?.() ? { killProcessTreeOnClose: true as const } : {}),
      });
      if (options.show !== false) show(id);
      else set({});
      return id;
    },

    openIn(cwd) {
      const here = service
        .getSnapshot()
        .sessions.find(
          (session) =>
            session.state === "Running" &&
            session.shell.reported?.kind === "local" &&
            samePathString(session.shell.reported.path, cwd) &&
            session.shell.commandState !== "executing",
        );
      if (!here) return ui.newTerminal({ cwd });
      ui.activate(here.sessionId);
      return here.sessionId;
    },

    activate(id) {
      show(id);
      unring(id);
    },
    focusPane(pane) {
      if (pane === "secondary" && state.secondary === null) return;
      set({ focused: pane });
      unring(focusedId());
    },
    stepTerminal(delta) {
      const other = state.focused === "secondary" ? state.primary : state.secondary;
      const ids = sessionIds().filter((id) => id !== other);
      if (ids.length < 2) return;
      const at = ids.indexOf(focusedId() as TerminalId);
      ui.activate(ids[((at === -1 ? 0 : at) + delta + ids.length) % ids.length]);
      views.get(focusedId() as TerminalId)?.focus();
    },
    stepPane() {
      if (state.secondary === null) return;
      ui.focusPane(state.focused === "primary" ? "secondary" : "primary");
      views.get(focusedId() as TerminalId)?.focus();
    },
    toggleSplit() {
      if (state.secondary !== null) return set({ secondary: null, focused: "primary" });
      if (state.primary === null) ui.newTerminal();
      const other =
        sessionIds()
          .filter((id) => id !== state.primary)
          .at(-1) ?? ui.newTerminal({ show: false });
      set({ secondary: other, focused: "primary" });
    },
    setPanelHeight(height) {
      const [min, max] = LAYOUT_LIMITS.panelHeight;
      set({ panelHeight: Math.round(Math.max(min, Math.min(height, max))) });
    },
    setSplitRatio(ratio) {
      set({ splitRatio: Math.max(0.2, Math.min(ratio, 0.8)) });
    },
    close(id) {
      views.delete(id);
      void service.close(id).catch(() => undefined);
    },
    kill(id) {
      views.delete(id);
      void service.kill(id).catch(() => undefined);
    },
    closeAll() {
      for (const id of sessionIds()) ui.close(id);
    },
    killAll() {
      for (const id of sessionIds()) ui.kill(id);
    },
    rename(id, title) {
      service.rename(id, title);
    },
    restart(id) {
      if (restartHandler?.(id)) return;
      views.get(id)?.clear();
      service.restart(id);
    },
    interceptRestart(handler) {
      restartHandler = handler;
      return () => {
        if (restartHandler === handler) restartHandler = null;
      };
    },
    zoom(action) {
      set({ fontSize: zoomFontSize(state.fontSize, action) });
    },
    openFind() {
      set({ finding: true, findRequest: state.findRequest + 1 });
    },
    requestFocus() {
      set({ focusRequest: state.focusRequest + 1 });
    },
    closeFind() {
      set({ finding: false });
    },
    setMatches(id, matches) {
      const current = state.matches.get(id);
      if (current && current.index === matches.index && current.count === matches.count) return;
      set({ matches: new Map(state.matches).set(id, matches) });
    },
    ring(id) {
      // Only a terminal that is not in front is worth marking.
      if (id === focusedId() || state.bells.has(id)) return;
      set({ bells: new Set(state.bells).add(id) });
    },
    setKeyboard(id, has) {
      if (has) set({ keyboard: id });
      else if (state.keyboard === id) set({ keyboard: null });
    },
    notice(id, message) {
      if ((state.notices.get(id) ?? null) === message) return;
      const notices = new Map(state.notices);
      if (message === null) notices.delete(id);
      else notices.set(id, message);
      set({ notices });
    },

    registerView(id, handle) {
      views.set(id, handle);
      return () => {
        if (views.get(id) === handle) views.delete(id);
      };
    },
    viewOf: (id) => views.get(id),
  };
  return ui;
}

/** The status line's message for one terminal: its own notice, else its state. */
export function statusOf(
  ui: TerminalUiState,
  session:
    | {
        sessionId: TerminalId;
        state: string;
        error: string | null;
        shell?: TerminalShellState;
      }
    | undefined,
): string {
  if (!session) return "";
  const notice = ui.notices.get(session.sessionId);
  if (notice) return notice;
  if (session.state === "Running") {
    // What the shell itself reported (TERMINAL-05A), when it reports anything.
    const shell = session.shell && describeShell(session.shell);
    return shell ? `Running · ${shell}` : "Running";
  }
  if (session.state === "Failed") return session.error ?? "The terminal failed.";
  return "";
}
