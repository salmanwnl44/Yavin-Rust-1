import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import type { ReactNode } from "react";
import { TerminalView, type TerminalViewIde } from "../terminal/TerminalView";
import { TerminalProfilesDialog } from "../terminal/TerminalProfilesDialog";
import type { TerminalKeyAction } from "../../services/terminal";
import type { TerminalId } from "../../services/terminalProtocol";
import { statusOf } from "../../services/terminalUi";
import { describeReportedCwd } from "../../services/terminalShell";
import { terminalSettings } from "../../services/workspaces";
import {
  useTerminalSessions,
  useTerminalUi,
  useTerminalUiState,
} from "../../services/terminalHooks";
import { PANEL_VIEWS, readActiveView, saveActiveView, stepView } from "../../services/panel/views";
import type { PanelViewId } from "../../services/panel/views";
import { clampToViewport } from "../../services/panel/menuPosition";
import { ProblemsView } from "../panel/views/ProblemsView";
import { problemCounts, problemsVersion, subscribeProblems } from "../../services/panel/problems";
import { OutputView } from "../panel/views/OutputView";
import { DebugConsoleView } from "../panel/views/DebugConsoleView";
import type { DebugService } from "../../services/debug/service";
import { PortsView } from "../panel/views/PortsView";
import type { DialogRequest } from "../ui/AppDialog";
import { TestingView } from "../panel/views/TestingView";
import { useWorkspaceTestingPlatform } from "../../services/testing/useTestingPlatform";

const MIN_HEIGHT = 120;

function Icon({ path, size = 12 }: { path: string; size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d={path} />
    </svg>
  );
}

const icons = {
  plus: "M12 5v14M5 12h14",
  split: "M3 3h18v18H3zM12 3v18",
  clear: "M4 7h16M9 7V5h6v2M6 7l1 13h10l1-13",
  find: "M11 4a7 7 0 100 14 7 7 0 000-14zM20 20l-4-4",
  close: "M18 6L6 18M6 6l12 12",
  chevron: "M6 9l6 6 6-6",
  up: "M18 15l-6-6-6 6",
  down: "M6 9l6 6 6-6",
  maximize: "M15 3h6v6M9 21H3v-6M21 3l-7 7M3 21l7-7",
  restore: "M4 14h6v6M20 10h-6V4",
  terminal: "M4 17l6-5-6-5M12 19h8",
};

/** The panel's own toolbar buttons, kept uniform. */
function ToolButton({
  label,
  path,
  onClick,
  disabled,
  active,
}: {
  label: string;
  path: string;
  onClick: () => void;
  disabled?: boolean;
  active?: boolean;
}) {
  return (
    <button
      title={label}
      aria-label={label}
      disabled={disabled}
      onClick={onClick}
      className={`rounded p-1 transition-colors disabled:opacity-30 ${
        active ? "bg-indigo-950/60 text-indigo-300" : "hover:bg-[#151515] hover:text-zinc-200"
      }`}
    >
      <Icon path={path} />
    </button>
  );
}

export function TerminalPanel({
  hidden,
  onClose,
  isMaximized,
  onToggleMaximize,
  request,
  trusted,
  onManageTrust,
  onDialog,
  activeFile,
  onOpenProblem,
  onQuickFixProblem,
  canQuickFix,
  ide,
  debugService,
  workspaceFolder,
  extensionViews = [],
}: {
  hidden: boolean;
  onClose: () => void;
  isMaximized: boolean;
  onToggleMaximize: () => void;
  /**
   * What to show, when something outside the panel has asked. The `nonce` is what makes a
   * repeated request work: asking twice for the same view is a real request both times.
   */
  request?: { nonce: number; view?: PanelViewId; channel?: string };
  /** Whether the folder is trusted; Problems cannot run anything without it. */
  trusted?: boolean;
  onManageTrust?: () => void;
  /** The Ports view's two stop questions go through the app's own dialog (ED-4.3). */
  onDialog: (request: DialogRequest) => void;
  /** The file in the editor, for the Problems view's "current file only" toggle. */
  activeFile?: string;
  /** Opens a file at a position, for clicking a problem. */
  onOpenProblem?: (file: string, line: number, column: number) => void;
  /** Quick Fix at a diagnostic (WS13): navigate there and open the editor's code-action menu. */
  onQuickFixProblem?: (file: string, line: number, column: number) => void;
  /** Whether an eligible LSP server offers code actions for a file (gates the Quick Fix action). */
  canQuickFix?: (file: string) => boolean;
  /**
   * The IDE's side of its terminals (TERMINAL-06): opening printed file paths, the IDE's own
   * keys, and revealing a terminal's folder in the Explorer. Without it a terminal is a plain
   * terminal.
   */
  ide?: TerminalViewIde & { revealFolder(id: TerminalId): void };
  /** The workspace's debugger, for the Debug Console (IDE-05). */
  debugService?: DebugService;
  /** The open folder, for the Test Explorer's framework detection (WS5); null when none is open. */
  workspaceFolder?: string | null;
  /** Extensions' panel views (IDE-08): extra tabs after Yavin's own; content made by the window. */
  extensionViews?: readonly { id: string; label: string; content: ReactNode }[];
}) {
  // Re-renders the tab strip as diagnostics change, so the badge stays accurate.
  const problemsRevision = useSyncExternalStore(
    subscribeProblems,
    problemsVersion,
    problemsVersion,
  );
  const [activeTab, setActiveTabState] = useState<PanelViewId>(readActiveView);
  // The Test Explorer's view-model for this folder (WS5): detects the framework and runs it
  // through the authorized runner. Null until a folder is open and its markers are read.
  const testingPlatform = useWorkspaceTestingPlatform(
    workspaceFolder ?? null,
    debugService ?? null,
  );
  // The failed-test count, for the tab badge (like VS Code). Reactive so it tracks runs.
  const failedTests = useSyncExternalStore(
    (listener) => testingPlatform?.subscribe(listener) ?? (() => {}),
    () => testingPlatform?.getViewState().summary?.failed ?? 0,
    () => 0,
  );
  /** An extension's panel view in front, instead of one of Yavin's own (IDE-08). */
  const [extensionTab, setExtensionTabState] = useState<string | null>(null);
  const shownExtension = extensionViews.find((one) => one.id === extensionTab) ?? null;
  const setActiveTab = useCallback((id: PanelViewId) => {
    setActiveTabState(id);
    saveActiveView(id);
  }, []);

  // The workspace's terminals (TERMINAL-04): the sessions are its TerminalService's, how they
  // are shown -- panes, split, focus, zoom, find, bells, notices -- is its TerminalUi's. Both
  // outlive this panel, which is remounted per workspace and only renders them.
  const ui = useTerminalUi();
  const service = ui.service;
  const sessions = useTerminalSessions(service);
  const view = useTerminalUiState(ui);
  const { primary, secondary, focused, splitRatio, fontSize, finding, bells } = view;
  // Kept across restarts by the workspace's TerminalUi (TERMINAL-07); a smaller window shows
  // less of it, without changing what is kept.
  const height = Math.max(MIN_HEIGHT, Math.min(view.panelHeight, window.innerHeight - 160));
  // How terminals can start (TERMINAL-05): the workspace's profiles, built-in and its own.
  const profileState = useSyncExternalStore(
    ui.profiles.subscribe,
    ui.profiles.getSnapshot,
    ui.profiles.getSnapshot,
  );
  const launchable = profileState.profiles.filter((entry) => entry.available);
  /** No shell can be offered: no desktop application, or discovery failed. */
  const missing = profileState.error !== null;

  // What is this panel's alone, and fine to lose on a remount.
  const [shellMenu, setShellMenu] = useState(false);
  const [managing, setManaging] = useState(false);
  const [find, setFind] = useState("");
  const [caseSensitive, setCaseSensitive] = useState(false);
  const [regex, setRegex] = useState(false);
  /** The context menu, and the terminal it was opened on: every item acts on that one. */
  const [menu, setMenu] = useState<{ x: number; y: number; id: TerminalId } | null>(null);
  const [renaming, setRenaming] = useState<TerminalId | null>(null);

  const tabRefs = useRef(new Map<string, HTMLButtonElement | null>());
  const findInput = useRef<HTMLInputElement>(null);
  const body = useRef<HTMLDivElement>(null);

  useEffect(() => ui.loadProfiles(), [ui]);

  // "Show Git Output", the status bar's counts and the Terminal menu all land here. Keyed on
  // the nonce so asking for the same view twice actually switches to it both times.
  const [channel, setChannel] = useState<string | undefined>(undefined);
  useEffect(() => {
    if (!request?.nonce) return;
    if (request.channel) setChannel(request.channel);
    setActiveTab(request.view ?? (request.channel ? "output" : "terminal"));
  }, [request?.nonce, request?.view, request?.channel, setActiveTab]);

  // Find in Terminal, from anywhere: the terminal view, with the find box selected.
  useEffect(() => {
    if (!view.findRequest) return;
    setActiveTab("terminal");
    window.setTimeout(() => findInput.current?.select(), 0);
  }, [view.findRequest, setActiveTab]);

  // Focus Terminal, from anywhere: the terminal view, and the terminal in front takes the
  // keyboard once it is laid out.
  // A request made before this panel mounted (in another visit to the workspace) is not
  // taken again: coming back must not move the keyboard.
  const focusHandled = useRef(view.focusRequest);
  useEffect(() => {
    if (view.focusRequest === focusHandled.current || hidden) return;
    focusHandled.current = view.focusRequest;
    setActiveTab("terminal");
    const frame = window.requestAnimationFrame(() => {
      const id = ui.focusedId();
      if (id) ui.viewOf(id)?.focus();
    });
    return () => window.cancelAnimationFrame(frame);
  }, [view.focusRequest, hidden, setActiveTab, ui]);

  // Closing anything that floats above the terminal when focus moves elsewhere.
  useEffect(() => {
    if (!menu && !shellMenu) return;
    const dismiss = () => {
      setMenu(null);
      setShellMenu(false);
    };
    window.addEventListener("mousedown", dismiss);
    window.addEventListener("keydown", dismiss);
    return () => {
      window.removeEventListener("mousedown", dismiss);
      window.removeEventListener("keydown", dismiss);
    };
  }, [menu, shellMenu]);

  /**
   * Opening the panel with no terminals starts one. Deliberately keyed on the panel becoming
   * visible on the terminal view rather than on mounting or on the session count reaching zero:
   * a hidden panel starts nothing, and killing your last terminal leaves the view empty with a
   * way to start another rather than spawning the shell you just closed. A workspace that has
   * terminals (a remount) starts none. (The panel itself stays open either way -- it holds
   * Problems, Output and Ports too.)
   */
  const pendingAutoCreate = useRef(true);
  const known = profileState.loaded;
  useEffect(() => {
    if (hidden) {
      pendingAutoCreate.current = true;
      return;
    }
    if (sessions.length) pendingAutoCreate.current = false;
    if (!pendingAutoCreate.current || sessions.length || !known) return;
    if (activeTab !== "terminal") return;
    pendingAutoCreate.current = false;
    // Without a shell (the browser preview) the view still explains why, in place.
    ui.newTerminal();
  }, [hidden, known, sessions.length, ui, activeTab]);

  /** The terminal the toolbar acts on: the focused pane's. */
  const focusedId = focused === "secondary" ? secondary : primary;
  const handleOf = (id: TerminalId | null) => (id === null ? undefined : ui.viewOf(id));
  const shown = secondary !== null ? [primary, secondary] : [primary];

  /** Per-view tab counts. Memoised on the diagnostics version: counting walks every
   * diagnostic, and the panel re-renders on every Find keystroke and terminal state change. */
  const counts = useMemo(() => problemCounts(), [problemsRevision]);
  const badges: Record<PanelViewId, number> = {
    // Errors and warnings, matching VS Code's badge; informational entries are not counted.
    problems: counts.error + counts.warning,
    output: 0,
    debug: 0,
    terminal: sessions.length > 1 ? sessions.length : 0,
    ports: 0,
    test: failedTests,
  };

  const search = (
    query: string,
    direction: "next" | "previous",
    options = { caseSensitive, regex },
  ) => handleOf(focusedId)?.search(query, direction, options);
  const closeFind = () => {
    ui.closeFind();
    handleOf(focusedId)?.endSearch();
  };
  /** The focused terminal's own results: another pane's never show here. */
  const matches = (focusedId && view.matches.get(focusedId)) || { index: -1, count: 0 };

  const shortcut = (action: TerminalKeyAction) => {
    if (action === "find") ui.openFind();
    else if (action === "new") ui.newTerminal();
    else if (action === "split") ui.toggleSplit();
    else if (action === "next") ui.stepTerminal(1);
    else if (action === "previous") ui.stepTerminal(-1);
    else if (action === "pane-next" || action === "pane-previous") ui.stepPane();
    else ui.zoom(action);
  };

  /** Drag the top edge of the panel, or the divider between split terminals. */
  const drag = (event: React.MouseEvent, mode: "panel" | "split") => {
    event.preventDefault();
    const startY = event.clientY;
    const startX = event.clientX;
    const startHeight = height;
    const width = body.current?.clientWidth ?? 1;
    const startRatio = splitRatio;
    const move = (moved: MouseEvent) => {
      if (mode === "panel") {
        const next = startHeight + (startY - moved.clientY);
        ui.setPanelHeight(Math.max(MIN_HEIGHT, Math.min(next, window.innerHeight - 160)));
      } else {
        ui.setSplitRatio(startRatio + (moved.clientX - startX) / width);
      }
    };
    const stop = () => {
      window.removeEventListener("mousemove", move);
      window.removeEventListener("mouseup", stop);
    };
    window.addEventListener("mousemove", move);
    window.addEventListener("mouseup", stop);
  };

  /** The context menu's items, each acting on the terminal it was opened on. */
  const menuItems = (id: TerminalId) => {
    const handle = ui.viewOf(id);
    const ended = (service.get(id)?.state ?? "Exited") !== "Running";
    return [
      { label: "Copy", run: () => handle?.copySelection(), enabled: !!handle?.hasSelection() },
      { label: "Paste", run: () => handle?.paste(), enabled: !ended },
      { label: "Select All", run: () => handle?.selectAll(), enabled: true },
      { label: "Clear", run: () => handle?.clear(), enabled: true },
      { label: "Find", run: () => ui.openFind(), enabled: true },
      { label: "Split Terminal", run: () => ui.toggleSplit(), enabled: !missing },
      { label: "Rename", run: () => setRenaming(id), enabled: true },
      {
        label: "Reveal Current Folder in Explorer",
        run: () => ide?.revealFolder(id),
        enabled: !!ide,
      },
      { label: "Restart", run: () => ui.restart(id), enabled: true },
      { label: "Close Terminal", run: () => ui.close(id), enabled: true },
      { label: "Kill Terminal", run: () => ui.kill(id), enabled: true },
      // TERM-7.2: the kill path, like the "Kill Terminal" above it. This called `closeAll`,
      // the gentle path -- so the menu offered two items named Kill, one of which did not.
      { label: "Kill All Terminals", run: () => ui.killAll(), enabled: sessions.length > 1 },
    ];
  };
  const openMenuItems = menu ? menuItems(menu.id) : [];

  /** The status line: the focused terminal's own, never another's. */
  const focusedSession = sessions.find((session) => session.sessionId === focusedId);
  const status = statusOf(view, focusedSession);
  // Where the shell says it is (TERMINAL-05A): only what it reported, never guessed.
  const folder =
    focusedSession?.state === "Running" ? describeReportedCwd(focusedSession.shell) : "";

  return (
    <div
      hidden={hidden}
      style={{ height: isMaximized ? "85vh" : height }}
      className="flex shrink-0 flex-col border-t border-[#181818] bg-[#030303] text-[12px] select-none"
    >
      {/* Drag the top edge to resize */}
      <div
        role="separator"
        aria-label="Resize panel"
        onMouseDown={(event) => drag(event, "panel")}
        className="h-1 shrink-0 cursor-row-resize hover:bg-indigo-500/40"
      />

      {/* Panel tabs and actions */}
      <div className="flex h-8 shrink-0 items-center justify-between border-b border-[#141414] bg-[#050505] px-3">
        <div
          role="tablist"
          aria-label="Panel views"
          className="flex items-center gap-4 text-[11px] font-medium"
        >
          {PANEL_VIEWS.map((tab) => (
            <button
              key={tab.id}
              role="tab"
              id={`panel-tab-${tab.id}`}
              aria-controls="panel-view"
              aria-selected={activeTab === tab.id && !shownExtension}
              // Roving tabindex: a tablist is one tab stop, and the arrow keys move within
              // it. Leaving every tab focusable put five stops between the panel and its
              // contents.
              tabIndex={activeTab === tab.id ? 0 : -1}
              ref={(element) => {
                if (activeTab === tab.id) tabRefs.current.set(tab.id, element);
              }}
              // Arrow keys move between views, as they must inside a tablist, and give the
              // next/previous-view commands somewhere to live.
              onKeyDown={(event) => {
                if (event.key !== "ArrowRight" && event.key !== "ArrowLeft") return;
                event.preventDefault();
                const next = stepView(activeTab, event.key === "ArrowRight" ? 1 : -1);
                setActiveTab(next);
                // Focus follows selection, or focus and selection drift apart and the next
                // arrow press moves from the wrong place.
                requestAnimationFrame(() => tabRefs.current.get(next)?.focus());
              }}
              onClick={() => {
                setExtensionTabState(null);
                setActiveTab(tab.id);
              }}
              className={`relative flex items-center gap-1.5 pb-1 transition-colors ${
                activeTab === tab.id
                  ? "font-semibold text-white"
                  : "text-zinc-500 hover:text-zinc-300"
              }`}
            >
              <span>{tab.label}</span>
              {/* The count of what a view is holding, like VS Code's Problems badge. Views
                  with nothing to report show no badge at all rather than a zero. */}
              {badges[tab.id] > 0 && (
                <span
                  aria-label={`${badges[tab.id]} in ${tab.label}`}
                  className="rounded-full bg-indigo-600 px-1.5 text-[9.5px] leading-4 font-semibold text-white"
                >
                  {badges[tab.id]}
                </span>
              )}
              {activeTab === tab.id && !shownExtension && (
                <span className="absolute right-0 bottom-0 left-0 h-[2px] rounded-full bg-indigo-500" />
              )}
            </button>
          ))}
          {extensionViews.map((tab) => (
            <button
              key={tab.id}
              role="tab"
              aria-selected={shownExtension?.id === tab.id}
              tabIndex={-1}
              onClick={() => setExtensionTabState(tab.id)}
              className={`relative flex items-center gap-1.5 pb-1 transition-colors ${
                shownExtension?.id === tab.id
                  ? "font-semibold text-white"
                  : "text-zinc-500 hover:text-zinc-300"
              }`}
            >
              <span>{tab.label.toUpperCase()}</span>
              {shownExtension?.id === tab.id && (
                <span className="absolute right-0 bottom-0 left-0 h-[2px] rounded-full bg-indigo-500" />
              )}
            </button>
          ))}
        </div>

        <div className="flex items-center gap-1 text-zinc-500">
          {activeTab === "terminal" && !shownExtension && (
            <>
              <ToolButton
                label="New Terminal"
                path={icons.plus}
                disabled={missing}
                onClick={() => ui.newTerminal()}
              />
              <div className="relative">
                <ToolButton
                  label="Choose a shell"
                  path={icons.chevron}
                  disabled={missing}
                  active={shellMenu}
                  onClick={() => setShellMenu((open) => !open)}
                />
                {shellMenu && (
                  <div
                    role="menu"
                    aria-label="Shells"
                    onMouseDown={(event) => event.stopPropagation()}
                    className="absolute right-0 bottom-full z-20 mb-1 min-w-[170px] rounded border border-[#222222] bg-[#0a0a0a] py-1 shadow-lg"
                  >
                    {profileState.profiles.map((entry) => (
                      <button
                        key={entry.profile.id}
                        role="menuitem"
                        disabled={!entry.available}
                        title={entry.available ? entry.profile.executable : (entry.reason ?? "")}
                        onClick={() => {
                          setShellMenu(false);
                          ui.newTerminal({ profileId: entry.profile.id });
                        }}
                        className="block w-full px-3 py-1 text-left text-[11px] text-zinc-300 hover:bg-[#161616] hover:text-white disabled:opacity-40 disabled:hover:bg-transparent"
                      >
                        {entry.profile.name}
                      </button>
                    ))}
                    <div role="separator" className="my-1 h-px bg-[#1c1c1c]" />
                    <button
                      role="menuitem"
                      onClick={() => {
                        setShellMenu(false);
                        setManaging(true);
                      }}
                      className="block w-full px-3 py-1 text-left text-[11px] text-zinc-400 hover:bg-[#161616] hover:text-white"
                    >
                      Manage Profiles…
                    </button>
                  </div>
                )}
              </div>
              <ToolButton
                label={secondary !== null ? "Unsplit Terminal" : "Split Terminal"}
                path={icons.split}
                disabled={missing}
                active={secondary !== null}
                onClick={() => ui.toggleSplit()}
              />
              <ToolButton
                label="Clear Terminal"
                path={icons.clear}
                disabled={missing}
                onClick={() => handleOf(focusedId)?.clear()}
              />
              <ToolButton
                label="Find in Terminal"
                path={icons.find}
                disabled={missing}
                active={finding}
                onClick={() => (finding ? closeFind() : ui.openFind())}
              />
            </>
          )}
          <ToolButton
            label={isMaximized ? "Restore Panel" : "Maximize Panel"}
            path={isMaximized ? icons.restore : icons.maximize}
            onClick={onToggleMaximize}
          />
          <ToolButton label="Close Panel" path={icons.close} onClick={onClose} />
        </div>
      </div>

      {/* Terminal tabs */}
      {activeTab === "terminal" && !shownExtension && sessions.length > 0 && (
        <div
          role="tablist"
          aria-label="Terminals"
          className="flex h-7 shrink-0 items-center gap-1 overflow-x-auto border-b border-[#141414] bg-[#040404] px-2"
        >
          {sessions.map((session) => (
            <div
              key={session.sessionId}
              className={`group flex h-5 shrink-0 items-center gap-1.5 rounded px-2 text-[11px] transition-colors ${
                shown.includes(session.sessionId)
                  ? "bg-[#161616] text-zinc-100"
                  : "text-zinc-500 hover:text-zinc-300"
              }`}
            >
              <Icon path={icons.terminal} size={10} />
              {renaming === session.sessionId ? (
                <input
                  autoFocus
                  aria-label="Rename terminal"
                  defaultValue={session.title}
                  onBlur={(event) => {
                    const name = event.target.value.trim();
                    if (name && service.get(session.sessionId)) ui.rename(session.sessionId, name);
                    setRenaming(null);
                  }}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") event.currentTarget.blur();
                    if (event.key === "Escape") setRenaming(null);
                  }}
                  className="w-24 rounded border border-indigo-500 bg-black px-1 text-[11px] text-zinc-100 outline-none"
                />
              ) : (
                <button
                  role="tab"
                  aria-selected={session.sessionId === focusedId}
                  title={`Profile: ${session.profileName ?? "the default shell"}`}
                  onClick={() => ui.activate(session.sessionId)}
                  onDoubleClick={() => setRenaming(session.sessionId)}
                  className="max-w-[150px] truncate"
                >
                  {session.title}
                </button>
              )}
              {bells.has(session.sessionId) && (
                <span title="This terminal rang" className="text-amber-400">
                  •
                </span>
              )}
              <button
                aria-label={`Close ${session.title}`}
                title={`Close ${session.title}`}
                onClick={() => ui.close(session.sessionId)}
                className="text-zinc-600 opacity-0 group-hover:opacity-100 hover:text-zinc-200"
              >
                <Icon path={icons.close} size={9} />
              </button>
            </div>
          ))}
        </div>
      )}

      {/* Find bar */}
      {activeTab === "terminal" && !shownExtension && finding && (
        <div
          role="search"
          aria-label="Terminal search"
          className="flex h-8 shrink-0 items-center gap-1.5 border-b border-[#141414] bg-[#060606] px-3"
        >
          <input
            ref={findInput}
            aria-label="Find in terminal"
            placeholder="Find"
            value={find}
            onChange={(event) => {
              setFind(event.target.value);
              search(event.target.value, "next");
            }}
            onKeyDown={(event) => {
              if (event.key === "Enter") search(find, event.shiftKey ? "previous" : "next");
              if (event.key === "Escape") {
                closeFind();
                handleOf(focusedId)?.focus();
              }
            }}
            className="w-56 rounded border border-[#222222] bg-[#0a0a0a] px-2 py-0.5 text-[11px] text-zinc-100 placeholder:text-zinc-600 focus:border-indigo-500 focus:outline-none"
          />
          <button
            aria-label="Match case"
            title="Match case"
            aria-pressed={caseSensitive}
            onClick={() => {
              const next = !caseSensitive;
              setCaseSensitive(next);
              search(find, "next", { caseSensitive: next, regex });
            }}
            className={`rounded px-1.5 py-0.5 font-mono text-[11px] ${
              caseSensitive
                ? "bg-indigo-950/60 text-indigo-300"
                : "text-zinc-500 hover:text-zinc-300"
            }`}
          >
            Aa
          </button>
          <button
            aria-label="Use regular expression"
            title="Use regular expression"
            aria-pressed={regex}
            onClick={() => {
              const next = !regex;
              setRegex(next);
              search(find, "next", { caseSensitive, regex: next });
            }}
            className={`rounded px-1.5 py-0.5 font-mono text-[11px] ${
              regex ? "bg-indigo-950/60 text-indigo-300" : "text-zinc-500 hover:text-zinc-300"
            }`}
          >
            .*
          </button>
          <span role="status" className="min-w-[80px] text-[11px] text-zinc-500">
            {!find ? "" : matches.count ? `${matches.index + 1} of ${matches.count}` : "No results"}
          </span>
          <button
            aria-label="Previous match"
            title="Previous match"
            onClick={() => search(find, "previous")}
            className="rounded p-1 text-zinc-400 hover:bg-[#151515] hover:text-zinc-200"
          >
            <Icon path={icons.up} size={11} />
          </button>
          <button
            aria-label="Next match"
            title="Next match"
            onClick={() => search(find, "next")}
            className="rounded p-1 text-zinc-400 hover:bg-[#151515] hover:text-zinc-200"
          >
            <Icon path={icons.down} size={11} />
          </button>
          <button
            aria-label="Close find"
            onClick={closeFind}
            className="ml-auto rounded p-1 text-zinc-500 hover:bg-[#151515] hover:text-zinc-200"
          >
            <Icon path={icons.close} size={10} />
          </button>
        </div>
      )}

      {/* Body */}
      <div
        ref={body}
        id="panel-view"
        role="tabpanel"
        aria-labelledby={`panel-tab-${activeTab}`}
        className="min-h-0 flex-1 bg-black"
      >
        <div hidden={activeTab !== "terminal"} className="relative flex h-full min-h-0">
          {/* Every terminal closed. The panel stays (Problems, Output and Ports live here
              too), so this view needs its own way back rather than relying on the panel
              being torn down and rebuilt. */}
          {!sessions.length && !missing && (
            <section
              aria-label="No terminals"
              className="flex h-full flex-1 flex-col items-center justify-center gap-3"
            >
              <p className="text-[11.5px] text-zinc-500">No terminals are running.</p>
              <button
                onClick={() => ui.newTerminal()}
                disabled={!launchable.length}
                className="rounded bg-indigo-600 px-3 py-1 text-[11px] font-medium text-white hover:bg-indigo-500 disabled:opacity-40"
              >
                New Terminal
              </button>
            </section>
          )}
          {sessions.map((session) => {
            const position = shown.indexOf(session.sessionId);
            return (
              <div
                key={session.sessionId}
                hidden={position === -1}
                // Clicking or tabbing into a pane makes it the one the toolbar acts on,
                // so Clear and Find follow the pane the user is actually working in.
                onFocusCapture={() =>
                  position !== -1 && ui.focusPane(position === 0 ? "primary" : "secondary")
                }
                style={
                  secondary !== null && position !== -1
                    ? { width: `${(position === 0 ? splitRatio : 1 - splitRatio) * 100}%` }
                    : undefined
                }
                className={`h-full min-h-0 min-w-0 ${secondary !== null && position !== -1 ? "" : "flex-1"}`}
              >
                <TerminalView
                  session={session}
                  service={service}
                  ui={ui}
                  hasSplit={secondary !== null}
                  visible={
                    !hidden && !shownExtension && activeTab === "terminal" && position !== -1
                  }
                  fontSize={fontSize}
                  onShortcut={shortcut}
                  ide={ide}
                  onContextMenu={(at) => {
                    // The menu belongs to this terminal, whichever pane it is in.
                    ui.activate(session.sessionId);
                    setMenu({ ...at, id: session.sessionId });
                  }}
                />
              </div>
            );
          })}
          {secondary !== null && (
            <div
              role="separator"
              aria-label="Resize split"
              onMouseDown={(event) => drag(event, "split")}
              style={{ left: `${splitRatio * 100}%` }}
              className="absolute top-0 bottom-0 -ml-[3px] w-[6px] cursor-col-resize bg-transparent hover:bg-indigo-500/40"
            />
          )}
        </div>
        {!hidden && !shownExtension && activeTab === "problems" && (
          <ProblemsView
            trusted={trusted !== false}
            onManageTrust={onManageTrust}
            activeFile={activeFile}
            onOpen={onOpenProblem}
            onQuickFix={onQuickFixProblem}
            canQuickFix={canQuickFix}
          />
        )}
        {!hidden && !shownExtension && activeTab === "output" && (
          <OutputView initialChannel={channel} />
        )}
        {!hidden && !shownExtension && activeTab === "debug" && (
          <DebugConsoleView service={debugService} />
        )}
        {!hidden && !shownExtension && activeTab === "ports" && <PortsView onDialog={onDialog} />}
        {!hidden && !shownExtension && activeTab === "test" && (
          <TestingView
            platform={testingPlatform}
            onOpen={(file, line) => onOpenProblem?.(file, line ?? 1, 1)}
            onDebugStarted={() => setActiveTab("debug")}
          />
        )}
        {!hidden && shownExtension && (
          <div className="h-full overflow-y-auto">{shownExtension.content}</div>
        )}
      </div>

      {menu && (
        <div
          role="menu"
          aria-label="Terminal actions"
          // Kept inside the window. The panel sits at the bottom of the screen, so a menu
          // placed at the pointer runs off the edge and its last items become unclickable --
          // which is exactly what happened when this menu gained one more entry.
          style={clampToViewport(menu, openMenuItems.length)}
          onMouseDown={(event) => event.stopPropagation()}
          className="fixed z-50 min-w-[160px] rounded border border-[#222222] bg-[#0a0a0a] py-1 shadow-xl"
        >
          {openMenuItems.map((item) => (
            <button
              key={item.label}
              role="menuitem"
              disabled={!item.enabled}
              onClick={() => {
                setMenu(null);
                item.run();
              }}
              className="block w-full px-3 py-1 text-left text-[11px] text-zinc-300 hover:bg-[#161616] hover:text-white disabled:opacity-40 disabled:hover:bg-transparent"
            >
              {item.label}
            </button>
          ))}
        </div>
      )}

      {managing && (
        <TerminalProfilesDialog
          profiles={ui.profiles}
          settings={terminalSettings}
          onLaunch={(profileId) => {
            try {
              ui.newTerminal({ profileId });
            } catch {
              /* The dialog only offers profiles that can start. */
            }
          }}
          onClose={() => setManaging(false)}
        />
      )}

      {activeTab === "terminal" && !shownExtension && status && (
        <p
          role="status"
          aria-live="polite"
          className={`shrink-0 truncate border-t border-[#141414] bg-[#050505] px-3 py-1 text-[10.5px] ${
            status.startsWith("Running") ? "text-zinc-500" : "text-rose-300"
          }`}
        >
          {status}
          {folder && (
            <span data-testid="terminal-folder" title={folder} className="ml-3 text-zinc-600">
              {folder}
            </span>
          )}
        </p>
      )}
    </div>
  );
}
