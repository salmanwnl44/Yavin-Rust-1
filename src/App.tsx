import { AppDialog } from "./components/ui/AppDialog";
import type { MenuItem } from "./components/ui/ContextMenu";
import type { DocumentNotice, MarkdownMode } from "./components/layout/EditorArea";
import type { MarkdownLink } from "./services/markdownLinks";
import type { MarkdownPreviewHandle } from "./components/layout/MarkdownPreview";
import type { DialogRequest } from "./components/ui/AppDialog";
import type { EditorHandle, EditorState, EditorAction } from "./editor/editorTypes";
import { TEST_HOOKS } from "./editor/testHooks.ts";
import { createEditorViews } from "./services/editorViews";
import { createNavigationHistory, type NavLocation } from "./services/navigationHistory";
import { matchesShortcut, shortcutLabel } from "./services/commands";
import type { AppCommand } from "./services/commands";
import { useTerminalUiState } from "./services/terminalHooks";
import { terminalFolder } from "./services/terminalShell";
import {
  editorTerminalCwd,
  revealableFolderOnDisk,
  resolvePathLink,
  terminalCwdFor,
  watchFinishedCommands,
} from "./services/terminalIde";
import type { TerminalId, WorkspaceId } from "./services/terminalProtocol";
import type { TerminalSessionView } from "./services/terminalService";
import React, {
  useState,
  useEffect,
  useCallback,
  useMemo,
  useRef,
  useSyncExternalStore,
  Component,
  lazy,
  Suspense,
} from "react";
import { TitleBar } from "./components/layout/TitleBar";
import { ActivityBar } from "./components/layout/ActivityBar";
import { LocalHistoryPanel } from "./components/localgit/LocalHistoryPanel"; // LG-08
import { Sidebar } from "./components/layout/Sidebar";
import { EditorArea, MARKDOWN_MODES } from "./components/layout/EditorArea";
const TerminalPanel = lazy(() =>
  import("./components/layout/TerminalPanel").then((module) => ({
    default: module.TerminalPanel,
  })),
);
import { StatusBar } from "./components/layout/StatusBar";
import { CommandPalette } from "./components/command-palette/CommandPalette";
import { AIAssistantPanel } from "./components/ai/AIAssistantPanel";
import { SearchPanel } from "./components/layout/SearchPanel";
import type { Replacement } from "./components/layout/SearchPanel";
import { SourceControlPanel } from "./components/layout/SourceControlPanel";
import { DiffEditor } from "./components/layout/DiffEditor";
import type { DiffDocument } from "./components/layout/DiffEditor";
import type { SearchHit } from "./services/search";
import type { PanelViewId } from "./services/panel/views";
import { folderKey } from "./services/paths";
import {
  EMPTY_SESSION,
  forgetFolder,
  lastFolder,
  provideSessionParts,
  readSession,
  RECENT_FOLDERS,
  windowSessions,
  workspaceIn,
} from "./services/session";
import { savedFor, viewStateOf } from "./services/workspaceSession";
import { workspaceIdOf } from "./services/workspaceManager";
import type { Session, WorkspaceSession } from "./services/session";
import { cloneRepository } from "./services/git/clone";
import { hasBackend, readTrust, TRUST_UNAVAILABLE, UNKNOWN_TRUST } from "./services/trust";
import type { TrustState } from "./services/trust";
import { WorkspaceTrustDialog } from "./components/trust/WorkspaceTrustDialog";

import { isTauri } from "@tauri-apps/api/core";
import type { EditorTab, OpenTab, RecentFile } from "./types";
import {
  createDocumentService,
  decode as decodeDocumentText,
  DocumentError,
  documentStatus,
  sameAsDocumentText,
} from "./services/documents";
import type { DocumentIO, DocumentService, TextDocument } from "./services/documents";
import { languageLabel } from "./services/language";
import {
  native,
  onResourceChanges,
  onWorkspaceOpening,
  onWatcherStatus,
  PARTIAL_COPY_HINT,
  refreshWhenWritten,
} from "./services/native";
import { createWatchTracker } from "./services/resourceEvents";
import {
  asRecoveryHealth,
  asRecoveryReport,
  describeRecovery,
  describeRecoveryHealth,
} from "./services/recovery";
import { createOutputChannel } from "./services/panel/output";
import { isWithin, remapPath, validateEntryName } from "./services/workspace";
import { createFileSystemExplorerProvider } from "./services/explorerProvider";
import type { FileSystemExplorerProvider } from "./services/explorerProvider";
import { createExplorerStore } from "./services/explorerStore";
import {
  buildDecorations,
  bumpGitRevision,
  guardedAffecting,
  sameDecorations,
  useActiveRepoId,
  useTotalChanges,
} from "./services/git";
import type { Decorations } from "./services/git";
import { findFiles, hitOffset, listFiles } from "./services/search";
import { createCursorStatus } from "./services/cursorStatus";
import { createLspManager } from "./services/lsp/manager";
import { describeStatus } from "./services/lsp/manager";
import { createNativeTransport, nativeAvailability } from "./services/lsp/nativeTransport";
import { applyWorkspaceEdit } from "./services/lsp/workspaceEdit";
import { lspPath } from "./services/lsp/uris";
import type { WorkspaceEditHost } from "./services/lsp/workspaceEdit";
import { flattenSymbols } from "./services/lsp/symbols";
import { createOutlineStore, toOutline } from "./services/lsp/outline";
import { OutlineSection, SymbolCrumbs } from "./components/layout/Outline";
import type { DocumentSymbol, SymbolInformation } from "./services/lsp/protocol";
import { LineIndex } from "./services/lsp/positions";
import { applyExtensionEdit } from "./services/extensions/documentEdit";
import { browserWindowFocus, tauriWindowFocus } from "./services/windowFocus";
import { createPromptService } from "./services/extensions/prompts";
import { ExtensionPrompt } from "./components/extensions/ExtensionPrompt";
import type { LanguageFeaturesHost, HierarchyKind } from "./editor/lspMonaco";
import { codeActionCapable } from "./editor/lspMonaco";
import type { Hierarchy, HierarchyItem } from "./services/lsp/hierarchy";
import { HierarchyView } from "./components/layout/HierarchyView";
import type { EditorRange } from "./editor/editorTypes";
import type { PaletteSymbol, SymbolScope } from "./components/command-palette/CommandPalette";
import { clearProblems, publishProblems } from "./services/panel/problems";
import {
  breakpoints,
  currentGit,
  declarativeContributions,
  extensionDecorations,
  extensionStatusBar,
  extensionWebviews,
  extensionProviders,
  extensionInstaller,
  extensionRegistry,
  marketplace,
  onExtensionMessage,
  provideExtensionWindow,
  setPermissionReview,
  settings,
  keybindings,
  terminalSettings,
  terminalProfiles,
  useWorkspace,
  workspaces,
} from "./services/workspaces";
import { createBlameCache, blameToken } from "./services/git/blame";
import { gitRevision, subscribeGitRevision } from "./services/git/revision";
import type { BlameAnnotationSource } from "./editor/blameMonaco";
import { createConflictSession, type ConflictSession } from "./services/git/conflictSession";
import { ConflictEditor } from "./components/layout/ConflictEditor";
import type { Repository } from "./services/git/repository";
import { EDITOR_SETTINGS } from "./editor/editorSettings";
import { useEditorSettings } from "./editor/useEditorSettings";
import type { SettingDefinition } from "./services/settings/settings";
import { SettingsView } from "./components/settings/SettingsView";
import { KeyboardShortcutsView } from "./components/settings/KeyboardShortcutsView";
import { RunPanel } from "./components/layout/RunPanel";
import { DebugPanel } from "./components/layout/DebugPanel";
import {
  ExtensionContainerPanel,
  ExtensionsPanel,
  ExtensionViewSection,
  type ExtensionsViewCommand,
} from "./components/layout/ExtensionsPanel";
import { ExtensionDetails } from "./components/extensions/ExtensionDetails";
import {
  MARKETPLACE_AUTO_CHECK,
  MARKETPLACE_SOURCE,
  MARKETPLACE_RECOMMENDATIONS,
} from "./services/extensions/marketplace/setup";
import { APP_VERSION } from "./appVersion";
import { PREVIEW_AI_ASSISTANT, PREVIEW_LOCAL_HISTORY } from "./services/previewFeatures";
import { saveAllProblem, saveEach } from "./services/saveAll";
import type { SaveAllItem, SaveAllOutcome } from "./services/saveAll";
import { unsavedAction, unsavedQuestion } from "./services/unsavedPrompt";
import type { UnsavedAction, UnsavedContext } from "./services/unsavedPrompt";
import { deleteEach, deleteProblem, outermost } from "./services/explorerDelete";
import { ExtensionError } from "./services/extensions/errors";
import { describeNotice } from "./services/extensions/lifecycle";
import { asInstalled } from "./services/extensions/marketplace/provenance";
import { registryRefusal, registryTrust } from "./services/extensions/marketplace/registryTrust";
import { discoverInstalledOnce } from "./services/extensions/discovery";
import { followContributedThemes } from "./editor/themes";
import { iconThemes } from "./services/extensions/iconThemes";
import { panelOfTab, webviewTabId } from "./services/extensions/webviews";
import { documentInfoOf } from "./services/extensions/documentInfo";
import { describeCapability } from "./services/extensions/permissions";
import type {
  DocumentEvent as ExtensionDocumentEvent,
  DocumentInfo,
  FileChange,
} from "./services/extensions/window";
import { commandRegistry } from "./services/commandRegistry";
import { DebugError } from "./services/debug/errors";
import type { ResourceUri } from "./services/resource";
import { containsPath } from "./services/resource";
import { TaskError } from "./services/tasks/errors";
import { isFinal, type TaskRun } from "./services/tasks/service";
import { createOverlayTracker } from "./services/localgit/overlays";
import { fileUri, formatUri, resourceId } from "./services/resource";
import { createBackupKeeper } from "./services/backups";
import type { BackupIO, BackupKeeper } from "./services/backups";
import { createAutoSaver } from "./services/autosave";
import { createDialogQueue } from "./services/dialogQueue";
import type { AutoSaver } from "./services/autosave";
import { loadMinimapPreferences, saveMinimapPreferences } from "./services/minimapPreferences";
import type { MinimapPreferences } from "./services/minimapPreferences";

/**
 * The Document Model's disk: the guarded native commands, each one a Module 03 operation with
 * its Module 04 recovery intent. The only way an open document reaches a file.
 */
const documentIO: DocumentIO = {
  read: (path) => native("read_file_content", { path }),
  write: (path, expected, content) => native("write_file_guarded", { path, expected, content }),
  create: (path, content) => native("create_file_with_content", { path, content }),
  readOnly: (path) => native("is_read_only", { path }),
};

/**
 * Hot exit's store: the unsaved text of every open document, kept natively beside the session
 * (ED-1). Never on the path a save takes -- a backup that cannot be written is reported, and
 * the editor carries on.
 */
const backupIO: BackupIO = {
  write: (record) => native("backup_write", { backup: record }),
  list: (workspace) => native("backup_list", { workspace }),
  clear: (workspace, key) => native("backup_clear", { workspace, key }),
};

const WELCOME_TAB: OpenTab = { id: "welcome", name: "Welcome", path: "welcome" };
/** Numbers dialog requests, so each gets its own dialog element (see `dialogKey`). */
let dialogCount = 0;

/** What the session keeps of the Explorer. */
interface ExplorerSessionState {
  expanded: string[];
  scroll: number;
  selected: string[];
  focused: string | null;
}
const NO_EXPLORER_STATE: ExplorerSessionState = {
  expanded: [],
  scroll: 0,
  selected: [],
  focused: null,
};
const explorerStateOf = (state: WorkspaceSession): ExplorerSessionState => ({
  expanded: state.expanded,
  scroll: state.scroll,
  selected: state.selected ?? [],
  focused: state.focused ?? null,
});
const NO_ROOTS: never[] = [];
/** What a Markdown preview's images are, by extension (`read_image_file` allows only these). */
const IMAGE_TYPES: Record<string, string> = {
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  svg: "image/svg+xml",
  bmp: "image/bmp",
  ico: "image/x-icon",
  avif: "image/avif",
};
/**
 * Commands that act on the editor's text. From the keyboard they run only while the editor
 * has it; elsewhere the key is the focused control's (see the window's key handler).
 */
const EDITOR_KEY_COMMANDS = [
  "selection.line",
  "selection.duplicate",
  "selection.copyLineUp",
  "selection.copyLineDown",
  "selection.moveLineUp",
  "selection.moveLineDown",
  "edit.deleteLine",
  "edit.toggleComment",
  "edit.indent",
  "edit.outdent",
  // Language features: F2 in the Explorer renames a file, not a symbol.
  "lsp.definition",
  "lsp.references",
  "lsp.rename",
  "lsp.format",
  "lsp.quickFix",
  "lsp.suggest",
  "lsp.nextProblem",
];
// Error boundary to prevent white/black screen crashes
class ErrorBoundary extends Component<
  React.PropsWithChildren,
  { hasError: boolean; error: Error | null }
> {
  constructor(props: React.PropsWithChildren) {
    super(props);
    this.state = { hasError: false, error: null };
  }
  static getDerivedStateFromError(error: Error) {
    return { hasError: true, error };
  }
  componentDidCatch(error: Error, errorInfo: React.ErrorInfo) {
    console.error("Yavin UI Error:", error, errorInfo);
  }
  render() {
    if (this.state.hasError) {
      return (
        <div className="flex h-screen w-screen flex-col items-center justify-center bg-[#000000] text-zinc-300 p-6 font-sans">
          <div className="max-w-md rounded-xl border border-red-900/50 bg-red-950/20 p-6 flex flex-col gap-3 text-center">
            <span className="text-3xl text-red-500">⚠</span>
            <h2 className="text-base font-semibold text-white">Yavin UI Runtime Notice</h2>
            <p className="text-xs text-zinc-400 font-mono text-left bg-black/60 p-3 rounded overflow-auto max-h-32">
              {this.state.error?.toString()}
            </p>
            <button
              onClick={() => this.setState({ hasError: false, error: null })}
              className="mt-2 rounded-lg bg-indigo-600 px-4 py-1.5 text-xs font-medium text-white hover:bg-indigo-500"
            >
              Recover UI
            </button>
          </div>
        </div>
      );
    }
    return this.props.children;
  }
}

export default function App() {
  const editorRef = useRef<EditorHandle>(null);
  const previewRef = useRef<MarkdownPreviewHandle>(null);
  /** The editor's cursor for the status bar, outside React state (see `cursorStatus.ts`). */
  const cursorStatus = useRef(createCursorStatus()).current;
  /**
   * The editor's own state per document -- undo history, selection, scroll -- which is not the
   * document's (see `services/editorViews.ts`).
   */
  const views = useRef(createEditorViews()).current;
  /**
   * Back / Forward navigation history (WS25): the trail of places the user jumped to -- Go to
   * Definition, references, a search hit, a breadcrumb -- that the Back and Forward commands
   * walk. Not the document's and not the editor's; see `services/navigationHistory.ts`.
   */
  const navHistory = useRef(createNavigationHistory()).current;
  const navState = useSyncExternalStore(navHistory.subscribe, navHistory.snapshot);
  const [editorState, setEditorState] = useState<EditorState>({
    canUndo: false,
    canRedo: false,
    selected: false,
  });
  /**
   * The window's one dialog slot, as a queue (FEXT-6.3): a request made while one is showing
   * waits its turn rather than replacing it. `setDialog` keeps its shape for its many callers --
   * asking for a dialog -- but a second ask no longer dismisses the first.
   */
  const dialogs = useRef(createDialogQueue<DialogRequest>()).current;
  const dialog = useSyncExternalStore(dialogs.subscribe, dialogs.showing);
  const setDialog = useCallback(
    (request: DialogRequest) => void dialogs.request(request),
    [dialogs],
  );
  /**
   * One dialog element per request. A dialog's `submit` may open the next one (pick a remote,
   * then name the branch): that one must not be closed, or cleared, by the first as it closes
   * itself -- which is what a shared element and an unconditional clear did.
   */
  const dialogKeys = useRef(new WeakMap<DialogRequest, number>());
  const dialogKey = (request: DialogRequest) => {
    let key = dialogKeys.current.get(request);
    if (key === undefined) {
      key = ++dialogCount;
      dialogKeys.current.set(request, key);
    }
    return key;
  };
  /** The Settings view (IDE-03) is shown in the editor's place. */
  const [settingsOpen, setSettingsOpen] = useState(false);
  /** The Keyboard Shortcuts view (WS20) is shown in the editor's place, like Settings. */
  const [keybindingsOpen, setKeybindingsOpen] = useState(false);
  // WS20: re-render when a keyboard-shortcut override changes, so the command list (palette,
  // menus, welcome hints) recomputes each command's effective key through the registry.
  const [, setBindingTick] = useState(0);
  const [paletteMode, setPaletteMode] = useState<
    "files" | "commands" | "symbols" | "workspaceSymbols"
  >("files");
  const [workspacePath, setWorkspacePath] = useState("");
  /** The open folder, readable outside render (what a backup is filed under: ED-1). */
  const workspacePathRef = useRef("");
  workspacePathRef.current = workspacePath;
  /** Whether the startup restore has settled: hot exit waits for it (ED-1). */
  const [started, setStarted] = useState(false);
  /**
   * The Explorer Provider (`services/explorerProvider.ts`): what the Explorer shows, as a
   * projection of the filesystem -- listings, per-folder state, watcher changes applied where
   * they show. The window keeps no tree of its own; it renders the provider's projection.
   */
  const explorerProviderRef = useRef<FileSystemExplorerProvider | null>(null);
  explorerProviderRef.current ??= createFileSystemExplorerProvider({
    list: (path) => native("list_workspace_files", { path, maxDepth: 1 }),
  });
  const explorer = explorerProviderRef.current;
  const explorerRevision = useSyncExternalStore(explorer.subscribe, explorer.revision);
  // Every root, the same array for as long as nothing in any of them changed.
  const explorerRoots = useMemo(() => explorer.projections(), [explorer, explorerRevision]);
  /** The open folder as the Explorer's root has it -- the listing's own spelling. */
  const rootPath = useCallback(() => explorer.getRootNodes()[0]?.path ?? null, [explorer]);
  const [quickOpen, setQuickOpen] = useState<{ files: string[]; note: string } | null>(null);
  /**
   * The Document Model (`services/documents.ts`): the one owner of open files' contents, their
   * versions, whether they are saved and what happened to them on disk. The editor, search and
   * Source Control read its text through `buffers()`; nothing here keeps a copy of its own.
   */
  const documentsRef = useRef<DocumentService | null>(null);
  documentsRef.current ??= createDocumentService(documentIO, {
    base: () => (explorerProviderRef.current?.projection() ? rootPath() : null),
  });
  const documents = documentsRef.current;
  /**
   * The untitled tabs the session put back for a folder, by the key it recorded (ED-1.2): how
   * a backup record finds the tab waiting for its text. Held with the folder it belongs to, so
   * a folder opened afterwards with no session of its own cannot adopt the previous one's tabs.
   */
  const restoredUntitled = useRef<{ folder: string; keys: ReadonlyMap<string, string> }>({
    folder: "",
    keys: new Map(),
  });
  // Hot exit (ED-1): what is typed and not saved is kept outside the file, a second behind,
  // and offered back when the folder is opened again.
  const backupsRef = useRef<BackupKeeper>(undefined);
  backupsRef.current ??= createBackupKeeper(documents, backupIO, {
    workspace: () => workspacePathRef.current ?? "",
    report: (error) => console.warn("A backup of unsaved work could not be kept:", error),
  });
  const backups = backupsRef.current;
  /**
   * Autosave (ED-1.1): with `files.autoSave` on, a change reaches its file on its own, so the
   * editor's memory is never the only copy. The policy is the service's -- which documents it
   * declines to touch, and when -- and the window only tells it what it cannot read itself:
   * the folder whose settings apply, and the read-only files the user chose to edit anyway.
   */
  const autoSaveContextRef = useRef<{
    workspace: WorkspaceId | null;
    editAnyway: ReadonlySet<string>;
  }>({ workspace: null, editAnyway: new Set() });
  const autoSaveFocusRef = useRef<ReturnType<typeof browserWindowFocus>>(undefined);
  if (autoSaveFocusRef.current === undefined)
    autoSaveFocusRef.current = isTauri() ? tauriWindowFocus() : browserWindowFocus();
  const autoSaverRef = useRef<AutoSaver>(undefined);
  autoSaverRef.current ??= createAutoSaver(documents, settings, autoSaveFocusRef.current, {
    workspace: () => autoSaveContextRef.current.workspace,
    unlocked: (doc) => autoSaveContextRef.current.editAnyway.has(doc.id),
    report: (error) => setError(`Autosave could not write the file: ${String(error)}`),
  });
  // Like the backup keeper, it lives as long as the window does: StrictMode would stop one
  // disposed from an effect and leave it stopped, and there is nothing after the window to
  // autosave for.
  const autoSaver = autoSaverRef.current;
  // The window redraws when what it shows about documents changes -- a tab's dirty marker, a
  // status, a document opened or closed -- not for every keystroke: the editor showing the
  // document subscribes to its text on its own (`CodeEditor`).
  const documentState = useSyncExternalStore(documents.subscribe, documents.stateRevision);
  /** The open documents' text, read when it is needed rather than passed down as it changes. */
  const readBuffers = useCallback(() => documents.buffers(), [documents]);
  /** Whether the file's open document has edits its file does not hold; false when not open. */
  const hasUnsavedEdits = useCallback(
    (path: string) => documents.get(path)?.dirty ?? false,
    [documents],
  );
  const workspaceRevision = useRef(0);
  const [decorations, setDecorations] = useState<Decorations>({
    files: new Map(),
    folders: new Set(),
  });
  const [openTabs, setTabs] = useState<OpenTab[]>([WELCOME_TAB]);
  // What each tab shows about its document is read from the document, never stored twice.
  // EXT-31: extensions' webview panels, each a tab of its own.
  const webviewPanels = useSyncExternalStore(
    extensionWebviews.subscribe,
    extensionWebviews.getSnapshot,
  );
  /** Whether `path` is a file the open folder does not contain (ED-2). No folder: everything. */
  const outsideWorkspace = (path: string | null | undefined) => {
    if (!path) return false;
    const root = workspacePath.replace(/[\\/]+$/, "");
    if (!root) return true;
    const same = (a: string) => (navigator.platform.startsWith("Win") ? a.toLowerCase() : a);
    const inside = `${same(root)}/`;
    return !same(path.replace(/\\/g, "/")).startsWith(inside);
  };
  const tabs: EditorTab[] = openTabs.map((tab) => {
    const panelKey = panelOfTab(tab.id);
    if (panelKey) {
      const panel = webviewPanels.find((one) => one.key === panelKey);
      return { ...tab, name: panel?.title || tab.name, dirty: false };
    }
    const doc = tab.id === "welcome" ? undefined : documents.get(tab.path);
    // ED-2.1: a file outside the open folder looks like any other tab, so a Save As goes
    // somewhere the user may not expect and Reveal, the Explorer and Source Control all have
    // nothing to do with it. From the document's own path, not from the tab's: an untitled
    // document saved elsewhere changes path, and the tab follows it.
    const outside = Boolean(doc?.path) && outsideWorkspace(doc?.path);
    return doc
      ? { ...tab, name: doc.name, dirty: doc.dirty, status: documentStatus(doc), outside }
      : { ...tab, dirty: false };
  });
  const [activeTabId, setActiveTabId] = useState("welcome");
  const [recentFiles, setRecentFiles] = useState<RecentFile[]>([]);
  /** The folders opened before, and what each looked like. See `services/session.ts`. */
  const [session, setSession] = useState<Session>(EMPTY_SESSION);
  /** What the explorer looks like now, kept out of render: it changes on every scroll. */
  const explorerRef = useRef<ExplorerSessionState>(NO_EXPLORER_STATE);
  /**
   * The session as it stands now, which is not the same as `session`: that is React state for
   * the recent list, updated only when the list itself changes, while this tracks every save
   * so that reopening a folder restores what it had a moment ago rather than at startup.
   */
  const sessionRef = useRef<Session>(EMPTY_SESSION);
  /** Kept in step with `session`, so both the list and the lookups see the same thing. */
  const rememberSession = useCallback((next: Session) => {
    sessionRef.current = next;
    setSession(next);
  }, []);
  const [error, setError] = useState<string | null>(null);
  const [isSidebarOpen, setIsSidebarOpen] = useState(true);
  const [isTerminalOpen, setIsTerminalOpen] = useState(false);
  // Once opened, the panel stays mounted and is only hidden, so shells keep running.
  const [wasTerminalOpened, setWasTerminalOpened] = useState(false);

  /** Shows or hides the panel, mounting it the first time it is needed. */
  const showTerminal = useCallback((next: boolean | ((open: boolean) => boolean)) => {
    setIsTerminalOpen((open) => {
      const shown = typeof next === "function" ? next(open) : next;
      if (shown) setWasTerminalOpened(true);
      return shown;
    });
  }, []);
  const [isTerminalMaximized, setIsTerminalMaximized] = useState(false);

  const [isAIOpen, setIsAIOpen] = useState(false);
  const [isCommandPaletteOpen, setIsCommandPaletteOpen] = useState(false);
  const [activeActivityTab, setActiveActivityTab] = useState("explorer");
  const [diff, setDiff] = useState<DiffDocument | null>(null);
  // WS10: the dedicated three-way conflict editor's session, when resolving a conflicted file.
  const [conflictSession, setConflictSession] = useState<ConflictSession | null>(null);
  // WS14/WS15: the open hierarchy session (call: callers/callees, or type: supertypes/subtypes),
  // shown in one shared side drawer; `kind` picks the view's labels.
  const [hierarchy, setHierarchy] = useState<{ session: Hierarchy; kind: HierarchyKind } | null>(
    null,
  );
  useEffect(
    () => () =>
      setHierarchy((current) => {
        current?.session.dispose();
        return null;
      }),
    [workspacePath],
  );
  // Dispose the session when the workspace changes (or the app unmounts) — no leaked listeners.
  useEffect(
    () => () =>
      setConflictSession((session) => {
        session?.dispose();
        return null;
      }),
    [workspacePath],
  );
  /**
   * What the panel has been asked to show, if anything.
   *
   * Carries a `nonce` because the value alone is not enough: asking for the same channel or
   * view twice in a row set identical state, React bailed out, the prop never changed and the
   * panel's effect never re-ran -- so "Show Git Output" worked once per session and did
   * nothing afterwards.
   */
  const [panelRequest, setPanelRequest] = useState<{
    nonce: number;
    view?: PanelViewId;
    channel?: string;
  }>({ nonce: 0 });

  /** Workspace Trust: owned natively, mirrored here so the UI can reflect and change it. */
  const [trust, setTrust] = useState<TrustState>(UNKNOWN_TRUST);
  const [trustDialog, setTrustDialog] = useState<"prompt" | "manage" | null>(null);
  // Re-read whenever the open folder changes: the decision is per folder.
  useEffect(() => {
    let cancelled = false;
    // Until the new folder's decision is read, no decision is what is known -- and that is
    // Restricted. Keeping the folder before's answer showed trust that was never asked for.
    setTrust(UNKNOWN_TRUST);
    readTrust()
      .then((next) => {
        if (cancelled) return;
        setTrust(next);
        // An undecided folder is the only thing that raises the prompt unbidden.
        if (!next.decided) setTrustDialog("prompt");
      })
      .catch(() => {
        if (cancelled) return;
        // A browser preview has no backend, runs nothing, and so has nothing to gate. Anything
        // else that cannot read the trust state has not read it -- and a folder whose decision
        // is unknown is Restricted, not trusted. Saying otherwise put the window's own badge,
        // its terminals and its extensions panel on the wrong side of a question nobody
        // answered.
        setTrust(hasBackend() ? TRUST_UNAVAILABLE : { ...UNKNOWN_TRUST, trusted: true });
      });
    return () => {
      cancelled = true;
    };
  }, [workspacePath]);

  const showPanelView = useCallback((view: PanelViewId, channel?: string) => {
    setPanelRequest((previous) => ({ nonce: previous.nonce + 1, view, channel }));
  }, []);
  /** Shows the panel on its terminals. */
  const revealTerminals = useCallback(() => {
    showTerminal(true);
    showPanelView("terminal");
  }, [showTerminal, showPanelView]);
  /**
   * Starts a terminal in the workspace in front -- through its TerminalUi, never a window-wide
   * channel -- and shows it, optionally in a folder ("Open in Integrated Terminal").
   */
  const openTerminal = useCallback(
    (cwd?: string) => {
      revealTerminals();
      workspaces.current().services.terminalUi.newTerminal(cwd ? { cwd } : {});
    },
    [revealTerminals],
  );
  /**
   * A terminal in `cwd` for an IDE action (Explorer, editor): one already there is shown again,
   * else one starts there (`TerminalUi.openIn`).
   */
  const openTerminalIn = useCallback(
    (cwd: string) => {
      revealTerminals();
      workspaces.current().services.terminalUi.openIn(cwd);
    },
    [revealTerminals],
  );
  const [searchFocus, setSearchFocus] = useState(0);
  const [replaceRequest, setReplaceRequest] = useState(0);
  /** How the editor's minimap looks: its right-click menu and View › Minimap change it. */
  const [minimap, setMinimap] = useState<MinimapPreferences>(loadMinimapPreferences);
  const changeMinimap = useCallback((change: Partial<MinimapPreferences>) => {
    setMinimap((previous) => {
      const next = { ...previous, ...change };
      saveMinimapPreferences(next);
      return next;
    });
  }, []);
  /** How each Markdown document is shown (editor, preview, both), by document id. */
  const [markdownModes, setMarkdownModes] = useState<ReadonlyMap<string, MarkdownMode>>(new Map());
  /** Read-only files the user chose to edit anyway, by document id: the choice lasts while open. */
  const [editAnyway, setEditAnyway] = useState<ReadonlySet<string>>(new Set());
  const [pendingHit, setPendingHit] = useState<SearchHit | null>(null);
  const hasUnsavedChanges = tabs.some((tab) => tab.dirty);
  const totalGitChanges = useTotalChanges();
  const activeRepoId = useActiveRepoId();

  // A diff view has no identity of its own tying it to the repository it came
  // from (DiffEditor is keyed only by diff content, never by repository -- see
  // the Git UI Architecture plan's Gap 1), so switching the active repository
  // without clearing it would leave a previous repository's diff -- including
  // its live, functioning hunk-staging buttons -- displayed and operable while
  // every other visible surface shows the newly-active repository.
  const lastActiveRepoIdRef = useRef(activeRepoId);
  useEffect(() => {
    if (lastActiveRepoIdRef.current !== activeRepoId) {
      lastActiveRepoIdRef.current = activeRepoId;
      setDiff(null);
    }
  }, [activeRepoId]);

  useEffect(() => {
    if (!hasUnsavedChanges) return;
    const beforeUnload = (event: BeforeUnloadEvent) => {
      event.preventDefault();
      event.returnValue = "";
    };
    window.addEventListener("beforeunload", beforeUnload);
    let disposed = false;
    let unlisten: (() => void) | undefined;
    if (isTauri()) {
      import("@tauri-apps/api/window")
        .then(({ getCurrentWindow }) =>
          getCurrentWindow().onCloseRequested(async (event) => {
            // Asking takes a dialog, and a dialog cannot be answered before this listener
            // returns: the close is stopped first, and done for real once the answer is in
            // (ED-1). `destroy` rather than `close`, which would ask again.
            event.preventDefault();
            if (await mayClose.current()) await getCurrentWindow().destroy();
          }),
        )
        .then((stop) => {
          if (disposed) stop();
          else unlisten = stop;
        })
        .catch((reason: unknown) =>
          setError(`Could not register the unsaved-change guard: ${String(reason)}`),
        );
    }
    return () => {
      disposed = true;
      unlisten?.();
      window.removeEventListener("beforeunload", beforeUnload);
    };
  }, [hasUnsavedChanges]);

  const reportError = useCallback((reason: unknown) => setError(String(reason)), []);
  const run = async (operation: () => Promise<void>) => {
    try {
      await operation();
    } catch (reason) {
      reportError(reason);
    }
  };
  /** Lists a folder the Explorer is showing; abandoned (the folder collapsed) with `signal`. */
  const loadDirectory = useCallback(
    (path: string, signal?: AbortSignal) => explorer.loadChildren(explorer.idFor(path), signal),
    [explorer],
  );
  const loadWorkspace = useCallback(
    async (target: string) => {
      const revision = workspaceRevision.current;
      // The workspace itself first: the one left is disposed -- its Git repositories closed,
      // their watchers and polling stopped -- before anything of the new one exists.
      await workspaces.open([target]);
      if (revision !== workspaceRevision.current) return;
      // Local Git's snapshots see this workspace's unsaved documents (read, never changed),
      // for as long as the workspace is open.
      const context = workspaces.current();
      const localGit = context.services.localGit;
      if (localGit) {
        const tracker = createOverlayTracker(documents, context.folders);
        context.own(localGit.attachOverlays(tracker));
        context.own(tracker.dispose);
      }
      explorer.setRoots([target]);
      await explorer.loadChildren(explorer.idFor(target));
      // A folder opened while this listing was in flight owns the window now. Setting the
      // path here would aim the explorer, Source Control and the trust check at the folder
      // that has just been left, while the tree and the native side show the new one.
      if (revision !== workspaceRevision.current) return;
      setWorkspacePath(rootPath() ?? target);
      setQuickOpen(null);
      bumpGitRevision();
    },
    [explorer, rootPath],
  );
  /**
   * Re-lists every loaded folder: manual refresh, and after Git operations. The provider lists
   * them together and reconciles each answer in one pass; a newer listing of a folder always
   * wins over an older one still in flight, so overlapping refreshes need no queue.
   */
  const refreshTree = async () => {
    if (!explorer.projection()) return;
    const revision = workspaceRevision.current;
    const errors = await explorer.refresh();
    if (revision !== workspaceRevision.current) return;
    for (const error of errors) reportError(error);
    setQuickOpen(null);
    bumpGitRevision();
  };
  // Re-lists the loaded folders that hold `paths` after a file operation.
  const refreshAround = async (...paths: string[]) => {
    if (!explorer.projection()) return;
    const errors = await explorer.refreshAround(paths);
    setQuickOpen(null);
    bumpGitRevision();
    if (errors.length) throw new Error(errors.join("\n"));
  };

  /**
   * Reopens the tabs a folder had when it was last closed.
   *
   * A file that has been deleted, renamed or moved since is simply not reopened: a restore
   * that reported four errors for four files someone deleted on purpose would be worse than
   * one that quietly opens what is still there.
   */
  /**
   * Hot exit (ED-1): whatever the last session never saved comes back as unsaved documents,
   * once per folder -- after the session's own tabs, so a file that is both is one tab.
   */
  const restoredFor = useRef<string | null>(null);
  useEffect(() => {
    if (!isTauri() || !started) return;
    const folder = workspacePath ?? "";
    if (restoredFor.current === folder) return;
    restoredFor.current = folder;
    const revision = workspaceRevision.current;
    void (async () => {
      // The session's untitled tabs (ED-1.2) are already open: a record matching one of them
      // fills in the text it lost rather than opening a second tab for the same document.
      const waiting = restoredUntitled.current;
      const mine = waiting.folder === folderKey(folder) ? waiting.keys : null;
      const brought = await backups
        .restore({
          adopt: (record) => {
            const key = mine?.get(record.key);
            return key ? (documents.get(key) ?? null) : null;
          },
        })
        .catch(() => []);
      if (!brought.length || revision !== workspaceRevision.current) return;
      const tabsFor = brought.map((one) => ({
        id: one.document.key,
        path: one.document.key,
        name: one.document.name,
      }));
      setTabs((previous) => [
        ...previous,
        ...tabsFor.filter((tab) => !previous.some((existing) => existing.id === tab.id)),
      ]);
      // The tab in front is the session's choice where it made one; a rescued document only
      // takes the front when nothing else has, so the window is not left on the welcome page.
      setActiveTabId((previous) =>
        previous && previous !== "welcome" ? previous : tabsFor[0]!.id,
      );
    })();
  }, [backups, documents, started, workspacePath]);

  const restoreTabs = useCallback(
    async (state: WorkspaceSession, live: () => boolean = () => true) => {
      const revision = workspaceRevision.current;
      // Files outside the folder need permission before they can be read (ED-2.1). A grant
      // does not survive the process, so a tab over such a file used to fail its open and be
      // dropped in silence -- the session held the file and neither the tab nor any reason for
      // its absence came back. Done before the opens, in one call for the whole list, and the
      // native side skips every path that is inside the folder and needs nothing.
      //
      // Not fatal: with no folder open, or if the call itself fails, the opens below proceed
      // and the ones that cannot be permitted are the only ones that fail.
      //
      // `refused` is what makes the reporting below safe. Without it, a file the session held
      // and that is simply not there any more -- the ordinary case after somebody tidies up
      // between two runs -- is indistinguishable from one that could not be permitted, and
      // every restore would complain about it.
      let restoredExternal: { restored: string[]; refused: string[] } = {
        restored: [],
        refused: [],
      };
      if (state.files.length) {
        const answer = await native("restore_external_files", {
          paths: [...state.files],
        }).catch(() => null);
        // Defensively shaped: a build without the command answers `null`, and a window that
        // threw here would restore no tabs at all rather than merely no outside ones.
        if (Array.isArray(answer?.restored) && Array.isArray(answer?.refused))
          restoredExternal = answer;
      }
      // Opened together rather than one after another: this is startup, and fifty files read
      // in series is fifty round trips the window waits through before it is usable.
      // `Promise.all` keeps the results in tab order.
      const read = await Promise.all(
        state.files.map((path) =>
          // Gone since last time; nothing to reopen and nothing worth saying.
          documents.open(path).catch(() => null),
        ),
      );
      // Another workspace (or another restore) owns the window now: nothing of this one is applied.
      if (revision !== workspaceRevision.current || !live()) return;

      // One tab per resource, however the session spelled its path.
      const identity = (path: string) => {
        try {
          return resourceId(fileUri(path));
        } catch {
          return path;
        }
      };
      // A file the session held, outside the folder, that could not be made readable and so did
      // not come back. Named rather than dropped in silence: the tab's absence is otherwise
      // indistinguishable from the user having closed it themselves (ED-2.1).
      //
      // Only the ones the native side says it refused -- a file deleted since last time also
      // fails to open, and that is not worth a word, which is what `catch(() => null)` above
      // means too.
      //
      // By resource identity, not by string: the native side answers with its own spelling of
      // each path, which is rarely the one the session wrote.
      const refused = new Set(restoredExternal.refused.map(identity));
      const lost = state.files.filter(
        (path, index) => read[index] === null && refused.has(identity(path)),
      );
      const opened: OpenTab[] = [];
      const seen = new Set<string>();
      /** The document behind each reopened tab: what state kept by document id is keyed by. */
      const byTab = new Map<string, TextDocument>();
      for (const doc of read) {
        if (!doc || seen.has(identity(doc.key))) continue;
        seen.add(identity(doc.key));
        opened.push({ id: doc.key, path: doc.key, name: doc.name });
        byTab.set(doc.key, doc);
      }
      // Where the editor was in each file: given to EditorViews, from which the editor restores
      // a document's view when it shows it. The session never touches the editor itself.
      for (const view of state.views ?? []) {
        const doc = opened.find((tab) => identity(tab.path) === identity(view.file));
        if (doc && !views.has(doc.id)) views.setViewState(doc.id, viewStateOf(view));
      }
      const files = opened.length;
      // Untitled tabs (ED-1.2): the session remembers that they were open, their names and
      // their order, and puts the tabs back. The characters are the backup store's and arrive
      // just after, matched to the key recorded here -- a fresh document service numbers its
      // untitled documents afresh, so that key is only a name for the pairing.
      const untitledKeys = new Map<string, string>();
      for (const tab of state.untitled ?? []) {
        const doc = documents.createUntitled({ name: tab.name });
        untitledKeys.set(tab.key, doc.key);
        opened.push({ id: doc.key, path: doc.key, name: doc.name });
        byTab.set(doc.key, doc);
      }
      restoredUntitled.current = { folder: folderKey(state.folder), keys: untitledKeys };
      if (!opened.length) return;
      setTabs((previous) => [
        ...previous,
        ...opened.filter((tab) => !previous.some((existing) => existing.path === tab.path)),
      ]);
      // Untitled documents were never anywhere to be opened from again.
      setRecentFiles(
        opened
          .slice(0, files)
          .map((tab) => ({ name: tab.name, path: tab.path }))
          .reverse(),
      );
      /** The document a key in the record names, now that the tabs are back. */
      const documentFor = (key: string): TextDocument | undefined => {
        const untitled = untitledKeys.get(key);
        if (untitled) return byTab.get(untitled);
        const tab = opened.find((one) => identity(one.path) === identity(key));
        return tab ? byTab.get(tab.id) : undefined;
      };
      // How each Markdown document was shown, and which read-only files the user had chosen to
      // edit: the window keeps both by document id, which no file may hold, so the record
      // names tabs and they are translated back here. A mode this build does not know is
      // dropped rather than applied.
      const modes = new Map<string, MarkdownMode>();
      for (const entry of state.markdown ?? []) {
        const doc = documentFor(entry.file);
        const mode = MARKDOWN_MODES.find((one) => one === entry.mode);
        if (doc && mode) modes.set(doc.id, mode);
      }
      if (modes.size) setMarkdownModes((previous) => new Map([...previous, ...modes]));
      const unlocked = (state.editAnyway ?? []).flatMap((key) => {
        const doc = documentFor(key);
        return doc ? [doc.id] : [];
      });
      if (unlocked.length) setEditAnyway((previous) => new Set([...previous, ...unlocked]));
      const active = state.active ? documentFor(state.active) : undefined;
      if (active) setActiveTabId(active.key);
      // Last, so it is not overwritten by anything the restore itself reports.
      if (lost.length)
        reportError(
          `${lost.length === 1 ? "This file was" : `${lost.length} files were`} open outside the folder last time and could not be reopened: ${lost
            .slice(0, 5)
            .join(
              ", ",
            )}${lost.length > 5 ? ", ..." : ""}. Open ${lost.length === 1 ? "it" : "them"} again to keep working on ${lost.length === 1 ? "it" : "them"}.`,
        );
    },
    [documents, views, reportError],
  );

  /**
   * Records what this folder looks like now. Called from the effect below and from the
   * explorer, which reports scrolling and unfolding outside render -- the writer coalesces
   * the bursts, so calling it often is cheap.
   */
  // The stored tabs, not the drawn ones: those are rebuilt on every render, and the session
  // would be rewritten on every keystroke.
  const sessionTabs = openTabs.filter((tab) => !panelOfTab(tab.id));
  const sessionActive = panelOfTab(activeTabId) ? "welcome" : activeTabId;
  const sessionState = useRef({
    tabs: sessionTabs,
    activeTabId: sessionActive,
    activeActivityTab,
    isSidebarOpen,
    isTerminalOpen,
    markdownModes,
    editAnyway,
  });
  sessionState.current = {
    tabs: sessionTabs,
    activeTabId: sessionActive,
    activeActivityTab,
    isSidebarOpen,
    isTerminalOpen,
    markdownModes,
    editAnyway,
  };
  // What the window holds, for the session's snapshot (IDE-06, `workspaceSession.ts`): read when
  // a snapshot is taken, never kept. References only -- a file's path, an untitled tab's key and
  // name, how a document was shown -- never a document's text, which is DocumentService's and,
  // when it was never saved, the backup store's (ED-1.2).
  useEffect(() => {
    provideSessionParts(
      () => {
        const now = sessionState.current;
        const tabs = now.tabs.filter((tab) => tab.id !== "welcome");
        /** What the window keeps by document id, said over again by tab key. */
        const byTab = tabs.map((tab) => ({ tab, doc: documents.get(tab.path) }));
        return {
          tabs: byTab.map(({ tab, doc }) => ({
            key: tab.id,
            path: tab.path,
            name: tab.name,
            disk: doc?.source.kind === "disk",
            untitled: doc?.source.kind === "untitled",
          })),
          active: now.activeTabId,
          explorer: explorerRef.current,
          // The document in front is asked of the editor itself: it saves its view state only
          // when it leaves a document.
          viewState: (key) =>
            key === now.activeTabId && editorRef.current
              ? editorRef.current.viewState()
              : views.getViewState(key),
          layout: {
            sidebarView: now.activeActivityTab,
            sidebarOpen: now.isSidebarOpen,
            panelOpen: now.isTerminalOpen,
          },
          markdown: byTab.flatMap(({ tab, doc }) => {
            const mode = doc && now.markdownModes.get(doc.id);
            return mode ? [{ key: tab.id, mode }] : [];
          }),
          editAnyway: byTab.flatMap(({ tab, doc }) =>
            doc && now.editAnyway.has(doc.id) ? [tab.id] : [],
          ),
        };
      },
      // Kept in memory as well as written: a folder reopened later in the run restores from
      // this, not from the startup snapshot.
      (record) => {
        sessionRef.current = {
          folders: sessionRef.current.folders,
          workspaces: [
            ...sessionRef.current.workspaces.filter(
              (one) => folderKey(one.folder) !== folderKey(record.folder),
            ),
            record,
          ],
        };
      },
    );
  }, [documents, views]);
  /**
   * Something the session remembers changed. Saved (debounced) once the workspace's session
   * has finished restoring -- the empty window it passes through on the way is never saved.
   */
  const writeSession = useCallback(() => {
    if (isTauri()) windowSessions.current()?.markDirty();
  }, []);
  useEffect(writeSession, [
    workspacePath,
    openTabs,
    activeTabId,
    activeActivityTab,
    isSidebarOpen,
    isTerminalOpen,
    // How a Markdown document is shown, and the read-only files unlocked for editing: both are
    // the session's now (ED-1.2), so both have to mark it when they change.
    markdownModes,
    editAnyway,
    writeSession,
  ]);
  /** The side bar and panel as the session left them. */
  const restoreLayout = useCallback(
    (state: WorkspaceSession) => {
      const layout = state.layout;
      if (!layout) return;
      setActiveActivityTab(layout.sidebarView);
      setIsSidebarOpen(layout.sidebarOpen);
      // The panel is shown as it was; what it shows, and its terminals, are its own.
      if (layout.panelOpen) showTerminal(true);
    },
    [showTerminal],
  );

  /** The explorer reporting what it has unfolded and selected, and where it is scrolled. */
  const rememberExplorer = useCallback(
    (next: ExplorerSessionState) => {
      explorerRef.current = next;
      writeSession();
    },
    [writeSession],
  );
  /**
   * The Explorer's UI state (`services/explorerStore.ts`), one per workspace: expansion,
   * selection, focus and reveal, following the provider's renames and deletions. Made when the
   * window takes a folder, from what the session says it looked like -- by then the provider
   * knows the folder's root, so the saved paths resolve to nodes.
   */
  const explorerStore = useMemo(
    () =>
      createExplorerStore(explorer, {
        expanded: explorerRef.current.expanded,
        selection: explorerRef.current.selected,
        focused: explorerRef.current.focused,
      }),
    // A new workspace, a new store: `explorerRef` has been seeded for it by then.
    [explorer, workspacePath],
  );
  useEffect(() => explorerStore.attach(), [explorerStore]);

  // Startup: reopen the folder from last time, with what was open in it. A folder that has
  // since been moved or deleted falls back to opening no folder rather than failing to start.
  useEffect(() => {
    if (!isTauri()) return;
    let cancelled = false;
    // Opening a folder by hand while this is still running takes precedence: the revision
    // it bumps is what tells the restore its work is no longer wanted.
    const revision = workspaceRevision.current;
    const superseded = () => cancelled || revision !== workspaceRevision.current;
    void (async () => {
      const saved = await readSession().catch(() => EMPTY_SESSION);
      if (superseded()) return;
      rememberSession(saved);
      const target = lastFolder(saved);
      if (target) {
        try {
          const root = await native("open_workspace", { path: target });
          if (superseded()) return;
          const workspaceId = workspaceIdOf([root]);
          // The session (IDE-06): created for the workspace, restored, then active -- nothing is
          // saved before that, and nothing of it applies once another workspace is opened.
          const session = windowSessions.begin({
            folder: root,
            workspaceId,
            saved: savedFor(saved, target, workspaceId),
          });
          const state = session.saved;
          if (state) explorerRef.current = explorerStateOf(state);
          const restored = await session.restore(async (live) => {
            // The tree listing and the files' contents are independent once the folder is
            // open, so they are fetched at the same time rather than one behind the other.
            await Promise.all([loadWorkspace(root), state ? restoreTabs(state, live) : undefined]);
            if (state && live()) restoreLayout(state);
          });
          if (restored) writeSession();
          return;
        } catch (reason) {
          // Moved, deleted, on a drive that is not mounted, or unreadable. Worth saying:
          // otherwise the project someone closed the window on is simply gone, with the
          // welcome page offering no hint as to why.
          if (!superseded()) reportError(`Could not reopen ${target}: ${String(reason)}`);
        }
      }
      if (superseded()) return;
      // Development builds open the directory Yavin was started from; release builds open
      // nothing, which is what puts the welcome page in front of a first run.
      const fallback = await native("get_default_workspace").catch(() => null);
      if (superseded() || !fallback) return;
      // A session like any other workspace's: restored, then saved as it changes.
      const workspaceId = workspaceIdOf([fallback]);
      const session = windowSessions.begin({
        folder: fallback,
        workspaceId,
        saved: savedFor(sessionRef.current, fallback, workspaceId),
      });
      const state = session.saved;
      if (state) explorerRef.current = explorerStateOf(state);
      try {
        const restored = await session.restore(async (live) => {
          await loadWorkspace(fallback);
          if (state && live()) {
            await restoreTabs(state, live);
            if (live()) restoreLayout(state);
          }
        });
        if (restored) writeSession();
      } catch (reason) {
        reportError(reason);
      }
    })().finally(() => {
      // Settled, whichever way it went -- with a folder, or on the welcome page with none.
      if (!cancelled) setStarted(true);
    });
    return () => {
      cancelled = true;
    };
  }, [loadWorkspace, restoreTabs, restoreLayout, rememberSession, reportError, writeSession]);

  // Changes on disk reach the Explorer through its provider, which re-lists only the loaded
  // folders they touched. Changes the watcher credits to one of Yavin's own operations are
  // skipped: each operation already re-lists what it changed as it finishes (`refreshAround`).
  // What crash recovery did at startup, and what still needs the user (see recovery.ts). Once:
  // the native side settled everything before this window could exist.
  useEffect(() => {
    if (!isTauri()) return;
    let cancelled = false;
    Promise.all([native("recovery_report"), native("recovery_health")])
      .then(([payload, health]) => {
        if (cancelled) return;
        const { lines, banner } = describeRecovery(asRecoveryReport(payload));
        // WS-3: operations are never held back for crash recovery, so when it is not
        // recording the window says so once instead of failing them.
        const degraded = describeRecoveryHealth(asRecoveryHealth(health));
        if (!lines.length && !degraded) return;
        const log = createOutputChannel("Recovery");
        for (const line of lines) log.appendLine(line.text, line.level);
        if (degraded) log.appendLine(degraded, "warn");
        if (banner) reportError(banner);
        else if (degraded) reportError(degraded);
      })
      .catch(reportError);
    return () => {
      cancelled = true;
    };
  }, [reportError]);

  const watchTracker = useRef(createWatchTracker());
  /** Extensions following the workspace's file changes (EXT-29: VS Code's file watchers). */
  const extensionFileListeners = useRef(
    new Set<(changes: readonly FileChange[]) => void>(),
  ).current;
  /** Extensions' pickers and input boxes (EXT-29), one shown at a time. */
  const extensionPrompts = useRef(createPromptService()).current;
  // When the window closes, every prompt still waiting is answered (cancelled), never left open.
  useEffect(() => () => extensionPrompts.cancelAll(), [extensionPrompts]);
  /** The language servers (set once they exist, below); the watcher tells them about files. */
  const lspRef = useRef<ReturnType<typeof createLspManager> | null>(null);
  // WS-6.4: another Yavin window is another process over the same files. When one writes the
  // recent list or a trust decision, this window is told which store moved and reads it again,
  // so the list and the badge are what is actually on disk rather than what they were when
  // this window last had reason to ask. (`grants` is the third store, and is subscribed in
  // `services/workspaces.ts` instead -- the extension registry holds them, not this component.)
  useEffect(() => {
    const stopSession = refreshWhenWritten("session", readSession, rememberSession);
    const stopTrust = refreshWhenWritten("trust", readTrust, setTrust);
    return () => {
      stopSession();
      stopTrust();
    };
  }, [rememberSession]);

  useEffect(() => {
    const log = createOutputChannel("Workspace");
    const stopChanges = onResourceChanges((batch) => {
      const root = explorer.projection() ? rootPath() : null;
      if (!root || !watchTracker.current.accept(batch, root)) return;
      for (const scope of batch.rescan)
        log.appendLine(`Changes under ${scope} were not all reported; re-reading it.`, "info");
      // Open documents check every change to their files, their own saves excepted.
      void documents.applyResourceChanges(batch.changes, batch.rescan).catch(reportError);
      // Language servers hear about the files they registered for, whoever changed them.
      lspRef.current?.filesChanged(batch.changes);
      // So do extensions' file watchers (EXT-29), through their host (inside the workspace only).
      if (extensionFileListeners.size && batch.changes.length) {
        const changes: FileChange[] = batch.changes.map((change) => ({
          kind: change.kind,
          path: change.path,
          ...(change.kind === "renamed" ? { from: change.from } : {}),
        }));
        for (const listener of [...extensionFileListeners]) listener(changes);
      }
      const external = batch.changes.filter((change) => change.operation === undefined);
      void explorer
        .applyResourceChanges(external, batch.rescan)
        .then(({ relisted, errors }) => {
          for (const error of errors) reportError(error);
          if (relisted) setQuickOpen(null);
          if (relisted || external.length) bumpGitRevision();
        })
        .catch(reportError);
    });
    const stopStatus = onWatcherStatus((status) => {
      const current = watchTracker.current.status(status);
      if (!current) return;
      if (current.state === "watching") log.appendLine(`Watching ${current.root}.`, "info");
      else
        log.appendLine(
          `Stopped watching ${current.root}: ${current.message ?? "unknown error"}. Changes ` +
            "made outside Yavin will not appear until the explorer is refreshed.",
          "warn",
        );
    });
    return () => {
      stopChanges();
      stopStatus();
    };
  }, [documents, explorer, reportError, rootPath, extensionFileListeners]);

  // What the Document Model decides, the editors follow: a document that became another file
  // (Save As, or a rename) takes its tab and undo history with it; a conflict is said once.
  useEffect(
    () =>
      documents.subscribe((event) => {
        if (event.type === "sourceChanged") {
          const { previousKey, key } = event;
          const doc = documents.get(key);
          setTabs((previous) =>
            previous.map((tab) =>
              tab.path === previousKey ? { id: key, path: key, name: doc?.name ?? tab.name } : tab,
            ),
          );
          setActiveTabId((active) => (active === previousKey ? key : active));
          views.rename(previousKey, key);
          navHistory.rename(previousKey, key);
        } else if (event.type === "conflict") {
          const doc = documents.all().find((one) => one.id === event.id);
          reportError(
            `“${doc?.name ?? "A file"}” changed on disk while it had unsaved changes. Nothing ` +
              "was overwritten and your changes are kept: use File › Revert File to take the " +
              "version on disk, or File › Keep My Version to replace it on the next save.",
          );
        }
      }),
    [documents, reportError, views, navHistory],
  );

  // Only where the test hooks are installed (`TEST_HOOKS`): opens a proposal in the editor.
  // Nothing in the product creates one yet -- that arrives with ChangeSets -- and the release
  // build drops this entirely.
  useEffect(() => {
    if (!TEST_HOOKS) return;
    const hook = window as unknown as {
      __yavinPropose?: (path: string, text: string) => Promise<void>;
    };
    hook.__yavinPropose = async (path, text) => {
      const doc = await documents.propose(path, text);
      setTabs((previous) => [...previous, { id: doc.key, path: doc.key, name: doc.name }]);
      setActiveTabId(doc.key);
    };
    return () => {
      delete hook.__yavinPropose;
    };
  }, [documents]);
  // Only where the test hooks are installed: shows several roots. The native side opens one
  // folder per window, so nothing in the product adds a second root yet.
  useEffect(() => {
    if (!TEST_HOOKS) return;
    const hook = window as unknown as { __yavinSetRoots?: (paths: string[]) => Promise<void> };
    hook.__yavinSetRoots = async (paths) => {
      explorer.setRoots(paths);
      await Promise.all(paths.map((path) => explorer.loadChildren(explorer.idFor(path))));
    };
    return () => {
      delete hook.__yavinSetRoots;
    };
  }, [explorer]);

  // Git decorations refresh on focus when the Source Control panel is not polling.
  useEffect(() => {
    if (isSidebarOpen && activeActivityTab === "git") return;
    const refresh = () => bumpGitRevision();
    window.addEventListener("focus", refresh);
    return () => window.removeEventListener("focus", refresh);
  }, [isSidebarOpen, activeActivityTab]);

  // The name a caller passes is not needed: the document knows its own.
  const handleOpenFile = (path: string) =>
    run(async () => {
      setDiff(null);
      setSettingsOpen(false);
      setKeybindingsOpen(false);
      if (panelOfTab(path)) {
        // EXT-31: a webview panel's tab is only brought to the front.
        if (openTabs.some((tab) => tab.id === path)) setActiveTabId(path);
        return;
      }
      if (path === "welcome") {
        // Its tab may have been closed -- Help > Welcome is how it comes back -- and
        // selecting a tab that is not there leaves the strip with nothing selected.
        setTabs((previous) =>
          previous.some((tab) => tab.id === "welcome") ? previous : [WELCOME_TAB, ...previous],
        );
        setActiveTabId(path);
        return;
      }
      // However the path is spelled, one resource is one document and one tab: the tab is
      // keyed by the document's key, not by the spelling that asked for it.
      const doc = documents.get(path) ?? (await documents.open(path));
      // Null: the workspace changed while it was loading.
      if (!doc) return;
      const key = doc.key;
      setTabs((prev) =>
        prev.some((tab) => tab.path === key)
          ? prev
          : [...prev, { id: key, path: key, name: doc.name }],
      );
      setActiveTabId(key);
      if (doc.source.kind === "disk")
        setRecentFiles((prev) =>
          [{ name: doc.name, path: key }, ...prev.filter((file) => file.path !== key)].slice(0, 10),
        );
    });

  /** Each unsaved document as Save All saves it: a file to its path, an untitled one by asking. */
  const saveItems = (docs: readonly { key: string; name: string; source: { kind: string } }[]) =>
    docs.map((doc): SaveAllItem => ({
      name: doc.name,
      save: () => (doc.source.kind === "untitled" ? saveAs(doc.key) : documents.save(doc.key)),
    }));

  /**
   * Asks about unsaved work before something would throw it away, and saves it when that is
   * the answer (ED-1). `true` to go on, `false` to stay -- which is also the answer when a
   * save fails, so nothing is lost by a question the user answered with "Save".
   */
  const keepOrDiscard = async (
    context: UnsavedContext,
    unsaved: readonly { key: string; name: string; source: { kind: string } }[],
  ): Promise<boolean> => {
    const answer = await new Promise<UnsavedAction>((resolve) => {
      const question = unsavedQuestion(
        context,
        unsaved.map((doc) => doc.name),
      );
      setDialog({
        title: question.title,
        message: question.message,
        options: question.options.map((option) => ({ ...option })),
        submit: (value) => resolve(unsavedAction(value)),
        onCancel: () => resolve("cancel"),
      });
    });
    if (answer === "cancel") return false;
    if (answer === "discard") return true;
    const outcome: SaveAllOutcome = await saveEach(saveItems(unsaved));
    bumpGitRevision();
    const problem = saveAllProblem(outcome);
    // Something could not be saved: say so and stay, rather than close over it.
    if (problem) {
      reportError(problem);
      return false;
    }
    return true;
  };

  /** Every open document with unsaved changes, in the order of its tabs. */
  const dirtyDocs = () =>
    tabs.flatMap((tab) => {
      const doc = tab.id === "welcome" ? undefined : documents.get(tab.id);
      return doc?.dirty ? [doc] : [];
    });

  /**
   * Whether the window may close, asked at the moment it is closing (ED-1). Held in a ref so
   * the close listener is registered once and still sees what is open now.
   */
  const mayClose = useRef<() => Promise<boolean>>(async () => true);
  mayClose.current = async () => {
    if (documents.anySaving()) {
      reportError("Wait for file saves to finish before closing Yavin.");
      return false;
    }
    const unsaved = dirtyDocs();
    return !unsaved.length || keepOrDiscard("close-window", unsaved);
  };

  /** Files closed in this folder, the latest last: what Reopen Closed Editor brings back. */
  const closedFiles = useRef<string[]>([]);
  const rememberClosed = (paths: string[]) => {
    const kept = closedFiles.current.filter((path) => !paths.includes(path));
    closedFiles.current = [...kept, ...paths].slice(-20);
  };

  /**
   * Closes several tabs at once (Close Others, Close to the Right, Close Saved), asking once
   * for all the unsaved changes that would be lost. Nothing closes while one of them saves.
   */
  const closeTabs = async (ids: string[]) => {
    const docs = ids.flatMap((id) => (id === "welcome" ? [] : (documents.get(id) ?? [])));
    if (docs.some((doc) => doc.save.kind === "saving")) {
      reportError(
        ids.length === 1
          ? "Wait for the file to finish saving before closing it."
          : "Wait for saves to finish before closing these editors.",
      );
      return;
    }
    const unsaved = docs.filter((doc) => doc.dirty);
    if (unsaved.length && !(await keepOrDiscard("close-editors", unsaved))) return;
    // Read after the answer: an untitled document saved through Save As is keyed by the path
    // it went to, and its tab with it (`sourceChanged`), so the tab to close is that one.
    const closing = new Set([...ids, ...docs.map((doc) => doc.key)]);
    rememberClosed(docs.flatMap((doc) => (doc.path ? [doc.path] : [])));
    for (const doc of docs) {
      documents.close(doc.key, { discard: true });
      views.forget(doc.key);
      // A disk file stays in the Back trail -- Back reopens it. An untitled or proposed buffer
      // is gone for good once closed, so it leaves the trail.
      if (doc.source.kind !== "disk") navHistory.forget(doc.key);
    }
    setTabs((prev) => prev.filter((tab) => !closing.has(tab.id)));
    for (const id of ids) {
      const panelKey = panelOfTab(id);
      if (panelKey) extensionWebviews.closeFromWindow(panelKey);
    }
    if (closing.has(activeTabId)) {
      // The tab beside it comes forward, as in a browser: the nearest one to the right that
      // stays open, else to the left.
      const index = tabs.findIndex((tab) => tab.id === activeTabId);
      const next =
        tabs.slice(index + 1).find((tab) => !closing.has(tab.id)) ??
        tabs
          .slice(0, index)
          .reverse()
          .find((tab) => !closing.has(tab.id));
      setActiveTabId(next?.id ?? "welcome");
    }
  };
  const handleCloseTab = (id: string) => void closeTabs([id]).catch(reportError);
  /** The tab's neighbours for Close Others and Close to the Right. */
  const otherTabs = (id: string) => tabs.filter((tab) => tab.id !== id).map((tab) => tab.id);
  const tabsRightOf = (id: string) =>
    tabs.slice(tabs.findIndex((tab) => tab.id === id) + 1).map((tab) => tab.id);
  const tabsLeftOf = (id: string) => {
    const index = tabs.findIndex((tab) => tab.id === id);
    return index <= 0 ? [] : tabs.slice(0, index).map((tab) => tab.id);
  };
  const savedTabs = () =>
    tabs
      .filter((tab) => {
        const doc = tab.id === "welcome" ? undefined : documents.get(tab.id);
        return !doc || (!doc.dirty && doc.save.kind !== "saving");
      })
      .map((tab) => tab.id);
  const reopenClosed = () => {
    const path = closedFiles.current.pop();
    if (path) void handleOpenFile(path);
  };
  /** Save As: a new file for any open document, and how an untitled one reaches the disk. */
  const saveAs = async (key: string) => {
    const doc = documents.get(key);
    if (!doc || doc.source.kind === "proposed") return;
    const target = await native("save_file_dialog", { defaultName: doc.name });
    if (!target) return;
    // The tab and its history follow the document (`sourceChanged`, above).
    await documents.saveAs(key, target);
    await refreshAround(target);
  };
  const handleSaveFile = (key: string) =>
    run(async () => {
      const doc = documents.get(key);
      if (!doc) return;
      if (doc.source.kind === "untitled") return saveAs(key);
      try {
        await documents.save(key);
      } catch (error) {
        // Refused because the file changed on disk: the conflict has been announced, in words
        // more useful than the write's own.
        if (!(error instanceof DocumentError) && documentStatus(doc) === "conflicted") return;
        throw error;
      }
      bumpGitRevision();
    });
  /**
   * Everything that has to happen when the window changes folder, whichever way the folder
   * was chosen. `restore` reopens what that folder had open last time.
   */
  const enterWorkspace = async (selected: string, restore?: WorkspaceSession) => {
    // The documents of the folder being left are about to go (`reset`, below): their unsaved
    // text is kept first, under the folder they belong to (ED-1).
    await backups.flush();
    workspaceRevision.current++;
    // The session left is saved as it is now -- before anything of it is cleared -- and ended;
    // the new one restores, and is saved only once it has (IDE-06, `workspaceSession.ts`).
    const workspaceId = workspaceIdOf([selected]);
    const session = windowSessions.begin({ folder: selected, workspaceId, saved: restore ?? null });
    restore = session.saved ?? undefined;
    setDiff(null);
    setPendingHit(null);
    documents.reset();
    views.clear();
    // Histories never mix across folders (WS25): the trail of the folder left goes with it.
    navHistory.clear();
    setTabs([WELCOME_TAB]);
    setActiveTabId("welcome");
    setRecentFiles([]);
    closedFiles.current = [];
    setWorkspacePath(selected);
    explorer.setRoots([]);
    setDecorations({ files: new Map(), folders: new Set() });
    // Seeded before the explorer mounts for the new folder, so it unfolds where it was.
    explorerRef.current = restore ? explorerStateOf(restore) : NO_EXPLORER_STATE;
    // Optimistic, so the recent list is in the right order before the file is written.
    rememberSession({
      ...sessionRef.current,
      folders: [
        selected,
        ...sessionRef.current.folders.filter((folder) => folderKey(folder) !== folderKey(selected)),
      ].slice(0, RECENT_FOLDERS),
    });
    const restored = await session.restore(async (live) => {
      await loadWorkspace(selected);
      if (restore && live()) {
        await restoreTabs(restore, live);
        if (live()) restoreLayout(restore);
      }
    });
    // Written once the folder is actually open, so a folder that failed to list is not
    // recorded as the one to reopen next time.
    if (restored) writeSession();
  };

  /** Refuses to leave a folder while saves are in flight, and asks about unsaved edits. */
  const canLeaveWorkspace = async () => {
    if (documents.anySaving())
      throw new Error("Wait for file saves to finish before changing workspace.");
    const unsaved = dirtyDocs();
    return !unsaved.length || (await keepOrDiscard("switch-workspace", unsaved));
  };

  /**
   * What the status bar says while a slow operation is in flight (WS-11.1).
   *
   * Driven from the awaits below rather than from a native event: the renderer is the caller and
   * already knows, so an event would be a second source of truth for one fact, free to disagree
   * with the await it duplicates.
   */
  const [busy, setBusy] = useState<string | undefined>(undefined);
  /** Runs `work` with `message` shown, and clears it however `work` ends. */
  const whileBusy = async <T,>(message: string, work: () => Promise<T>): Promise<T> => {
    setBusy(message);
    try {
      return await work();
    } finally {
      setBusy(undefined);
    }
  };
  // The dialog closing is the only part of an open the window cannot see for itself: the native
  // command shows the dialog and enters the folder in one call. `whileBusy` below clears the
  // message when the renderer's own half finishes, so this only ever turns it on.
  useEffect(() => onWorkspaceOpening(() => setBusy("Opening folder\u2026")), []);

  const handleOpenFolderDialog = () =>
    run(async () => {
      if (!(await canLeaveWorkspace())) return;
      // The dialog itself is deliberately outside the message: saying "Opening folder…" while
      // the user is still choosing one describes work nobody has started. The native side emits
      // `workspace-opening` the moment the dialog closes, and the subscription above turns the
      // message on from there -- the one boundary this call cannot see, because the dialog and
      // the opening are a single command.
      const selected = await native("open_folder_dialog");
      if (!selected) return;
      // A folder picked from the dialog restores what it had open just as one picked from
      // the recent list does: how the folder was chosen should not change what comes back.
      await whileBusy("Opening folder\u2026", () =>
        enterWorkspace(selected, workspaceIn(sessionRef.current, selected)),
      );
    });

  /** Opening a folder from the recent list: the same thing, without the dialog. */
  const handleOpenRecentFolder = (folder: string) =>
    run(async () => {
      if (!(await canLeaveWorkspace())) return;
      let root: string;
      try {
        root = await whileBusy("Opening folder\u2026", () =>
          native("open_workspace", { path: folder }),
        );
      } catch (reason) {
        // The entry is kept. A folder can fail to open because it is gone, but just as
        // easily because a drive is not mounted or a VPN is down, and silently deleting
        // someone's project from the list -- along with its tabs -- over a transient
        // failure is not a trade worth making. Removing it is one click away.
        throw new Error(`Cannot open ${folder}: ${String(reason)}`);
      }
      await enterWorkspace(root, workspaceIn(sessionRef.current, folder));
    });

  const handleForgetRecentFolder = (folder: string) =>
    run(async () => rememberSession(await forgetFolder(folder)));
  const handleCreateFile = (path: string) =>
    run(async () => {
      await native("create_file", { path });
      await refreshAround(path);
      await handleOpenFile(path);
    });
  const handleCreateFolder = (path: string) =>
    run(async () => {
      await native("create_directory", { path });
      await refreshAround(path);
    });
  const handleRename = (oldPath: string, newPath: string) =>
    run(() => renameEntry(oldPath, newPath));
  /** A rename, as the Explorer and a language server's edits both make one (Module 03). */
  const renameEntry = async (oldPath: string, newPath: string) => {
    {
      if (documents.anySaving())
        throw new Error("Wait for file saves to finish before renaming files.");
      // A document open at the destination whose file is gone from disk holds the only copy
      // of its text. The rename would succeed there, and the moved document would take its
      // place without it ever being closed (ED-4).
      const occupant = documents.get(newPath);
      // (A rename that only changes the case of a name finds the document being renamed.)
      if (occupant && occupant !== documents.get(oldPath) && !isWithin(newPath, oldPath))
        throw new Error(
          `${occupant.name} is open in an editor. Save or close it before renaming onto it.`,
        );
      await native("rename_path", { oldPath, newPath });
      // What the Explorer knows moves with it, and its expansion and selection follow.
      explorer.moved(oldPath, newPath);
      const remap = (path: string) => remapPath(path, oldPath, newPath);
      // Open documents under it move to their new identity; their tabs, histories and the
      // active editor follow (`sourceChanged`).
      documents.moved(oldPath, newPath);
      setRecentFiles((prev) =>
        prev.map((file) => ({
          path: remap(file.path),
          name: remap(file.path).split("/").pop() || file.name,
        })),
      );
      await refreshAround(oldPath, newPath);
    }
  };
  /** Deletes entries (Module 03 operations), closing what was open inside them. */
  const deleteEntries = async (
    selected: { path: string; isDir: boolean }[],
    /** Gone for good, rather than to the Recycle Bin (ED-4.1). */
    permanent: boolean,
  ) => {
    // Every entry is tried, and the window is brought up to date for whatever was deleted,
    // whether or not something else failed (ED-4).
    const outcome = await deleteEach(outermost(selected, isWithin), async (entry) => {
      await native("delete_path", { path: entry.path, recursive: entry.isDir, permanent });
      explorer.removed(entry.path);
      documents.removed(entry.path);
    });
    const entries = outcome.done;
    const doomed = (path: string) => entries.some((entry) => isWithin(path, entry.path));
    setTabs((prev) => prev.filter((tab) => !doomed(tab.path)));
    for (const tab of openTabs)
      if (doomed(tab.path)) {
        views.forget(tab.path);
        // A deleted file has no document to come back to: its trail entries leave too.
        navHistory.forget(tab.path);
      }
    if (doomed(activeTabId)) setActiveTabId("welcome");
    setRecentFiles((prev) => prev.filter((file) => !doomed(file.path)));
    await refreshAround(...selected.map((entry) => entry.path));
    const problem = deleteProblem(outcome);
    // Said in the banner, not thrown into the confirmation: asking again would try the
    // entries that are already gone.
    if (problem) reportError(problem);
  };

  // --- Language servers (Module 10) ------------------------------------------------------
  /**
   * The window's language servers: which one serves each document, what it is told, what it
   * says. Created once; it follows the Document Model on its own, and the folder and trust
   * below decide what may run.
   */
  const lspOutput = useRef(createOutputChannel("Language Servers")).current;
  const latestForLsp = useRef({ workspacePath, editAnyway });
  latestForLsp.current = { workspacePath, editAnyway };
  /** Where a server's edit goes: the WorkspaceEdit engine, through the Document Model. */
  const workspaceEditHost = useRef<WorkspaceEditHost | null>(null);
  workspaceEditHost.current = {
    documents,
    canEdit: (doc) => !doc.readOnly || latestForLsp.current.editAnyway.has(doc.id),
    documentForUri: (uri) =>
      uri.startsWith("untitled:")
        ? documents.all().find((doc) => `untitled:${encodeURIComponent(doc.name)}` === uri)
        : undefined,
    open: async (path) => {
      const doc = await documents.open(path);
      if (!doc) throw new Error(`${path} could not be opened.`);
      return doc;
    },
    // Edited by a server but not shown: now unsaved, so they get tabs (not brought forward).
    reveal: (docs) =>
      setTabs((prev) => [
        ...prev,
        ...docs
          .filter((doc) => !prev.some((tab) => tab.id === doc.key))
          .map((doc) => ({ id: doc.key, path: doc.key, name: doc.name })),
      ]),
    createFile: async (path, options) => {
      try {
        await native("create_file", { path });
      } catch (error) {
        if (!options?.ignoreIfExists) throw error;
      }
      await refreshAround(path);
    },
    renameFile: (from, to) => renameEntry(from, to),
    deleteFile: async (path, options) => {
      try {
        // A server's edit deletes to the Recycle Bin: nobody confirmed anything here, so
        // the one delete the user can take back is the only one to make on their behalf.
        await deleteEntries([{ path, isDir: Boolean(options?.recursive) }], false);
      } catch (error) {
        if (!options?.ignoreIfNotExists) throw error;
      }
    },
  };
  const lsp = useRef(
    (() => {
      const manager = createLspManager({
        documents,
        transport: createNativeTransport((serverId, line) =>
          lspOutput.appendLine(`[${serverId}] ${line}`, "debug"),
        ),
        folders: () => {
          const roots = explorer.getRootNodes().map((node) => node.path);
          const paths = roots.length
            ? roots
            : latestForLsp.current.workspacePath
              ? [latestForLsp.current.workspacePath]
              : [];
          return paths.map((path, index) => ({
            uri: fileUri(path),
            name: path.split("/").pop() || path,
            index,
          }));
        },
        availability: () =>
          isTauri()
            ? nativeAvailability()
            : Promise.resolve({ trusted: false, installed: new Set<string>() }),
        problems: { publish: publishProblems, clear: clearProblems },
        applyEdit: (edit, encoding, _label, within) =>
          workspaceEditHost.current
            ? applyWorkspaceEdit(
                edit,
                workspaceEditHost.current,
                encoding,
                within ? { within } : {},
              )
            : Promise.resolve({ applied: false, failureReason: "Not ready" }),
        log: (server, text, level) =>
          lspOutput.appendLine(
            `[${server}] ${text}`,
            level === "error" ? "error" : level === "warning" ? "warn" : "info",
          ),
      });
      return manager;
    })(),
  ).current;
  lspRef.current = lsp;
  const lspRevision = useSyncExternalStore(lsp.subscribe, lsp.revision);
  /** The workspace in the window (`services/workspaces.ts`): what its services belong to. */
  const workspace = useWorkspace();
  // The workspace's terminals (TERMINAL-06): the commands read which exist and which has the
  // keyboard; both are the workspace's TerminalService's and TerminalUi's, never the window's.
  const terminalUi = workspace.services.terminalUi;
  const terminalView = useTerminalUiState(terminalUi);
  // A command that finished in a terminal may have changed the repository in ways the file
  // watcher does not report (Git's own files): Git's existing refresh is asked, once per
  // finished command -- never per output.
  useEffect(
    () => watchFinishedCommands(workspace.services.terminals, bumpGitRevision),
    [workspace],
  );
  // The editor's settings as they resolve in this workspace (IDE-03): word wrap and zoom
  // included, so there is one store for each, not window state beside a setting.
  const settingsWorkspace = workspace.folders.length ? workspace.id : null;
  autoSaveContextRef.current = { workspace: settingsWorkspace, editAnyway };
  const editorView = useEditorSettings(settings, settingsWorkspace, minimap);
  // Whether the editor's theme is light: a file icon theme's light variant (EXT-30) and
  // webviews' default colours (EXT-31) follow it.
  const editorLight = useMemo(() => {
    const id = editorView.settings.theme;
    const contributed = declarativeContributions.getSnapshot().themes.find((one) => one.id === id);
    return id === "yavin-light" || contributed?.base === "vs" || contributed?.base === "hc-light";
  }, [editorView.settings.theme]);
  useEffect(() => iconThemes.setLight(editorLight), [editorLight]);
  // EXT-31: a panel an extension opens is a tab in front; one it reveals comes to the front;
  // one that goes leaves the tabs.
  const revealedPanels = useRef(new Map<string, number>());
  useEffect(() => {
    const live = new Set(webviewPanels.map((panel) => webviewTabId(panel.key)));
    let front: string | null = null;
    for (const panel of webviewPanels) {
      const seen = revealedPanels.current.get(panel.key);
      if (seen === panel.revealed) continue;
      revealedPanels.current.set(panel.key, panel.revealed);
      // Shown means in front, in Yavin's one editor area; `preserveFocus` only keeps the keyboard
      // where it was, and Yavin never moves the keyboard into a panel.
      front = webviewTabId(panel.key);
    }
    for (const key of [...revealedPanels.current.keys()])
      if (!live.has(webviewTabId(key))) revealedPanels.current.delete(key);
    const titles = new Map(webviewPanels.map((panel) => [webviewTabId(panel.key), panel.title]));
    setTabs((previous) => {
      let renamed = false;
      const kept = previous
        .filter((tab) => !panelOfTab(tab.id) || live.has(tab.id))
        // FEXT-7.3: a panel that renames itself after it opened renames its tab. An extension
        // that sets its title once its page has loaded used to be ignored, so a webview that
        // names itself from what it loaded kept whatever placeholder it opened with.
        .map((tab) => {
          const title = titles.get(tab.id);
          if (title === undefined || title === tab.name) return tab;
          renamed = true;
          return { ...tab, name: title };
        });
      const added = webviewPanels
        .filter((panel) => !kept.some((tab) => tab.id === webviewTabId(panel.key)))
        .map((panel) => ({
          id: webviewTabId(panel.key),
          name: panel.title,
          path: webviewTabId(panel.key),
        }));
      return added.length || renamed || kept.length !== previous.length
        ? [...kept, ...added]
        : previous;
    });
    if (front) setActiveTabId(front);
    else setActiveTabId((active) => (panelOfTab(active) && !live.has(active) ? "welcome" : active));
  }, [webviewPanels]);
  // Which panel is in front: its extension hears onDidChangeViewState.
  useEffect(
    () => extensionWebviews.setShown(panelOfTab(activeTabId)),
    [activeTabId, webviewPanels],
  );
  const { wordWrap, zoom } = editorView;
  /** A View-menu toggle writes where the value comes from: this workspace if it set one. */
  const changeSetting = <T,>(definition: SettingDefinition<T>, value: T) => {
    const scope =
      settingsWorkspace !== null &&
      definition.scopes.includes("workspace") &&
      settings.inspect(definition, settingsWorkspace).workspace !== undefined
        ? "workspace"
        : "user";
    settings.set(definition, scope, value, settingsWorkspace);
  };
  // Settings that could not be read (corrupt, invalid, from a newer Yavin) are said once.
  useEffect(() => {
    const show = () => {
      const problems = settings.takeProblems();
      if (problems.length) reportError(problems.join(" "));
    };
    show();
    return settings.onProblems(show);
  }, [reportError]);
  // Keyboard shortcuts that could not be read (corrupt, invalid, from a newer Yavin) are said once.
  useEffect(() => {
    const show = () => {
      const problems = keybindings.takeProblems();
      if (problems.length) reportError(problems.join(" "));
    };
    show();
    return keybindings.onProblems(show);
  }, [reportError]);
  // WS20: a reassigned/unbound/reset shortcut must reach the palette, menus and welcome hints.
  // The command registry reads the overrides live; re-render here so `commandRegistry.list()`
  // (computed below) recomposes with each command's effective key.
  useEffect(() => keybindings.subscribe(() => setBindingTick((tick) => tick + 1)), []);
  // --- Tasks (IDE-04): the window's commands on the workspace's TaskService -----------------------
  const tasks = workspace.services.tasks;
  const taskSnapshot = useSyncExternalStore(tasks.subscribe, tasks.getSnapshot, tasks.getSnapshot);
  /** Says why a task did not run; an untrusted folder offers the trust decision itself. */
  const reportTaskError = useCallback(
    (error: unknown) => {
      if (error instanceof TaskError && error.code === "TrustDenied") setTrustDialog("manage");
      reportError(error instanceof Error ? error.message : String(error));
    },
    [reportError],
  );
  const runTask = (taskId: string) => {
    void tasks.run(taskId).catch(reportTaskError);
  };
  /** A list to choose from, when there is more than one (never an arbitrary pick). */
  const chooseTask = (
    title: string,
    choices: readonly { id: string; label: string; detail: string }[],
    then: (id: string) => void,
  ) =>
    setDialog({
      title,
      options: choices.map((choice) => ({
        value: choice.id,
        label: choice.label,
        description: choice.detail,
      })),
      submit: (value) => then(value),
    });
  const runGroup = (group: "build" | "test") => {
    if (!taskSnapshot.workspace) {
      reportError("Open a folder to run its tasks.");
      return;
    }
    const { task, candidates } = tasks.defaultTask(group);
    if (task) runTask(task.id);
    else if (!candidates.length)
      reportError(
        `There is no ${group} task. Configure Tasks adds one ("group": "${group}", "isDefault": true).`,
      );
    else
      chooseTask(
        `Run ${group === "build" ? "Build" : "Test"} Task`,
        candidates.map((one) => ({ id: one.id, label: one.label, detail: one.command })),
        runTask,
      );
  };
  const activeRuns = taskSnapshot.runs.filter((run) => !isFinal(run.state) && run.parent === null);
  const showTaskTerminal = (run: TaskRun) => {
    if (!run.sessionId || !workspace.services.terminals.get(run.sessionId)) {
      reportError(`The terminal of "${run.label}" is no longer open.`);
      return;
    }
    revealTerminals();
    workspace.services.terminalUi.activate(run.sessionId);
  };
  const [settingsQuery, setSettingsQuery] = useState("");
  const configureTasks = () => {
    setSettingsQuery("Tasks");
    setSettingsOpen(true);
  };
  // A task that asks to be shown: the panel shows its terminal.
  const taskReveal = useRef(taskSnapshot.revealRequest);
  useEffect(() => {
    if (taskSnapshot.revealRequest === taskReveal.current) return;
    taskReveal.current = taskSnapshot.revealRequest;
    revealTerminals();
  }, [taskSnapshot.revealRequest, revealTerminals]);
  // --- Extensions (IDE-07/08): the registry's contributions, run by the workspace's host manager --
  const extensionHost = workspace.services.extensions;
  /** The workspace in front's extensions, for the save step set once (EXT-29). */
  const extensionHostRef = useRef(extensionHost);
  extensionHostRef.current = extensionHost;
  const extensionSnapshot = useSyncExternalStore(
    extensionRegistry.subscribe,
    extensionRegistry.getSnapshot,
    extensionRegistry.getSnapshot,
  );
  /**
   * Whether a panel other than the Explorer claims `view` (ED-12.3).
   *
   * The Explorer is the fallback, so this is the exact set of views that are *not* it: the
   * built-in panels, plus whichever extension containers are installed right now. An `ext:` name
   * for a container that has gone is deliberately not claimed -- the Explorer shows instead of
   * the window showing nothing, which is what a restored session pointing at an uninstalled
   * extension's view used to do.
   */
  const claimedView = (view: string) =>
    view === "search" ||
    view === "git" ||
    view === "history" || // LG-08
    view === "run" || // IDE-04
    view === "debug" || // IDE-05
    view === "extensions" || // IDE-07
    // IDE-08: an installed container owns its tab; an uninstalled one owns nothing.
    extensionSnapshot.viewContainers.some((container) => `ext:${container.id}` === view);

  /** What an extension said (`window.show*Message`), shown until dismissed. */
  const [extensionNote, setExtensionNote] = useState<{ level: string; text: string } | null>(null);
  useEffect(
    () =>
      onExtensionMessage((message) => {
        const name =
          extensionRegistry.get(message.extensionId)?.manifest.displayName ?? message.extensionId;
        setExtensionNote({ level: message.level, text: `${name}: ${message.text}` });
      }),
    [],
  );
  /** Says why an extension's command did not run; an untrusted folder offers the trust decision. */
  const reportExtensionError = useCallback(
    (error: unknown) => {
      if (error instanceof ExtensionError && error.code === "TrustRequired")
        setTrustDialog("manage");
      reportError(error instanceof Error ? error.message : String(error));
    },
    [reportError],
  );
  const runExtensionCommand = (command: string) => {
    void extensionHost.executeCommand(command).catch(reportExtensionError);
  };
  // Extensions' status bar items (EXT-25): clicking one runs what its extension gave it.
  const extensionStatusItems = useMemo(
    () => ({
      store: extensionStatusBar,
      onActivate: (id: string) =>
        void extensionHost.activateStatusItem(id).catch(reportExtensionError),
    }),
    [extensionHost],
  );
  // Workspace Trust changing: revoked, the extension host ends at once; granted, it may run.
  useEffect(() => {
    void extensionHost.setTrusted(trust.trusted);
  }, [extensionHost, trust.trusted]);
  // Extensions' colour themes (EXT-04), offered in the theme setting (the editor defines them).
  useEffect(() => followContributedThemes(declarativeContributions), []);
  // Installed extensions' manifests, read once (the desktop app only); then, if the user wants
  // it, the marketplace is asked which of them have updates (never installed without them).
  useEffect(() => {
    if (!isTauri()) return;
    void discoverInstalledOnce(extensionRegistry)
      .then(() => {
        const installed = extensionRegistry.getSnapshot().extensions;
        if (installed.length && settings.get(MARKETPLACE_AUTO_CHECK, null))
          // Each copy says where it was installed from: only that marketplace offers it an
          // update (EXT-22).
          return marketplace.checkForUpdates(installed.map(asInstalled));
      })
      .catch(() => undefined);
  }, []);
  // --- The extension marketplace (IDE-09): the Extensions view, an extension's page ------------
  const marketplaceSnapshot = useSyncExternalStore(
    marketplace.subscribe,
    marketplace.getSnapshot,
    marketplace.getSnapshot,
  );
  // EXT-22: the badge follows the registry's verification too.
  useSyncExternalStore(registryTrust.subscribe, registryTrust.getSnapshot);
  const showRecommendations = useSyncExternalStore(
    (listener) => settings.subscribe(null, listener),
    () => settings.get(MARKETPLACE_RECOMMENDATIONS, null),
    () => settings.get(MARKETPLACE_RECOMMENDATIONS, null),
  );
  // Unfinished features, off unless the user turns them on (previewFeatures.ts).
  const showLocalHistory = useSyncExternalStore(
    (listener) => settings.subscribe(null, listener),
    () => settings.get(PREVIEW_LOCAL_HISTORY, null),
    () => settings.get(PREVIEW_LOCAL_HISTORY, null),
  );
  const showAI = useSyncExternalStore(
    (listener) => settings.subscribe(null, listener),
    () => settings.get(PREVIEW_AI_ASSISTANT, null),
    () => settings.get(PREVIEW_AI_ASSISTANT, null),
  );
  // A hidden feature is not left showing: a restored layout may name the Local History view.
  useEffect(() => {
    if (!showLocalHistory && activeActivityTab === "history") setActiveActivityTab("explorer");
  }, [showLocalHistory, activeActivityTab]);
  useEffect(() => {
    if (!showAI) setIsAIOpen(false);
  }, [showAI]);
  /** The extension whose page is open in the editor area, if any. */
  const [extensionPage, setExtensionPage] = useState<string | null>(null);
  /** The command palette's last request to the Extensions view. */
  const [extensionsCommand, setExtensionsCommand] = useState<ExtensionsViewCommand | null>(null);
  const showExtensions = (kind?: ExtensionsViewCommand["kind"]) => {
    setActiveActivityTab("extensions");
    setIsSidebarOpen(true);
    if (kind) setExtensionsCommand((previous) => ({ kind, nonce: (previous?.nonce ?? 0) + 1 }));
  };
  /**
   * Extensions stopped unexpectedly (FEXT-4.4): said in the status bar too, because someone
   * whose extensions have stopped is usually looking at their code rather than at the Extensions
   * view. One source of truth -- the manager's snapshot -- for both.
   */
  const extensionCrashNotice = useSyncExternalStore(
    extensionHost.subscribe,
    extensionHost.getSnapshot,
    extensionHost.getSnapshot,
  ).notice;
  const extensionCrash = extensionCrashNotice
    ? {
        text:
          extensionCrashNotice.kind === "restarting"
            ? "Extensions restarting"
            : "Extensions stopped",
        title: `${describeNotice(extensionCrashNotice).title} ${describeNotice(extensionCrashNotice).detail} Click to open the Extensions view.`,
        onClick: () => showExtensions(),
      }
    : undefined;
  const openExtensionPage = (id: string) => {
    setSettingsOpen(false);
    setExtensionPage(id);
  };
  // A package that declares permissions is reviewed before it installs (EXT-07): allowed,
  // installed without them, or (dismissed) not installed.
  useEffect(() => {
    setPermissionReview(
      (request) =>
        new Promise((resolve) => {
          const titles = request.requested.map((one) => describeCapability(one).title);
          const before = request.previous?.granted.length
            ? `\n\nVersion ${request.previous.version} was allowed: ${request.previous.granted
                .map((one) => describeCapability(one).title.toLowerCase())
                .join("; ")}. A new version is allowed only what you allow it now.`
            : "";
          setDialog({
            title: `${request.name} ${request.version} asks to:`,
            message: titles.map((title) => `• ${title}`).join("\n") + before,
            options: [
              // The first (what Enter picks) allows nothing.
              {
                value: "deny",
                label: "Install without allowing",
                description: "Its requests for these are refused; allow them later on its page.",
              },
              { value: "allow", label: "Install and allow", description: titles.join("; ") },
            ],
            submit: (choice) => resolve(choice === "allow" ? request.requested : []),
            onCancel: () => resolve(null),
          });
        }),
    );
    return () => setPermissionReview(null);
  }, []);
  /** Uninstalling asks first, and whether the extension's stored data goes too. */
  const confirmUninstall = (id: string) => {
    const name = extensionRegistry.get(id)?.manifest.displayName ?? id;
    setDialog({
      title: `Uninstall ${name}?`,
      message:
        "Its files are deleted from Yavin's extensions folder. Your settings for it are kept.",
      options: [
        {
          value: "keep",
          label: "Uninstall",
          description: "Keep what it stored in Yavin, in case you install it again.",
        },
        {
          value: "remove",
          label: "Uninstall and remove its data",
          description: "Also delete everything it stored, in every workspace.",
        },
      ],
      submit: (choice) =>
        void extensionInstaller
          .uninstall(id, choice === "remove")
          .catch((error: unknown) =>
            reportError(error instanceof Error ? error.message : String(error)),
          ),
    });
  };
  /** A palette command acting on one extension: which one, from the ones it applies to. */
  const pickExtension = (
    title: string,
    candidates: readonly { id: string; manifest: { displayName: string; version: string } }[],
    then: (id: string) => void,
    none: string,
  ) => {
    if (!candidates.length) {
      reportError(none);
      return;
    }
    setDialog({
      title,
      options: candidates.map((one) => ({
        value: one.id,
        label: one.manifest.displayName,
        description: `${one.id} · ${one.manifest.version}`,
      })),
      submit: (id) => then(id),
    });
  };
  // Activation events: the window started (for this workspace), and its folder opened.
  useEffect(() => {
    void extensionHost.fire({ kind: "startup" });
    if (workspace.folders.length) void extensionHost.fire({ kind: "workspace" });
  }, [extensionHost, workspace]);
  // --- Debugging (IDE-05): the window's commands on the workspace's DebugService ------------------
  const debug = workspace.services.debug;
  const debugSnapshot = useSyncExternalStore(debug.subscribe, debug.getSnapshot, debug.getSnapshot);
  const debugControls = debug.controls();
  const workspaceBreakpoints = useMemo(
    () => (workspace.folders.length ? breakpoints.forWorkspace(workspace.id) : null),
    [workspace],
  );
  /** Says why debugging did not happen; an untrusted folder offers the trust decision. */
  const reportDebugError = useCallback(
    (error: unknown) => {
      if (error instanceof DebugError && error.code === "TrustDenied") setTrustDialog("manage");
      reportError(error instanceof Error ? error.message : String(error));
    },
    [reportError],
  );
  const configureDebugging = () => {
    setSettingsQuery("Debug");
    setSettingsOpen(true);
  };
  const showDebugView = () => {
    setActiveActivityTab("debug");
    setIsSidebarOpen(true);
  };
  const startDebugging = (configurationId?: string) => {
    if (!debugSnapshot.workspace) {
      reportError("Open a folder to debug its programs.");
      return;
    }
    const configs = debugSnapshot.configurations;
    if (!configs.length) {
      reportError("There is no debug configuration yet. Run › Configure Debugging adds one.");
      configureDebugging();
      return;
    }
    const go = (id: string) => {
      showDebugView();
      // The session's output and the console are in the panel.
      showTerminal(true);
      showPanelView("debug");
      void debug.start(id).catch(reportDebugError);
    };
    if (configurationId) go(configurationId);
    else if (configs.length === 1) go(configs[0].id);
    else
      chooseTask(
        "Start Debugging",
        configs.map((one) => ({
          id: one.id,
          label: one.name,
          detail: one.program ?? `attach to port ${one.port}`,
        })),
        go,
      );
  };
  const debugCommand = (
    command: "continue" | "pause" | "stepOver" | "stepInto" | "stepOut" | "restart" | "stop",
  ) => {
    void debug[command]().catch(reportDebugError);
  };
  const toggleBreakpointAt = (uri: ResourceUri, line: number) => {
    if (!workspaceBreakpoints) {
      reportError("Open a folder to set breakpoints.");
      return;
    }
    workspaceBreakpoints.toggle(uri, line);
  };
  const editorDebug = useMemo(
    () => ({
      breakpoints: workspaceBreakpoints,
      service: debug,
      onToggleBreakpoint: (uri: ResourceUri, line: number) =>
        toggleBreakpointAtRef.current(uri, line),
    }),
    [workspaceBreakpoints, debug],
  );
  const toggleBreakpointAtRef = useRef(toggleBreakpointAt);
  toggleBreakpointAtRef.current = toggleBreakpointAt;
  // The paused frame (or a frame chosen in the call stack) is shown in the editor, through the
  // editor's own navigation -- once per request.
  const debugFocus = useRef(debugSnapshot.focus?.nonce ?? 0);
  useEffect(() => {
    const focus = debugSnapshot.focus;
    if (!focus || focus.nonce === debugFocus.current) return;
    debugFocus.current = focus.nonce;
    openLocationRef.current(focus.path, {
      startLineNumber: focus.line,
      startColumn: focus.column,
      endLineNumber: focus.line,
      endColumn: focus.column,
    });
  }, [debugSnapshot.focus]);
  // What went wrong keeping the terminal's settings (TERMINAL-07) -- unreadable, written by a
  // newer Yavin, not saved -- is said once; the terminal works on with what could be read.
  useEffect(() => {
    const show = () => {
      const problems = terminalSettings.takeProblems();
      if (problems.length) reportError(problems.join(" "));
    };
    show();
    return terminalSettings.subscribe(show);
  }, [reportError]);
  /**
   * The symbols of the document in front, for the Outline and the breadcrumbs: asked of its
   * server when it comes to the front, and again a moment after each edit.
   */
  const outline = useRef(
    createOutlineStore({
      fetch: async (key, signal) => {
        const context = lsp.context(key);
        if (!context || !lsp.capabilities(key)?.documentSymbolProvider) return null;
        const result = await lsp.request<(DocumentSymbol | SymbolInformation)[]>(
          key,
          "textDocument/documentSymbol",
          { textDocument: { uri: context.uri } },
          signal,
        );
        return toOutline(result, documents.get(key)?.text ?? null, context.encoding);
      },
    }),
  ).current;
  useEffect(
    () =>
      documents.subscribe((event) => {
        if (event.type !== "changed" && event.type !== "reloaded") return;
        const key = documents.all().find((doc) => doc.id === event.id)?.key;
        if (key) outline.refresh(key);
      }),
    [documents, outline],
  );
  const revealSymbol = useCallback((range: EditorRange) => editorRef.current?.select(range), []);
  // Only where the test hooks are installed: the UI tests read the servers' state.
  useEffect(() => {
    if (!TEST_HOOKS) return;
    const hook = window as unknown as { __yavinLsp?: unknown };
    hook.__yavinLsp = lsp;
    return () => {
      delete hook.__yavinLsp;
    };
  }, [lsp]);
  // Only where the test hooks are installed: the UI tests read the workspace's lifecycle and
  // switch timings.
  useEffect(() => {
    if (!TEST_HOOKS) return;
    const hook = window as unknown as { __yavinWorkspaces?: unknown };
    hook.__yavinWorkspaces = workspaces;
    return () => {
      delete hook.__yavinWorkspaces;
    };
  }, []);
  // Servers run only once the folder is trusted; a change of trust stops them all and starts
  // what applies now. Safe to run twice (React runs effects twice in development): `start` does
  // nothing once started, and only a real change reconsiders.
  const lspTrusted = useRef<boolean | null>(null);
  useEffect(() => {
    lsp.start();
    if (lspTrusted.current !== null && lspTrusted.current !== trust.trusted) void lsp.reconsider();
    lspTrusted.current = trust.trusted;
    if (!workspacePath) void lsp.stopAll();
  }, [lsp, workspacePath, trust.trusted]);
  // A folder opened, closed or added: servers that follow folders are told; only a removed
  // folder's servers stop.
  useEffect(
    () =>
      explorer.subscribe((event) => {
        if (event.type === "reset") void lsp.foldersChanged();
      }),
    [explorer, lsp],
  );
  // Leaving the window shuts the servers down (and the native side ends whatever is left).
  useEffect(() => {
    const leave = () => {
      // Whatever is still waiting for its timer is kept now, before anything else: this is the
      // last moment unsaved text can be copied anywhere (ED-1).
      void backups.flush();
      void autoSaver.flush();
      void lsp.dispose();
    };
    window.addEventListener("pagehide", leave, { once: true });
    return () => window.removeEventListener("pagehide", leave);
  }, [autoSaver, backups, lsp]);

  /** A place to go once its file is in front: set by navigation, taken by the effect below. */
  const [pendingLocation, setPendingLocation] = useState<{
    key: string;
    range?: EditorRange;
    /** WS13: after the editor shows this location, open its Quick Fix (code-action) menu. */
    thenQuickFix?: boolean;
  } | null>(null);
  /**
   * Where the editor in front is now -- the document it shows and the cursor's line/column --
   * so a jump can remember the spot to come Back to. Null when the welcome page or a webview
   * (not a document) is in front.
   */
  const currentNavLocation = (): NavLocation | null => {
    const active = tabs.find((tab) => tab.id === activeTabId);
    if (!active || active.id === "welcome" || panelOfTab(active.id)) return null;
    const doc = documents.get(active.path);
    if (!doc) return null;
    const cursor = cursorStatus.get();
    const range = cursor
      ? {
          startLineNumber: cursor.line,
          startColumn: cursor.column,
          endLineNumber: cursor.line,
          endColumn: cursor.column,
        }
      : undefined;
    return { key: doc.key, range };
  };
  const openLocation = (
    path: string,
    range?: EditorRange,
    options?: { quickFix?: boolean; fromHistory?: boolean },
  ) => {
    const key = documents.get(path)?.key ?? path;
    const thenQuickFix = options?.quickFix;
    // A real jump (not Back/Forward itself) is remembered, with the spot it left from so Back
    // returns there. Ordinary cursor moves and typing never reach here, so they never enter it.
    if (!options?.fromHistory) navHistory.record({ key, range }, currentNavLocation());
    setPendingLocation({ key, range, thenQuickFix });
    void handleOpenFile(path).then(() => {
      // Opened: wait for the tab the document is actually keyed by (another spelling of the
      // path, once it loaded). Not opened (the failure is already reported): nothing waits.
      const opened = documents.get(path)?.key;
      setPendingLocation((pending) =>
        pending?.key !== key ? pending : opened ? { key: opened, range, thenQuickFix } : null,
      );
    });
  };
  useEffect(() => {
    if (!pendingLocation || activeTabId !== pendingLocation.key || diff) return;
    // The first document opened loads the editor itself; it reports its state once it shows it.
    if (!editorRef.current) return;
    if (pendingLocation.range) editorRef.current.select(pendingLocation.range);
    else editorRef.current.focus();
    // WS13: with the cursor now on the diagnostic, open the editor's own Quick Fix menu (the WS12
    // request/resolve/apply pipeline). One frame later, so Monaco has settled the new cursor
    // position before it collects the actions at it.
    if (pendingLocation.thenQuickFix) {
      const handle = editorRef.current;
      requestAnimationFrame(() => {
        handle.focus();
        void handle.runAction("editor.action.quickFix");
      });
    }
    setPendingLocation(null);
  }, [activeTabId, documentState, pendingLocation, diff, editorState]);

  /** Shows a place from the Back/Forward trail, without recording it as a fresh jump. */
  const revealNavLocation = (location: NavLocation) => {
    // A disk file closed since is reopened by its path (its key); a document still open is found
    // by key. Entries for documents gone for good were pruned (`forget`), so this always has a
    // place to go.
    const doc = documents.get(location.key);
    openLocationRef.current(doc?.path ?? location.key, location.range, { fromHistory: true });
  };
  /** Go Back: to the place before the last jump. */
  const goBack = () => {
    const location = navHistory.back();
    if (location) revealNavLocation(location);
  };
  /** Go Forward: to the place a Back stepped away from. */
  const goForward = () => {
    const location = navHistory.forward();
    if (location) revealNavLocation(location);
  };

  /** A list of places to go (references, several definitions), as a picker. */
  const showLocations = (
    title: string,
    locations: { path: string; range: EditorRange; preview?: string }[],
  ) => {
    if (!locations.length) {
      reportError(`${title}: nothing found.`);
      return;
    }
    if (locations.length === 1) {
      openLocation(locations[0].path, locations[0].range);
      return;
    }
    setDialog({
      title: `${title} (${locations.length})`,
      options: locations.map((location, index) => ({
        value: String(index),
        label: `${location.path.split("/").pop()}:${location.range.startLineNumber}:${location.range.startColumn}`,
        description: location.preview ?? location.path,
      })),
      submit: (value) => {
        const chosen = locations[Number(value)];
        if (chosen) openLocation(chosen.path, chosen.range);
      },
    });
  };
  const languageFeaturesHost = useRef<LanguageFeaturesHost>({
    openLocation: (path, range) => openLocationRef.current(path, range),
    showLocations: (title, locations) => showLocationsRef.current(title, locations),
    applyWorkspaceEdit: (edit, encoding, _label, within) =>
      workspaceEditHost.current
        ? applyWorkspaceEdit(edit, workspaceEditHost.current, encoding, within ? { within } : {})
        : Promise.resolve({ applied: false, failureReason: "Not ready" }),
    report: (message) => reportError(message),
    openExternal: (url) => void native("open_external_url", { url }).catch(reportError),
    showHierarchy: (session, kind) =>
      setHierarchy((previous) => {
        previous?.session.dispose();
        return { session, kind };
      }),
  }).current;
  const openLocationRef = useRef(openLocation);
  openLocationRef.current = openLocation;
  const showLocationsRef = useRef(showLocations);
  showLocationsRef.current = showLocations;
  const languageFeatures = useMemo(
    () => ({ manager: lsp, host: languageFeaturesHost }),
    [lsp, languageFeaturesHost],
  );

  /** Symbols for the palette: `@` the file in front, `#` every server's workspace. */
  const paletteSymbols = useCallback(
    async (query: string, scope: SymbolScope, signal: AbortSignal): Promise<PaletteSymbol[]> => {
      const toRange = (
        index: LineIndex | null,
        range: {
          start: { line: number; character: number };
          end: { line: number; character: number };
        },
        encoding: "utf-16" | "utf-8" | "utf-32",
      ): EditorRange => {
        if (!index)
          return {
            startLineNumber: range.start.line + 1,
            startColumn: range.start.character + 1,
            endLineNumber: range.end.line + 1,
            endColumn: range.end.character + 1,
          };
        const start = index.positionAt(index.offsetAt(range.start, encoding));
        const end = index.positionAt(index.offsetAt(range.end, encoding));
        return {
          startLineNumber: start.line + 1,
          startColumn: start.character + 1,
          endLineNumber: end.line + 1,
          endColumn: end.character + 1,
        };
      };
      if (scope === "document") {
        const key = activeKeyRef.current;
        const context = key ? lsp.context(key) : null;
        if (!key || !context) throw new Error("No language server is ready for this file.");
        const result = await lsp.request<(DocumentSymbol | SymbolInformation)[]>(
          key,
          "textDocument/documentSymbol",
          { textDocument: { uri: context.uri } },
          signal,
        );
        return flattenSymbols(result ?? []).map((symbol) => ({
          name: symbol.name,
          detail: symbol.detail,
          open: () =>
            openLocation(
              key,
              symbol.range ? toRange(context.index, symbol.range, context.encoding) : undefined,
            ),
        }));
      }
      const answers = await lsp.requestAll<SymbolInformation[]>(
        "workspace/symbol",
        { query },
        signal,
      );
      return answers.flatMap((answer) =>
        flattenSymbols(answer.result ?? []).flatMap((symbol) =>
          symbol.path
            ? [
                {
                  name: symbol.name,
                  detail: `${symbol.detail} · ${symbol.path.split("/").pop()}`,
                  open: () =>
                    openLocation(
                      symbol.path!,
                      symbol.range ? toRange(null, symbol.range, answer.encoding) : undefined,
                    ),
                },
              ]
            : [],
        ),
      );
    },
    [lsp],
  );
  const activeKeyRef = useRef<string | null>(null);

  // Deletes one entry or a whole Explorer selection behind a single confirmation. A delete
  // goes to the Recycle Bin; `permanent` is the other act, which the user asks for by itself
  // (Shift+Delete, or the menu entry) and confirms in its own words (ED-4.1).
  const handleDelete = (entries: { path: string; isDir: boolean }[], permanent = false) => {
    if (!entries.length) return;
    if (documents.anySaving()) {
      reportError("Wait for file saves to finish before deleting files.");
      return;
    }
    const doomed = (path: string) => entries.some((entry) => isWithin(path, entry.path));
    const dirty = tabs.some((tab) => tab.dirty && doomed(tab.path));
    const [only] = entries;
    const subject =
      entries.length === 1
        ? `“${only.path.split("/").pop()}”${only.isDir ? " and everything inside it" : ""}`
        : `these ${entries.length} items and everything inside them`;
    const what = entries.length > 1 ? "items" : only.isDir ? "folder" : "file";
    setDialog({
      title: permanent ? `Permanently delete ${what}` : `Delete ${what}`,
      confirmLabel: permanent ? "Delete Permanently" : "Move to Recycle Bin",
      // Only the unrecoverable act opens on Cancel; a delete to the bin can be taken back.
      danger: permanent,
      message:
        (permanent
          ? `Permanently delete ${subject}? This cannot be undone.`
          : `Move ${subject} to the Recycle Bin?`) +
        (dirty ? "\n\nUnsaved changes in open editors will be discarded." : ""),
      // The user agreed to lose their edits in the confirmation.
      submit: () => deleteEntries(entries, permanent),
    });
  };
  const handleDuplicate = (path: string) =>
    run(async () => {
      const copy = await native("duplicate_path", { path });
      await refreshAround(copy);
    });
  /**
   * Copies an entry (WS-7.1).
   *
   * Tried first the strict way: an entry that cannot be read fails the whole copy and leaves
   * nothing behind, because the finding here was precisely that a copy reported success while
   * being incomplete. Only then is the partial copy offered, named for what it is -- so a folder
   * with one locked file inside it is not a dead end, but is never quietly half-copied either.
   */
  const handleCopyPath = (src: string, dest: string) =>
    run(async () => {
      const report = await native("copy_path", { src, dest, copyWhatIsReadable: false }).catch(
        (error: unknown) => String(error),
      );
      if (typeof report !== "string") {
        await refreshAround(dest);
        return;
      }
      // Only an entry the copy could not take is worth offering the forgiving mode for. Every
      // other refusal -- the destination exists, it is inside the source, the name is not usable
      // -- is decided before anything is created and would fail identically on a retry, so
      // offering the button there would be an invitation to press one that cannot work. The
      // sentence is `file_tree::PARTIAL_COPY_HINT`, pinned by a test on each side.
      if (!report.includes(PARTIAL_COPY_HINT)) throw new Error(report);
      setDialog({
        title: "Copy what can be read?",
        message: `${src} was not copied, and nothing was left behind.\n\n${report}\n\nCopying what can be read instead will leave out whatever cannot, and list it.`,
        confirmLabel: "Copy What Can Be Read",
        danger: true,
        submit: () =>
          run(async () => {
            const partial = await native("copy_path", { src, dest, copyWhatIsReadable: true });
            await refreshAround(dest);
            if (partial.skipped.length)
              reportError(
                `Copied ${partial.copied} ${partial.copied === 1 ? "entry" : "entries"}, leaving out ${partial.skipped.length}: ${partial.skipped
                  .map((entry) => `${entry.path} (${entry.reason})`)
                  .join("; ")}`,
              );
          }),
      });
    });
  const handleMovePath = (src: string, dest: string) =>
    handleRename(src, dest.replace(/\/$/, "") + "/" + src.split("/").pop());
  const handleReveal = (path: string) => run(() => native("reveal_in_explorer", { path }));

  /** A tab's context menu. Read when it opens, so it reflects the tabs as they are then. */
  const tabMenu = (id: string): MenuItem[] => {
    const path = id === "welcome" ? undefined : documents.get(id)?.path;
    return [
      {
        label: "Close",
        shortcut: shortcutLabel("Mod+w"),
        onClick: () => void closeTabs([id]).catch(reportError),
      },
      {
        label: "Close Others",
        disabled: tabs.length <= 1,
        onClick: () => void closeTabs(otherTabs(id)).catch(reportError),
      },
      {
        label: "Close to the Left",
        disabled: !tabsLeftOf(id).length,
        onClick: () => void closeTabs(tabsLeftOf(id)).catch(reportError),
      },
      {
        label: "Close to the Right",
        disabled: !tabsRightOf(id).length,
        onClick: () => void closeTabs(tabsRightOf(id)).catch(reportError),
      },
      {
        label: "Close Saved",
        disabled: !savedTabs().length,
        onClick: () => void closeTabs(savedTabs()).catch(reportError),
      },
      { label: "Close All", onClick: () => void closeAll().catch(reportError) },
      { divider: true },
      {
        label: "Copy Path",
        disabled: !path,
        onClick: () => path && navigator.clipboard.writeText(path),
      },
      {
        label: "Reveal in Explorer View",
        disabled: !path,
        onClick: () => {
          if (!path) return;
          setActiveActivityTab("explorer");
          setIsSidebarOpen(true);
          void explorerStore.reveal(path);
        },
      },
      ...(isTauri()
        ? [
            {
              label: "Reveal in File Explorer",
              disabled: !path,
              onClick: () => path && handleReveal(path),
            },
          ]
        : []),
    ];
  };

  const activeTab = tabs.find((t) => t.id === activeTabId);
  const activeDocument: TextDocument | undefined =
    activeTab && activeTab.id !== "welcome" ? documents.get(activeTab.path) : undefined;
  // What extensions may do to the window (IDE-08): narrow contracts over its own services --
  // never the services themselves. Extensions reach these only through checked host requests.
  const activeTabRef = useRef(activeTab);
  activeTabRef.current = activeTab;
  const activeEditorListeners = useRef(new Set<() => void>()).current;
  useEffect(() => {
    for (const listener of [...activeEditorListeners]) listener();
  }, [activeTab?.path, activeEditorListeners]);
  useEffect(() => {
    const lastInfo = new Map<string, DocumentInfo>();
    const findDoc = (resource: string) =>
      documents.all().find((doc) => documentInfoOf(doc).resourceId === resource);
    const rangeOf = (range: {
      startLine: number;
      startColumn: number;
      endLine: number;
      endColumn: number;
    }) => ({
      startLineNumber: range.startLine,
      startColumn: range.startColumn,
      endLineNumber: range.endLine,
      endColumn: range.endColumn,
    });
    const inEditor = () =>
      !!editorRef.current && !!activeTabRef.current && activeTabRef.current.id !== "welcome";
    // The OS's foreground window in the application (EXT-27: neither the DOM nor Tauri's focus
    // API follows it there), else the DOM.
    const focus = isTauri() ? tauriWindowFocus() : browserWindowFocus();
    provideExtensionWindow({
      documents: {
        all: () => documents.all().map(documentInfoOf),
        get: (resource) => {
          const doc = findDoc(resource);
          return doc ? documentInfoOf(doc) : null;
        },
        text: (resource) => findDoc(resource)?.text ?? null,
        // EXT-25: an extension's edit, as one unsaved change of the document (undoable in its
        // editor), on the document model -- the same way a language server's edit lands.
        edit: (resource, version, edits) =>
          applyExtensionEdit(documents, findDoc(resource), version, edits, (doc) =>
            latestForLsp.current.editAnyway.has(doc.id),
          ),
        subscribe: (listener) =>
          documents.subscribe((event) => {
            const kind: ExtensionDocumentEvent | null =
              event.type === "opened"
                ? "open"
                : event.type === "changed" || event.type === "reloaded"
                  ? "change"
                  : event.type === "closed"
                    ? "close"
                    : // EXT-29: a save that succeeded (VS Code's onDidSaveTextDocument).
                      event.type === "saved"
                      ? "save"
                      : null;
            if (!kind) return;
            const doc = documents.all().find((one) => one.id === event.id);
            const info = doc ? documentInfoOf(doc) : lastInfo.get(event.id);
            if (doc) lastInfo.set(event.id, documentInfoOf(doc));
            if (kind === "close") lastInfo.delete(event.id);
            if (info) listener(kind, info);
          }),
      },
      editor: {
        active() {
          const tab = activeTabRef.current;
          const doc = tab && tab.id !== "welcome" ? documents.get(tab.path) : undefined;
          if (!doc) return null;
          const cursor = cursorStatus.get();
          const line = cursor?.line ?? 1;
          const column = cursor?.column ?? 1;
          return {
            document: documentInfoOf(doc),
            // EXT-29: the primary selection itself (and its direction), not only the cursor.
            selection: cursor?.selections?.[0] ?? {
              startLine: line,
              startColumn: column,
              endLine: line,
              endColumn: column,
            },
          };
        },
        // EXT-29: the active editor's selections changing (each change once).
        onSelection(listener) {
          let last = cursorStatus.get()?.selections;
          return cursorStatus.subscribe(() => {
            const cursor = cursorStatus.get();
            const tab = activeTabRef.current;
            const doc = tab && tab.id !== "welcome" ? documents.get(tab.path) : undefined;
            if (!cursor?.selections?.length || !doc || cursor.selections === last) return;
            last = cursor.selections;
            listener({
              resource: documentInfoOf(doc).resourceId,
              selections: cursor.selections,
              kind: cursor.source ?? null,
            });
          });
        },
        onActive(listener) {
          activeEditorListeners.add(listener);
          return () => activeEditorListeners.delete(listener);
        },
        openLocation: async (path, range) =>
          openLocationRef.current(path, range ? rangeOf(range) : undefined),
        setSelection(range) {
          if (!inEditor()) return false;
          editorRef.current!.select(rangeOf(range));
          return true;
        },
        revealRange(range) {
          if (!inEditor()) return false;
          editorRef.current!.select(rangeOf(range));
          return true;
        },
      },
      readFile: (path) => native("read_file_content", { path }),
      // EXT-33 E0: an extension's workspace.findFiles, through Yavin's own search.
      findFiles: (request, signal) =>
        findFiles(request.folder, request.include, request.exclude, signal),
      // EXT-27: the window's real focus (its focus and blur events), for window.state.
      focus: focus ?? undefined,
      // EXT-29: the native watcher's batches, and Yavin's picker and input box.
      files: {
        subscribe(listener) {
          extensionFileListeners.add(listener);
          return () => extensionFileListeners.delete(listener);
        },
      },
      prompts: {
        quickPick: (request, signal) => extensionPrompts.quickPick(request, signal),
        inputBox: (request, signal) => extensionPrompts.inputBox(request, signal),
      },
    });
    // EXT-29: before a save, the extensions following will-save may edit the document (their
    // waitUntil edits, within 1.5 s in all): applied as one undoable change at the version they
    // were made for -- all together, or, if they overlap, the first extension's only.
    documents.setBeforeSave(async (doc) => {
      const info = documentInfoOf(doc);
      const answers = await extensionHostRef.current?.willSave(info, "manual");
      if (!answers?.length) return;
      const unlocked = (one: TextDocument) => latestForLsp.current.editAnyway.has(one.id);
      const current = () => findDoc(info.resourceId);
      const all = answers.flatMap((answer) => answer.edits);
      if (!applyExtensionEdit(documents, current(), info.version, all, unlocked))
        applyExtensionEdit(documents, current(), info.version, answers[0].edits, unlocked);
    });
    return () => {
      documents.setBeforeSave(null);
      provideExtensionWindow(null);
      focus?.dispose();
    };
  }, [documents, cursorStatus, activeEditorListeners, extensionFileListeners, extensionPrompts]);
  // Extensions in the editor (IDE-08): providers, decorations, editor/context items.
  const editorContextCommands = useMemo(
    () =>
      extensionSnapshot.menus
        .filter((menu) => menu.location === "editor/context")
        .map((menu) => ({
          command: menu.command,
          title:
            extensionSnapshot.commands.find((command) => command.command === menu.command)?.title ??
            menu.command,
          when: menu.when,
        })),
    [extensionSnapshot],
  );
  const runExtensionCommandRef = useRef(runExtensionCommand);
  runExtensionCommandRef.current = runExtensionCommand;
  const editorExtensions = useMemo(
    () => ({
      providers: extensionProviders,
      decorations: extensionDecorations,
      infoOf: documentInfoOf,
      contextCommands: editorContextCommands,
      onRunCommand: (command: string) => runExtensionCommandRef.current(command),
      declarative: declarativeContributions,
    }),
    [editorContextCommands],
  );

  // Inline Git blame (WS9): the editor's current-line annotation source. A per-file cache keyed by
  // the git revision + document version runs `git blame` at most once per (file, revision, edit) —
  // a cursor move reuses it. The owning worktree is the innermost one whose root contains the file
  // (multi-root isolation); a file in no repository, or a document with unsaved edits (disk blame
  // would not match the buffer), shows nothing. Read-only — it never stages or writes.
  const blameCacheRef = useRef(
    createBlameCache((path) => {
      const repo = repoForPath(path);
      return repo ? repo.blame(path) : Promise.reject(new Error("No repository for this file"));
    }),
  );
  const repoForPath = (path: string): Repository | null => {
    let best: { root: string; store: { repository: Repository } } | null = null;
    for (const repo of currentGit().getSnapshot().repos)
      if (containsPath(repo.root, path) && (!best || repo.root.length > best.root.length))
        best = repo;
    return best ? best.store.repository : null;
  };

  /**
   * Open the dedicated three-way conflict editor for a conflicted file (WS10). The session reads
   * the three index stages and the working-tree result through the file's **owning** repository
   * (innermost containing repo — multi-root/nested isolation), writes the resolved Result through
   * the guarded apply path (DocumentService for an open document), and stages with the
   * index-verifying `resolveFile`.
   */
  const openConflictEditor = (path: string, code: string) => {
    const repo = repoForPath(path);
    if (!repo) {
      reportError("No repository contains this file.");
      return;
    }
    const read = async () =>
      documentsRef.current?.get(path)?.text ?? (await native("read_file_content", { path }));
    conflictSession?.dispose();
    const session = createConflictSession({
      path,
      code,
      loadResult: read,
      liveResult: read,
      loadSide: (side) =>
        side === "base"
          ? repo.conflictBase(path)
          : repo.conflictSide(path, side === "current" ? "ours" : "theirs"),
      apply: async (text) => {
        // The resolution must be on disk before it is staged: `git add` stages the file, not
        // the editor. For an open document that means saving it -- as a whole, its other
        // unsaved edits included, since they are what the Result pane showed. (Left unsaved,
        // the file on disk, markers and all, was what got staged as "resolved".)
        const open = documentsRef.current?.get(path);
        if (open) {
          if (open.save.kind === "saving") throw new Error("The file is being saved; try again.");
          if (open.text !== text) documents.edit(open.key, text);
          await documents.save(open.key);
          const saved = documentsRef.current?.get(path);
          if (!saved || saved.dirty || saved.text !== text)
            throw new Error("The resolved file could not be saved; it was not staged.");
          bumpGitRevision();
          return;
        }
        const before = await read();
        const { errors } = await applyReplacements([{ path, before, after: text }]);
        if (errors.length) throw new Error(errors.join(" "));
      },
      stageResolved: () => repo.resolveFile(path),
      // GIT-11.3: the two acts a file-level conflict needs. `git add` for "keep this file",
      // `git rm --cached` for the deletions -- and, for "delete this file", the working-tree
      // half through `delete_path` to the Recycle Bin, so the delete can be taken back.
      keepFile: () => repo.resolveFile(path),
      removeFromIndex: async (fromDisk) => {
        await repo.removeFromIndex(path);
        if (fromDisk) {
          // The document goes with it, or a tab would hold the only copy of a file that is no
          // longer there (ED-4).
          await native("delete_path", { path, recursive: false, permanent: false });
          documents.removed(path);
          explorer.removed(path);
        }
        bumpGitRevision();
      },
    });
    setDiff(null);
    setConflictSession(session);
  };
  const editorBlame = useMemo<BlameAnnotationSource>(
    () => ({
      linesFor(path) {
        if (!repoForPath(path)) return null;
        const doc = documentsRef.current?.get(path);
        if (doc?.dirty) return null; // the edited buffer differs from the disk blame reads
        return blameCacheRef.current.get(path, blameToken(gitRevision(), doc?.version ?? 0));
      },
      subscribe(listener) {
        const offGit = subscribeGitRevision(listener);
        const offDocs = documentsRef.current?.subscribe(() => listener()) ?? (() => {});
        return () => {
          offGit();
          offDocs();
        };
      },
    }),
    // Stable: it reads the live git registry and documents through refs on each call.
    [],
  );

  // Extensions' Explorer context-menu items (IDE-08); a command gets the entry's file URI.
  const explorerExtensionItems = useMemo(
    () =>
      extensionSnapshot.menus
        .filter((menu) => menu.location === "explorer/context")
        .map((menu) => ({
          title:
            extensionSnapshot.commands.find((command) => command.command === menu.command)?.title ??
            menu.command,
          when: menu.when,
          run: (target: string) =>
            void extensionHost
              .executeCommand(menu.command, formatUri(fileUri(target)))
              .catch((error: unknown) => reportExtensionErrorRef.current(error)),
        })),
    [extensionSnapshot, extensionHost],
  );
  const reportExtensionErrorRef = useRef(reportExtensionError);
  reportExtensionErrorRef.current = reportExtensionError;
  // A file of a language coming to the front activates extensions waiting for it (IDE-07).
  const activeLanguage = activeDocument?.languageId;
  useEffect(() => {
    if (activeLanguage) void extensionHost.fire({ kind: "language", id: activeLanguage });
  }, [activeLanguage, extensionHost]);
  /** Revert File: the file as it is on disk, after asking when that loses unsaved changes.
   *  The question is the app's own dialog, not the platform's (ED-4.3): the unsaved edits are
   *  the only copy of that work, so it opens on Cancel and a reflexive Enter cannot throw
   *  them away. */
  const revertActive = () =>
    run(async () => {
      const doc = activeDocument;
      if (!doc) return;
      if (!doc.dirty) {
        await documents.reload(doc.key, { discard: true });
        return;
      }
      setDialog({
        title: "Revert File",
        message:
          "Discard unsaved changes and reload the file from disk? These edits exist nowhere else and cannot be got back.",
        confirmLabel: "Revert File",
        danger: true,
        // Let a failed reload reject into the dialog, which says so in place and keeps the
        // edits -- the platform's confirm had nowhere to report it.
        submit: () => documents.reload(doc.key, { discard: true }).then(() => undefined),
      });
    });
  /** Keep My Version: the other way out of a conflict; the next save replaces the disk's. */
  const keepMine = () =>
    run(async () => {
      if (activeDocument) await documents.keepLocal(activeDocument.key);
    });
  /** What the editor says about the document in front, from the document's own state. */
  const notice = ((): DocumentNotice | undefined => {
    const doc = activeDocument;
    if (!doc) return undefined;
    const status = documentStatus(doc);
    if (status === "conflicted")
      return {
        tone: "error",
        text: "This file changed on disk while it had unsaved changes. Nothing was overwritten; both versions are kept.",
        actions: [
          { label: "Revert File", run: () => void revertActive() },
          { label: "Keep My Version", run: () => void keepMine() },
        ],
      };
    if (status === "externallyChanged")
      return doc.external?.kind === "deleted"
        ? {
            tone: "warning",
            text: "This file was deleted on disk. Your text is kept here; saving recreates the file.",
          }
        : doc.external?.kind === "unreadable"
          ? {
              tone: "warning",
              text: `This file can no longer be read from disk (${doc.external.message}). Your text is kept here.`,
            }
          : {
              tone: "warning",
              text: "This file changed on disk.",
              actions: [{ label: "Revert File", run: () => void revertActive() }],
            };
    if (status === "saveFailed" && doc.save.kind === "failed")
      return {
        tone: "error",
        text: `The last save failed: ${doc.save.message} Your changes are kept.`,
      };
    if (status === "proposed")
      return {
        tone: "info",
        text: "Proposed content, not on disk. It is never saved over the file; accepting proposals is not available yet.",
      };
    if (status === "stale")
      return {
        tone: "warning",
        text: "Proposed content, and the file has changed since it was proposed.",
      };
    if (doc.readOnly && !editAnyway.has(doc.id))
      return {
        tone: "info",
        // A file outside the open folder is read-only because Yavin has no permission to write
        // it, not because the file system marked it so: Go to Definition into a dependency
        // opens one, and saying "on disk" about it would be false (ED-2).
        text: outsideWorkspace(doc.path)
          ? "This file is outside the folder you opened, so it is read-only here. Save As keeps a copy."
          : "This file is read-only on disk. Saving it here would fail; Save As keeps a copy.",
        actions: [
          {
            label: "Edit Anyway",
            run: () => setEditAnyway((previous) => new Set(previous).add(doc.id)),
          },
        ],
      };
    return undefined;
  })();
  /** Set for a Markdown document in front: how it is shown. */
  const markdownMode: MarkdownMode | undefined =
    activeDocument?.languageId === "markdown"
      ? (markdownModes.get(activeDocument.id) ?? "edit")
      : undefined;
  const showMarkdown = (mode: MarkdownMode) => {
    if (!activeDocument) return;
    const id = activeDocument.id;
    setMarkdownModes((previous) => new Map(previous).set(id, mode));
    // Back to the editor, the keyboard goes with it.
    if (mode !== "preview") requestAnimationFrame(() => editorRef.current?.focus());
  };
  /** An image in the workspace for a Markdown preview: its bytes, from the native side. */
  const loadImage = async (path: string): Promise<string> => {
    const bytes: unknown = await native("read_image_file", { path });
    // Raw bytes, or nothing is shown.
    if (!(bytes instanceof ArrayBuffer)) throw new Error("The image could not be read.");
    const type = IMAGE_TYPES[path.slice(path.lastIndexOf(".") + 1).toLowerCase()] ?? "image/png";
    return await new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(String(reader.result));
      reader.onerror = () => reject(reader.error);
      reader.readAsDataURL(new Blob([bytes], { type }));
    });
  };
  /** "Open in Editor" on a code block: a new, untitled document holding the code. */
  const openCode = (code: string, languageId: string | undefined) => {
    const doc = documents.createUntitled({ text: code, languageId });
    setTabs((prev) => [...prev, { id: doc.key, path: doc.key, name: doc.name }]);
    setActiveTabId(doc.key);
  };
  /** A link followed in a Markdown preview: a workspace file opens, a web page goes to the browser. */
  const openMarkdownLink = (link: MarkdownLink) => {
    if (link.kind === "file") void handleOpenFile(link.path);
    else if (link.kind === "web") void run(() => native("open_external_url", { url: link.url }));
  };
  /** The editor refuses typing into a read-only file until the user chooses to edit it. */
  const editorReadOnly = !!activeDocument?.readOnly && !editAnyway.has(activeDocument.id);
  /** Encoding, line endings and language of the document in front, for the status bars. */
  const documentDetails = activeDocument
    ? [
        activeDocument.encoding === "utf8bom" ? "UTF-8 with BOM" : "UTF-8",
        activeDocument.lineEnding === "crlf" ? "CRLF" : "LF",
        languageLabel(activeDocument.languageId),
      ]
    : undefined;

  useEffect(() => {
    // The hit's file by identity: the tab is keyed by its document's key, which may be another
    // spelling of the path ripgrep reported (`documents.get` resolves any spelling).
    const doc = pendingHit ? documents.get(pendingHit.path) : undefined;
    if (!pendingHit || !doc || activeTabId !== doc.key || diff) return;
    const content = doc.text;
    if (content === undefined) return;
    // The first document opened loads the editor itself: until it is there, the hit waits.
    // Showing the document reports the editor's state, which runs this again.
    if (!editorRef.current) return;
    const start = hitOffset(content, pendingHit);
    if (start === null) reportError("This search result changed. Search again to locate it.");
    else editorRef.current.revealRange(start, start + pendingHit.end - pendingHit.start);
    setPendingHit(null);
  }, [activeTabId, documentState, documents, pendingHit, diff, reportError, editorState]);

  const applyReplacements = async (changes: Replacement[], saved = false) => {
    const applied: Replacement[] = [];
    const errors: string[] = [];
    const revision = workspaceRevision.current;
    for (const change of changes) {
      try {
        if (workspaceRevision.current !== revision)
          throw new Error("Workspace changed; remaining files skipped");
        const doc = documents.get(change.path);
        if (doc) {
          // An open file is changed in its document -- an undoable edit -- and, for `saved`,
          // saved from there, so the document's base and the disk never disagree.
          if (doc.save.kind === "saving") throw new Error("File is being saved");
          // `before` may be the file as read from disk (Discard, Accept Ours/Theirs): the same
          // text as the document unless the file is CRLF or has a byte order mark (GIT-4).
          if (!sameAsDocumentText(doc.text, change.before))
            throw new Error("Editor changed; preview again");
          if (saved && doc.dirty)
            throw new Error("The editor has unsaved changes; save or revert it first");
          // The document's edit reaches its editor as one undoable step (the model bridge).
          // As document text; the save writes the file's own line endings and mark back.
          documents.edit(doc.key, decodeDocumentText(change.after).text);
          if (saved) await documents.save(doc.key);
        } else {
          await native("write_file_guarded", {
            path: change.path,
            // The whole text: this is the file as the preview read it, and the text is what
            // the applier has -- not a file it loaded and could fingerprint.
            expected: { text: change.before },
            content: change.after,
          });
        }
        applied.push(change);
      } catch (error) {
        errors.push(`${change.path}: ${String(error)}`);
      }
    }
    bumpGitRevision();
    return { applied, errors };
  };

  /**
   * After a Git command that may have rewritten open files: each is checked against the disk.
   * One with no unsaved edits follows it; one with edits is put in conflict, never overwritten.
   */
  const reconcileWorkspace = async () => {
    await documents.revalidate();
    await refreshTree();
  };

  const handleHunkAction = async (action: "stage" | "unstage" | "discard", hunkIndex: number) => {
    if (!diff?.repoId || !diff.kind) return;
    const entry = currentGit()
      .getSnapshot()
      .repos.find((r) => r.repoId === diff.repoId);
    if (!entry) return;
    const repo = entry.store.repository;
    const targetPath = diff.path;
    const targetKind = diff.kind;
    const targetText = diff.text;
    // A renamed file's diff needs both paths again on every reload, or Git shows it as a
    // whole new file.
    const targetOriginalPath = diff.originalPath;

    // Routed through the shared `guarded()` (same as commit/stage/pull/push) so a
    // hunk action sets the repo's busy flag, blocks conflicting concurrent
    // operations, and reports failures through the store's shared notice. The real
    // dirty flag is passed and `DIRTY_BLOCKED` decides which of the three kinds it
    // actually blocks -- only `discard-hunk` rewrites the file on disk, and it must be
    // blocked or a stale editor buffer's next save silently undoes the discard.
    // The bytes the diff on screen was computed from (GIT-12.4). Absent only for a diff with no
    // hunk actions, which cannot reach here -- the empty pair then compares against whatever Git
    // reports now and refuses, which is the safe direction.
    const expected = diff.blobIds ?? { index: "", worktree: "" };
    const ok = await guardedAffecting(entry, `${action}-hunk`, hasUnsavedChanges, async () => {
      if (action === "stage") await repo.stageHunks(targetPath, targetText, [hunkIndex], expected);
      else if (action === "unstage")
        await repo.unstageHunks(targetPath, targetText, [hunkIndex], expected);
      else await repo.discardHunks(targetPath, targetText, [hunkIndex], expected);
      return "Hunk updated.";
    });
    if (ok) {
      try {
        await reconcileWorkspace();
        bumpGitRevision();
      } catch (error) {
        entry.store.setNotice(String(error));
      }
    }

    // Re-fetch on both success and failure: a failed apply means the hunk
    // coordinates the user was looking at no longer matched the file (Git's own
    // context-line matching refuses a stale patch cleanly), so the diff view is
    // provably stale too and must not keep showing it as if nothing happened.
    try {
      const refreshed = await repo.diff(targetPath, targetKind === "staged", targetOriginalPath);
      // The ids move with the text: a diff refreshed after an action describes different bytes,
      // and keeping the old ids would refuse the user's next click on a diff that is current.
      const blobIds = await repo.blobIds(targetPath);
      setDiff(refreshed.trim() ? { ...diff, text: refreshed, blobIds } : null);
    } catch (error) {
      entry.store.setNotice(String(error));
    }
  };

  const hasEditor = !!activeTab && activeTab.id !== "welcome";
  activeKeyRef.current = hasEditor && activeTab ? activeTab.path : null;
  const activeKey = activeKeyRef.current;
  // The Outline and the symbol breadcrumbs follow the document in front.
  useEffect(() => outline.show(activeKey), [outline, activeKey]);
  useEffect(() => {
    if (activeKey) outline.refresh(activeKey);
  }, [outline, activeKey, lspRevision]);
  /** The language server of the file in front, as the status bar shows it. */
  const languageStatus = (() => {
    void lspRevision;
    const status = activeKeyRef.current ? lsp.statusFor(activeKeyRef.current) : null;
    if (!status || status.state === "stopped" || status.state === "stopping") return undefined;
    const described = describeStatus(status);
    return {
      ...described,
      onClick: () => {
        // EXT-33 E0.1: the project provides its own server: the user chooses, natively recorded.
        if (status.state === "approval") {
          const key = activeKeyRef.current ?? undefined;
          setDialog({
            title: `Choose the ${status.label} language server`,
            message: status.message,
            options: [
              {
                value: "project",
                label: "Use the project's server",
                description: "Runs the program this project provides, as it is now",
              },
              {
                value: "installed",
                label: "Use the installed server",
                description: "Runs the one installed on this computer, never the project's",
              },
            ],
            submit: async (choice) => {
              await native("lsp_choose_program", {
                server: status.serverId,
                root: status.folder,
                choice: choice === "project" ? "project" : "installed",
              });
              await lsp.restart(key);
            },
          });
          return;
        }
        if (
          status.state === "failed" ||
          status.state === "crashed" ||
          status.state === "unavailable"
        )
          void lsp.restart(activeKeyRef.current ?? undefined);
        else {
          showTerminal(true);
          showPanelView("output", "language servers");
        }
      },
    };
  })();
  const desktop = isTauri();
  // Quick open lists the whole workspace through the packaged search tool, not the lazy tree.
  const loadQuickOpen = () => {
    if (!desktop || !workspacePath) return;
    const revision = workspaceRevision.current;
    setQuickOpen({ files: [], note: "Loading workspace files…" });
    listFiles(workspacePath)
      .then(({ files, truncated }) => {
        if (revision === workspaceRevision.current)
          setQuickOpen({ files, note: truncated ? "Some files could not be listed." : "" });
      })
      .catch((error) => setQuickOpen({ files: [], note: String(error) }));
  };
  /**
   * The terminal that had the keyboard when the palette opened: opening the palette takes the
   * keyboard, and a command chosen there (Copy, Paste in the terminal) is about where the user
   * was, as in any editor.
   */
  const paletteTerminal = useRef<TerminalId | null>(null);
  const openPalette = (mode: "files" | "commands" | "symbols" | "workspaceSymbols") => {
    paletteTerminal.current = terminalUi.getSnapshot().keyboard;
    if (!quickOpen?.files.length) loadQuickOpen();
    setPaletteMode(mode);
    setIsCommandPaletteOpen(true);
  };
  /** An untitled document in a new tab: edited in memory, saved with Save As. */
  const newUntitled = (name?: string) => {
    const doc = documents.createUntitled({ name });
    setTabs((prev) => [...prev, { id: doc.key, path: doc.key, name: doc.name }]);
    setActiveTabId(doc.key);
  };
  const newFile = () => {
    if (!desktop) {
      // The browser preview has no disk, so a new file is an untitled document.
      newUntitled("Untitled.ts");
      return;
    }
    if (!workspacePath) {
      // Reachable from the welcome page, which is precisely the window with no folder in it.
      // The dialog would have asked for a path relative to a workspace that is not open, and
      // the save would have failed with "Open a workspace first" after the typing was done.
      handleOpenFolderDialog();
      return;
    }
    setDialog({
      title: "New file",
      afterClose: () => editorRef.current?.focus(),
      message: "Enter a path relative to the workspace. Existing files will not be overwritten.",
      input: "untitled.ts",
      submit: async (value) => {
        const relative = value.trim();
        const problem = validateEntryName(relative, true);
        if (problem) throw new Error(problem);
        const path = workspacePath.replace(/\/$/, "") + "/" + relative;
        await native("create_file", { path });
        await handleOpenFile(path);
        await refreshAround(path);
      },
    });
  };
  const closeAll = async () => {
    if (documents.anySaving()) throw new Error("Wait for saves to finish before closing editors.");
    const unsaved = dirtyDocs();
    if (unsaved.length && !(await keepOrDiscard("close-editors", unsaved))) return;
    rememberClosed(tabs.flatMap((tab) => documents.get(tab.id)?.path ?? []));
    // Untitled and proposed buffers cannot be reopened once everything closes: drop their trail
    // entries. Disk files stay, so Back still reopens them.
    for (const tab of tabs) {
      const doc = documents.get(tab.id);
      if (doc && doc.source.kind !== "disk") navHistory.forget(doc.key);
    }
    setTabs([WELCOME_TAB]);
    setActiveTabId("welcome");
    documents.reset();
    views.clear();
  };
  const edit = (action: EditorAction) => editorRef.current?.execute(action);
  const navigateTab = (direction: number) => {
    if (!tabs.length) return;
    const index = tabs.findIndex((tab) => tab.id === activeTabId);
    setActiveTabId(tabs[(index + direction + tabs.length) % tabs.length].id);
  };
  // --- The terminal as part of the IDE (TERMINAL-06) -----------------------------------------
  /** The terminal in front of the panel: what most terminal commands act on. */
  const frontTerminal = terminalUi.focusedId();
  /** The terminal with the keyboard (or that had it when the palette opened). */
  const keyboardTerminal = isCommandPaletteOpen ? paletteTerminal.current : terminalView.keyboard;
  /**
   * Shows `id`'s folder in the Explorer: the one its shell reported, when that is a local folder
   * of this workspace. Otherwise says why, and shows nothing -- a guess would be worse.
   */
  /**
   * Whether a folder is still on disk (TERM-5.3).
   *
   * `list_workspace_files` at one level: the lightest native call that answers it, and the one
   * the Explorer already uses, so the answer is the Explorer's own view of the disk rather than
   * a second opinion. A folder that is not there refuses the listing; the `is_dir` check is for
   * a path that has become a *file*, which a reveal would also be wrong about.
   */
  const folderIsOnDisk = async (path: string) => {
    const listing = (await native("list_workspace_files", { path, maxDepth: 1 })) as {
      is_dir?: boolean;
    } | null;
    return listing?.is_dir === true;
  };
  const revealTerminalFolder = (id: TerminalId) => {
    const session = terminalUi.service.get(id);
    if (!session) return;
    setActiveActivityTab("explorer");
    setIsSidebarOpen(true);
    // Checked against the disk, not just against the state: the shell reported this folder at
    // some point, and it may have been deleted since (TERM-5.3).
    void revealableFolderOnDisk(session.shell, workspace.folders, folderIsOnDisk).then((folder) => {
      if (!folder.ok) {
        reportError(folder.reason);
        return;
      }
      void explorerStore.reveal(folder.path).then((shown) => {
        if (!shown) reportError(`${folder.path} could not be shown in the Explorer.`);
      });
    });
  };
  /** The IDE's side of the terminals, for the panel and its views. */
  const terminalIde = {
    resolve: (link: Parameters<typeof resolvePathLink>[0], session: TerminalSessionView) =>
      resolvePathLink(link, {
        // A relative path is relative to where the shell is; a shell that never reported a
        // folder and was started in the workspace root is still there as far as anyone knows.
        base:
          terminalFolder(session) ??
          (session.shell.reported || session.profile?.cwd ? null : (workspace.folders[0] ?? null)),
        folders: workspace.folders,
        msys: session.shell.pathStyle === "msys",
      }),
    open: async (target: unknown) => {
      const { path, line, column } = target as { path: string; line?: number; column?: number };
      // Checked here rather than in `resolve` (TERM-8.2): `resolve` runs on every pointer move
      // over a row, and a stat per move would be one per cell crossed. A click happens once.
      //
      // `list_workspace_files` describes the path itself, whatever it is, and refuses a path
      // that is not there -- the lightest native call that answers the question, and the one the
      // Explorer already uses, so the answer is its view of the disk rather than a second one.
      try {
        const entry = (await native("list_workspace_files", { path, maxDepth: 1 })) as {
          is_dir?: boolean;
        } | null;
        // A path that has become a folder is not a file to open either, and opening it would
        // show an empty editor for it -- the same wrong answer by a different route.
        if (entry?.is_dir !== false) return `${path} is not a file any more.`;
      } catch {
        return `${path} is not there any more.`;
      }
      const at = column ?? 1;
      openLocation(
        path,
        line
          ? { startLineNumber: line, startColumn: at, endLineNumber: line, endColumn: at }
          : undefined,
      );
      return null;
    },
    skipShell: (event: KeyboardEvent) =>
      keyContext.current.commands.some(
        (command) =>
          command.skipShell && command.shortcut && matchesShortcut(event, command.shortcut),
      ),
    revealFolder: revealTerminalFolder,
  };

  // Read through `navState` so the Back/Forward commands re-enable as the trail grows and the
  // cursor moves along it (`useSyncExternalStore` above redraws the window when it changes).
  void navState;
  const canGoBack = navHistory.canGoBack();
  const canGoForward = navHistory.canGoForward();

  /**
   * The third-party notices, read out of the bundle and shown (REL-9.3).
   *
   * One function, two ways in: Help > Third-Party Licences and the button on About. Shared rather
   * than duplicated so the two cannot drift into showing different things.
   */
  const showLicences = () =>
    run(async () => {
      const notices = await native("read_notices", {});
      setDialog({
        title: "Third-party licences",
        message:
          "The software Yavin IDE includes, and the terms it is used under. Generated from the " +
          "project's lockfiles at build time.",
        document: notices,
      });
    });
  const builtInCommands: AppCommand[] = [
    // --- Extensions (IDE-09) ---
    {
      id: "extensions.open",
      menu: "Extensions",
      label: "Open Extensions",
      shortcut: "Mod+Shift+x",
      run: () => showExtensions(),
    },
    {
      id: "extensions.search",
      menu: "Extensions",
      label: "Search Extensions",
      run: () => showExtensions("search"),
    },
    {
      id: "extensions.checkForUpdates",
      menu: "Extensions",
      label: "Check for Updates",
      run: () => showExtensions("checkUpdates"),
    },
    {
      id: "extensions.installed",
      menu: "Extensions",
      label: "Installed Extensions",
      run: () => showExtensions("installed"),
    },
    {
      id: "extensions.recommended",
      menu: "Extensions",
      label: "Recommended Extensions",
      run: () => showExtensions("recommended"),
    },
    {
      id: "extensions.reload",
      menu: "Extensions",
      label: "Reload",
      run: () => void extensionHost.reload().catch(reportExtensionError),
    },
    {
      id: "extensions.enable",
      menu: "Extensions",
      label: "Enable",
      run: () =>
        pickExtension(
          "Enable which extension?",
          extensionRegistry.getSnapshot().extensions.filter((one) => !one.enabled),
          (id) => extensionRegistry.setEnabled(id, true),
          "Every installed extension is enabled.",
        ),
    },
    {
      id: "extensions.disable",
      menu: "Extensions",
      label: "Disable",
      run: () =>
        pickExtension(
          "Disable which extension?",
          extensionRegistry.getSnapshot().extensions.filter((one) => one.enabled),
          (id) => extensionRegistry.setEnabled(id, false),
          "No extension is enabled.",
        ),
    },
    {
      id: "extensions.uninstall",
      menu: "Extensions",
      label: "Uninstall",
      run: () =>
        pickExtension(
          "Uninstall which extension?",
          extensionRegistry
            .getSnapshot()
            .extensions.filter((one) => extensionInstaller.removable(one)),
          confirmUninstall,
          "No extension installed in Yavin's extensions folder.",
        ),
    },
    {
      id: "view.search",
      menu: "View",
      label: "Search in Files",
      shortcut: "Mod+Shift+f",
      run: () => {
        setActiveActivityTab("search");
        setIsSidebarOpen(true);
        setSearchFocus((v) => v + 1);
      },
    },
    {
      id: "view.replace",
      menu: "View",
      label: "Replace in Files",
      shortcut: "Mod+Shift+h",
      run: () => {
        setActiveActivityTab("search");
        setIsSidebarOpen(true);
        setSearchFocus((v) => v + 1);
        setReplaceRequest((v) => v + 1);
      },
    },
    {
      id: "view.sourceControl",
      menu: "View",
      label: "Source Control",
      shortcut: "Mod+Shift+g",
      run: () => {
        setActiveActivityTab("git");
        setIsSidebarOpen(true);
      },
    },
    {
      id: "file.new",
      menu: "File",
      label: "New File…",
      shortcut: "Mod+n",
      disabled: desktop && !workspacePath,
      run: newFile,
    },
    {
      id: "file.open",
      menu: "File",
      label: "Open File…",
      shortcut: "Mod+o",
      // Any file the user picks, wherever it is, with or without a folder open (ED-2).
      disabled: !desktop,
      run: async () => {
        const selected = await native("open_file_dialog");
        if (selected) await handleOpenFile(selected);
      },
    },
    {
      id: "file.folder",
      menu: "File",
      label: "Open Folder…",
      shortcut: "Mod+Shift+o",
      disabled: !desktop,
      run: handleOpenFolderDialog,
    },
    {
      id: "file.newText",
      menu: "File",
      label: "New Text File",
      shortcut: "Mod+Alt+n",
      run: () => newUntitled(),
    },
    {
      id: "file.save",
      menu: "File",
      label: "Save",
      shortcut: "Mod+s",
      // A file deleted on disk can be saved without edits: that recreates it.
      disabled:
        !desktop ||
        !activeDocument ||
        !(activeDocument.dirty || activeDocument.external?.kind === "deleted"),
      run: () => handleSaveFile(activeTabId),
    },
    {
      id: "file.saveAs",
      menu: "File",
      label: "Save As…",
      disabled: !desktop || !activeDocument || activeDocument.source.kind === "proposed",
      run: () => run(() => saveAs(activeTabId)),
    },
    {
      id: "file.saveAll",
      menu: "File",
      label: "Save All",
      shortcut: "Mod+Shift+s",
      disabled: !desktop || !hasUnsavedChanges,
      run: async () => {
        if (documents.anySaving()) throw new Error("A save is already in progress.");
        const dirtyTabs = tabs.filter((tab) => tab.dirty);
        // Files first, in tab order; then each untitled document asks where it goes. Each is
        // saved on its own (ED-6): one that cannot be does not leave the rest unsaved.
        const kindOf = (path: string) => documents.get(path)?.source.kind;
        const outcome = await saveEach([
          ...dirtyTabs
            .filter((tab) => kindOf(tab.path) === "disk")
            .map((tab) => ({ name: tab.name, save: () => documents.save(tab.path) })),
          ...dirtyTabs
            .filter((tab) => kindOf(tab.path) === "untitled")
            .map((tab) => ({ name: tab.name, save: () => saveAs(tab.path) })),
        ]);
        // Every other write path (single save, hunk reconcile, every Explorer
        // op) already bumps this once its own writes settle; Save All omitted
        // it, leaving Git status to fall back entirely on the ~300ms watcher
        // latency instead of the immediate trigger every other path gets.
        if (dirtyTabs.length) bumpGitRevision();
        const problem = saveAllProblem(outcome);
        if (problem) throw new Error(problem);
      },
    },
    {
      // Takes the file as it is on disk -- after asking, when that loses unsaved changes.
      id: "file.revert",
      menu: "File",
      label: "Revert File",
      disabled: !desktop || activeDocument?.source.kind !== "disk",
      run: revertActive,
    },
    {
      // The other way out of a conflict: keep the editor's version, to replace the disk's on
      // the next save.
      id: "file.keepMine",
      menu: "File",
      label: "Keep My Version",
      disabled: !activeDocument || documentStatus(activeDocument) !== "conflicted",
      reason: "Only for a file that changed on disk while it had unsaved changes",
      run: keepMine,
    },
    {
      id: "file.close",
      menu: "File",
      label: "Close Editor",
      shortcut: "Mod+w",
      disabled: !hasEditor,
      run: () => handleCloseTab(activeTabId),
    },
    {
      id: "file.closeOthers",
      menu: "File",
      label: "Close Other Editors",
      disabled: tabs.length <= 1,
      run: () => closeTabs(otherTabs(activeTabId)),
    },
    {
      id: "file.closeLeft",
      menu: "File",
      label: "Close Editors to the Left",
      disabled: !tabsLeftOf(activeTabId).length,
      reason: "No editors to the left of this one",
      run: () => closeTabs(tabsLeftOf(activeTabId)),
    },
    {
      id: "file.closeRight",
      menu: "File",
      label: "Close Editors to the Right",
      disabled: !tabsRightOf(activeTabId).length,
      reason: "No editors to the right of this one",
      run: () => closeTabs(tabsRightOf(activeTabId)),
    },
    {
      id: "file.closeSaved",
      menu: "File",
      label: "Close Saved Editors",
      disabled: !savedTabs().length,
      run: () => closeTabs(savedTabs()),
    },
    {
      id: "file.closeAll",
      menu: "File",
      label: "Close All Editors",
      disabled: !hasEditor && tabs.length <= 1,
      run: closeAll,
    },
    {
      id: "file.reopenClosed",
      menu: "File",
      label: "Reopen Closed Editor",
      shortcut: "Mod+Shift+t",
      disabled: !closedFiles.current.length,
      reason: "No editor has been closed",
      run: reopenClosed,
    },
    {
      // Shown in Yavin's own Explorer, by its store: ancestors expanded and listed, selected.
      id: "view.revealInExplorer",
      menu: "View",
      label: "Reveal Active File in Explorer",
      disabled: !activeDocument?.path,
      reason: "Open a file first",
      run: () => {
        if (!activeDocument?.path) return;
        setActiveActivityTab("explorer");
        setIsSidebarOpen(true);
        void explorerStore.reveal(activeDocument.path);
      },
    },
    {
      id: "file.reveal",
      menu: "File",
      label: "Reveal in File Explorer",
      // Only a file on disk has somewhere to be revealed: an untitled document or a webview
      // tab has no path, and its tab id failed path validation with an error banner (ED-12).
      disabled: !desktop || activeDocument?.source.kind !== "disk" || !activeDocument.path,
      run: () => {
        if (activeDocument?.source.kind === "disk" && activeDocument.path)
          handleReveal(activeDocument.path);
      },
    },
    {
      id: "file.settings",
      menu: "File",
      label: "Settings",
      shortcut: "Mod+,",
      run: () => {
        setKeybindingsOpen(false);
        setSettingsOpen(true);
      },
    },
    {
      id: "file.keyboardShortcuts",
      menu: "File",
      label: "Keyboard Shortcuts",
      shortcut: "Mod+Alt+,",
      run: () => {
        setSettingsOpen(false);
        setKeybindingsOpen(true);
      },
    },
    {
      // The status bar only carries a trust entry point while restricted, so this is the way
      // back to the decision once a folder is trusted -- otherwise trust could never be revoked.
      id: "file.trust",
      menu: "File",
      label: "Manage Workspace Trust",
      disabled: !desktop,
      run: () => setTrustDialog("manage"),
    },
    {
      id: "file.exit",
      menu: "File",
      label: "Exit",
      disabled: !desktop,
      run: async () => {
        const { getCurrentWindow } = await import("@tauri-apps/api/window");
        await getCurrentWindow().close();
      },
    },
    {
      id: "edit.undo",
      menu: "Edit",
      label: "Undo",
      shortcut: "Mod+z",
      disabled: !hasEditor || !editorState.canUndo,
      run: () => edit("undo"),
    },
    {
      id: "edit.redo",
      menu: "Edit",
      label: "Redo",
      shortcut: "Mod+Shift+z",
      disabled: !hasEditor || !editorState.canRedo,
      run: () => edit("redo"),
    },
    {
      id: "edit.cut",
      menu: "Edit",
      label: "Cut",
      shortcut: "Mod+x",
      disabled: !hasEditor || !editorState.selected,
      run: () => edit("cut"),
    },
    {
      id: "edit.copy",
      menu: "Edit",
      label: "Copy",
      shortcut: "Mod+c",
      disabled: !hasEditor || !editorState.selected,
      run: () => edit("copy"),
    },
    {
      id: "edit.paste",
      menu: "Edit",
      label: "Paste",
      shortcut: "Mod+v",
      disabled: !hasEditor,
      run: () => edit("paste"),
    },
    {
      id: "edit.find",
      menu: "Edit",
      label: "Find…",
      shortcut: "Mod+f",
      disabled: !hasEditor,
      // With a Markdown preview in place of its editor, Find searches the preview.
      run: () => (markdownMode === "preview" ? previewRef.current?.find() : edit("find")),
    },
    {
      id: "edit.replace",
      menu: "Edit",
      label: "Replace…",
      shortcut: "Mod+h",
      disabled: !hasEditor,
      run: () => edit("replace"),
    },
    {
      id: "selection.all",
      menu: "Selection",
      label: "Select All",
      shortcut: "Mod+a",
      disabled: !hasEditor,
      run: () => edit("selectAll"),
    },
    {
      id: "selection.line",
      menu: "Selection",
      label: "Select Line",
      shortcut: "Mod+l",
      disabled: !hasEditor,
      run: () => edit("selectLine"),
    },
    {
      id: "selection.duplicate",
      menu: "Selection",
      label: "Duplicate Selection or Line",
      shortcut: "Mod+Shift+d",
      disabled: !hasEditor,
      run: () => edit("duplicate"),
    },
    // Monaco's own line commands, which its keybindings already run in the editor; listed
    // here so the menus and the shortcut help show them.
    ...(
      [
        ["selection.copyLineUp", "Copy Line Up", "Shift+Alt+ArrowUp", "copyLineUp"],
        ["selection.copyLineDown", "Copy Line Down", "Shift+Alt+ArrowDown", "copyLineDown"],
        ["selection.moveLineUp", "Move Line Up", "Alt+ArrowUp", "moveLineUp"],
        ["selection.moveLineDown", "Move Line Down", "Alt+ArrowDown", "moveLineDown"],
        ["edit.deleteLine", "Delete Line", "Mod+Shift+k", "deleteLine"],
        ["edit.toggleComment", "Toggle Line Comment", "Mod+/", "toggleComment"],
        ["edit.indent", "Indent Line", "Mod+]", "indent"],
        ["edit.outdent", "Outdent Line", "Mod+[", "outdent"],
      ] as const
    ).map(([id, label, shortcut, action]) => ({
      id,
      menu: id.startsWith("edit.") ? "Edit" : "Selection",
      label,
      shortcut,
      disabled: !hasEditor,
      run: () => edit(action),
    })),
    {
      id: "view.commands",
      menu: "View",
      label: "Command Palette…",
      shortcut: "Mod+Shift+p",
      skipShell: true,
      run: () => openPalette("commands"),
    },
    {
      id: "view.sidebar",
      menu: "View",
      label: "Primary Sidebar",
      shortcut: "Mod+b",
      checked: isSidebarOpen,
      run: () => setIsSidebarOpen((prev) => !prev),
    },
    {
      id: "view.panel",
      menu: "View",
      label: "Bottom Panel",
      shortcut: "Mod+" + String.fromCharCode(96),
      skipShell: true,
      checked: isTerminalOpen,
      run: () => showTerminal((prev) => !prev),
    },
    ...(showAI
      ? [
          {
            id: "view.ai",
            menu: "View" as const,
            label: "AI Assistant Panel",
            checked: isAIOpen,
            run: () => setIsAIOpen((prev) => !prev),
          },
        ]
      : []),
    {
      id: "view.wrap",
      menu: "View",
      label: "Word Wrap",
      shortcut: "Alt+z",
      checked: wordWrap,
      run: () => changeSetting(EDITOR_SETTINGS.wordWrap, !wordWrap),
    },
    {
      id: "view.markdownPreview",
      menu: "View",
      label: "Toggle Markdown Preview",
      shortcut: "Mod+Shift+v",
      disabled: !markdownMode,
      reason: "Open a Markdown file first",
      run: () => showMarkdown(markdownMode === "preview" ? "edit" : "preview"),
    },
    {
      id: "view.markdownPreviewSide",
      menu: "View",
      label: "Open Markdown Preview to the Side",
      disabled: !markdownMode,
      reason: "Open a Markdown file first",
      run: () => showMarkdown(markdownMode === "split" ? "edit" : "split"),
    },
    {
      // The way back to a minimap turned off from its own menu, as in VS Code.
      id: "view.minimap",
      menu: "View",
      label: "Minimap",
      checked: minimap.enabled,
      run: () => changeMinimap({ enabled: !minimap.enabled }),
    },
    {
      id: "view.zoomIn",
      menu: "View",
      label: "Zoom In",
      shortcut: "Mod+=",
      disabled: zoom >= 2,
      run: () => changeSetting(EDITOR_SETTINGS.zoom, Math.min(2, Math.round(zoom * 10 + 1) / 10)),
    },
    {
      id: "view.zoomOut",
      menu: "View",
      label: "Zoom Out",
      shortcut: "Mod+-",
      disabled: zoom <= 0.7,
      run: () => changeSetting(EDITOR_SETTINGS.zoom, Math.max(0.7, Math.round(zoom * 10 - 1) / 10)),
    },
    {
      id: "view.zoomReset",
      menu: "View",
      label: "Reset Zoom",
      shortcut: "Mod+0",
      run: () => changeSetting(EDITOR_SETTINGS.zoom, 1),
    },
    {
      id: "run.task",
      menu: "Run",
      label: "Run Task…",
      disabled: !taskSnapshot.workspace,
      reason: "Open a folder first",
      run: () => {
        if (!taskSnapshot.tasks.length) {
          reportError("There are no tasks yet. Run › Configure Tasks adds them.");
          return;
        }
        chooseTask(
          "Run Task",
          taskSnapshot.tasks.map((task) => ({
            id: task.id,
            label: task.label,
            detail: `${task.command}${
              task.scope === "workspace"
                ? " (workspace)"
                : task.scope === "discovered"
                  ? " (discovered)"
                  : ""
            }`,
          })),
          runTask,
        );
      },
    },
    {
      id: "run.build",
      menu: "Run",
      label: "Run Build Task",
      shortcut: "Mod+Shift+b",
      disabled: !taskSnapshot.workspace,
      reason: "Open a folder first",
      run: () => runGroup("build"),
    },
    {
      id: "run.test",
      menu: "Run",
      label: "Run Test Task",
      disabled: !taskSnapshot.workspace,
      reason: "Open a folder first",
      run: () => runGroup("test"),
    },
    {
      id: "run.showRunning",
      menu: "Run",
      label: "Show Running Tasks",
      run: () => {
        setActiveActivityTab("run");
        setIsSidebarOpen(true);
      },
    },
    {
      id: "run.stop",
      menu: "Run",
      label: "Stop Task",
      disabled: !activeRuns.length,
      reason: "No task is running",
      run: () => {
        if (activeRuns.length === 1) tasks.cancel(activeRuns[0].executionId);
        else
          chooseTask(
            "Stop Task",
            activeRuns.map((run) => ({ id: run.executionId, label: run.label, detail: run.state })),
            (id) => tasks.cancel(id),
          );
      },
    },
    {
      id: "run.configure",
      menu: "Run",
      label: "Configure Tasks",
      run: configureTasks,
    },
    // Debugging (IDE-05). F5 starts a session, or continues a paused one.
    {
      id: "debug.start",
      menu: "Run",
      label: "Start Debugging",
      shortcut: "F5",
      disabled: !(debugControls.start || debugControls.continue),
      reason: debugSnapshot.workspace ? "A debug session is running" : "Open a folder first",
      run: () => (debugControls.continue ? debugCommand("continue") : startDebugging()),
    },
    {
      id: "debug.stop",
      menu: "Run",
      label: "Stop Debugging",
      shortcut: "Shift+F5",
      disabled: !debugControls.stop,
      reason: "No debug session",
      run: () => debugCommand("stop"),
    },
    {
      id: "debug.restart",
      menu: "Run",
      label: "Restart Debugging",
      shortcut: "Mod+Shift+F5",
      disabled: !debugControls.restart,
      reason: debugSnapshot.session
        ? "This debug adapter cannot restart a session"
        : "No debug session",
      run: () => debugCommand("restart"),
    },
    {
      id: "debug.continue",
      menu: "Run",
      label: "Continue",
      disabled: !debugControls.continue,
      reason: "The program is not paused",
      run: () => debugCommand("continue"),
    },
    {
      id: "debug.pause",
      menu: "Run",
      label: "Pause",
      shortcut: "F6",
      disabled: !debugControls.pause,
      reason: "No program is running",
      run: () => debugCommand("pause"),
    },
    {
      id: "debug.stepOver",
      menu: "Run",
      label: "Step Over",
      shortcut: "F10",
      disabled: !debugControls.stepOver,
      reason: "The program is not paused",
      run: () => debugCommand("stepOver"),
    },
    {
      id: "debug.stepInto",
      menu: "Run",
      label: "Step Into",
      shortcut: "F11",
      disabled: !debugControls.stepInto,
      reason: "The program is not paused",
      run: () => debugCommand("stepInto"),
    },
    {
      id: "debug.stepOut",
      menu: "Run",
      label: "Step Out",
      shortcut: "Shift+F11",
      disabled: !debugControls.stepOut,
      reason: "The program is not paused",
      run: () => debugCommand("stepOut"),
    },
    {
      id: "debug.toggleBreakpoint",
      menu: "Run",
      label: "Toggle Breakpoint",
      shortcut: "F9",
      disabled: !workspaceBreakpoints || !activeTab?.path,
      reason: "Open a file of the workspace",
      run: () => {
        const uri = activeTab?.path ? documents.get(activeTab.path)?.uri : undefined;
        const line = cursorStatus.get()?.line;
        if (!uri || !line) {
          reportError("Put the cursor on a line of a file to toggle its breakpoint.");
          return;
        }
        toggleBreakpointAt(uri, line);
      },
    },
    {
      id: "debug.removeAllBreakpoints",
      menu: "Run",
      label: "Remove All Breakpoints",
      disabled: !workspaceBreakpoints,
      reason: "Open a folder first",
      run: () => workspaceBreakpoints?.clear(),
    },
    {
      id: "debug.configure",
      menu: "Run",
      label: "Configure Debugging",
      run: configureDebugging,
    },
    {
      id: "go.file",
      menu: "Go",
      label: "Go to File…",
      shortcut: "Mod+p",
      run: () => openPalette("files"),
    },
    // Language features: each needs a server that offers it for the file in front.
    ...(() => {
      void lspRevision;
      const key = hasEditor && activeTab ? activeTab.path : null;
      const capabilities = key ? lsp.capabilities(key) : null;
      const action = (
        id: string,
        menu: string,
        label: string,
        actionId: string,
        available: unknown,
        shortcut?: string,
      ): AppCommand => ({
        id,
        menu,
        label,
        shortcut,
        disabled: !available,
        reason: "No language server offers this for the file in front",
        run: () => editorRef.current?.runAction(actionId),
      });
      return [
        action(
          "lsp.definition",
          "Go",
          "Go to Definition",
          "editor.action.revealDefinition",
          capabilities?.definitionProvider,
          "F12",
        ),
        action(
          "lsp.declaration",
          "Go",
          "Go to Declaration",
          "editor.action.revealDeclaration",
          capabilities?.declarationProvider,
        ),
        action(
          "lsp.typeDefinition",
          "Go",
          "Go to Type Definition",
          "editor.action.goToTypeDefinition",
          capabilities?.typeDefinitionProvider,
        ),
        action(
          "lsp.implementation",
          "Go",
          "Go to Implementations",
          "editor.action.goToImplementation",
          capabilities?.implementationProvider,
        ),
        action(
          "lsp.references",
          "Go",
          "Find All References",
          "yavin.lsp.findReferences",
          capabilities?.referencesProvider,
          "Shift+F12",
        ),
        {
          id: "lsp.documentSymbol",
          menu: "Go",
          label: "Go to Symbol in Editor…",
          disabled: !capabilities?.documentSymbolProvider,
          reason: "No language server offers symbols for the file in front",
          run: () => openPalette("symbols"),
        },
        {
          id: "lsp.workspaceSymbol",
          menu: "Go",
          label: "Go to Symbol in Workspace…",
          shortcut: "Mod+t",
          disabled: !lsp
            .readyServers()
            .some((server) => server.capabilities.workspaceSymbolProvider),
          reason: "No language server offers workspace symbols",
          run: () => openPalette("workspaceSymbols"),
        },
        action(
          "lsp.nextProblem",
          "Go",
          "Next Problem",
          "editor.action.marker.next",
          hasEditor,
          "F8",
        ),
        action(
          "lsp.rename",
          "Edit",
          "Rename Symbol",
          "editor.action.rename",
          capabilities?.renameProvider,
          "F2",
        ),
        action(
          "lsp.format",
          "Edit",
          "Format Document",
          "editor.action.formatDocument",
          capabilities?.documentFormattingProvider,
          "Shift+Alt+f",
        ),
        // WS17: Format Selection — Monaco's built-in action formats only the selection (and an
        // empty selection's current line, never the whole document). Gated on the server's range
        // capability so it is offered only where it can be done.
        action(
          "lsp.formatSelection",
          "Edit",
          "Format Selection",
          "editor.action.formatSelection",
          capabilities?.documentRangeFormattingProvider,
        ),
        action(
          "lsp.quickFix",
          "Edit",
          "Quick Fix…",
          "editor.action.quickFix",
          capabilities?.codeActionProvider,
          "Mod+.",
        ),
        action(
          "lsp.suggest",
          "Edit",
          "Trigger Suggest",
          "editor.action.triggerSuggest",
          capabilities?.completionProvider,
        ),
        {
          id: "lsp.restart",
          menu: "View",
          label: "Restart Language Servers",
          disabled: !desktop,
          reason: "Available in the desktop app",
          run: () => lsp.restart(),
        },
        {
          id: "lsp.output",
          menu: "View",
          label: "Show Language Server Output",
          run: () => {
            showTerminal(true);
            showPanelView("output", "language servers");
          },
        },
      ];
    })(),
    {
      id: "go.line",
      menu: "Go",
      label: "Go to Line…",
      shortcut: "Mod+g",
      disabled: !hasEditor,
      run: () =>
        setDialog({
          title: "Go to line",
          input: "1",
          afterClose: () => editorRef.current?.focus(),
          submit: (value) => {
            if (!/^\d+$/.test(value.trim())) throw new Error("Enter a positive whole line number.");
            editorRef.current?.goToLine(Number(value));
          },
        }),
    },
    {
      id: "go.back",
      menu: "Go",
      label: "Go Back",
      shortcut: "Alt+ArrowLeft",
      disabled: !canGoBack,
      reason: "No earlier place to go back to",
      run: goBack,
    },
    {
      id: "go.forward",
      menu: "Go",
      label: "Go Forward",
      shortcut: "Alt+ArrowRight",
      disabled: !canGoForward,
      reason: "No later place to go forward to",
      run: goForward,
    },
    {
      id: "go.previous",
      menu: "Go",
      label: "Previous Editor",
      shortcut: "Mod+PageUp",
      disabled: tabs.length < 2,
      run: () => navigateTab(-1),
    },
    {
      id: "go.next",
      menu: "Go",
      label: "Next Editor",
      shortcut: "Mod+PageDown",
      disabled: tabs.length < 2,
      run: () => navigateTab(1),
    },
    {
      id: "terminal.toggle",
      menu: "Terminal",
      label: "Show / Hide Panel",
      checked: isTerminalOpen,
      run: () => showTerminal((prev) => !prev),
    },
    {
      id: "terminal.new",
      menu: "Terminal",
      label: "New Terminal",
      shortcut: "Mod+Shift+" + String.fromCharCode(96),
      run: () => openTerminal(),
    },
    {
      // In the folder of the file in the editor; an untitled or proposed document has none,
      // so the workspace root.
      id: "terminal.openHere",
      menu: "Terminal",
      label: "Open Integrated Terminal Here",
      disabled: !hasEditor,
      reason: "Open a file first",
      run: () => {
        const cwd = editorTerminalCwd(activeDocument, workspace.folders[0] ?? null);
        if (cwd) openTerminalIn(cwd);
        else openTerminal();
      },
    },
    {
      id: "terminal.focus",
      menu: "Terminal",
      label: "Focus Terminal",
      run: () => {
        revealTerminals();
        if (!frontTerminal) workspaces.current().services.terminalUi.newTerminal();
        workspaces.current().services.terminalUi.requestFocus();
      },
    },
    {
      id: "terminal.split",
      menu: "Terminal",
      label: "Split Terminal",
      run: () => {
        revealTerminals();
        workspaces.current().services.terminalUi.toggleSplit();
      },
    },
    {
      id: "terminal.revealFolder",
      menu: "Terminal",
      label: "Reveal Current Folder in Explorer",
      disabled: !frontTerminal,
      reason: "No terminal is open",
      run: () => {
        if (frontTerminal) revealTerminalFolder(frontTerminal);
      },
    },
    {
      id: "terminal.clear",
      menu: "Terminal",
      label: "Clear Terminal",
      disabled: !isTerminalOpen || !frontTerminal,
      reason: "Show a terminal first",
      run: () => {
        if (frontTerminal) terminalUi.viewOf(frontTerminal)?.clear();
      },
    },
    {
      id: "terminal.find",
      menu: "Terminal",
      label: "Find in Terminal",
      shortcut: "Mod+Shift+f",
      scope: "terminal",
      disabled: !isTerminalOpen || !frontTerminal,
      reason: "Show a terminal first",
      run: () => {
        revealTerminals();
        terminalUi.openFind();
      },
    },
    {
      id: "terminal.copy",
      menu: "Terminal",
      label: "Copy Selection",
      shortcut: "Mod+Shift+c",
      scope: "terminal",
      disabled: !keyboardTerminal,
      reason: "Focus a terminal first",
      run: () => {
        if (keyboardTerminal) terminalUi.viewOf(keyboardTerminal)?.copySelection();
      },
    },
    {
      id: "terminal.paste",
      menu: "Terminal",
      label: "Paste into Terminal",
      shortcut: "Mod+Shift+v",
      scope: "terminal",
      disabled: !keyboardTerminal,
      reason: "Focus a terminal first",
      run: () => {
        if (keyboardTerminal) terminalUi.viewOf(keyboardTerminal)?.paste();
      },
    },
    {
      id: "terminal.selectAll",
      menu: "Terminal",
      label: "Select All in Terminal",
      disabled: !keyboardTerminal,
      reason: "Focus a terminal first",
      run: () => {
        if (keyboardTerminal) terminalUi.viewOf(keyboardTerminal)?.selectAll();
      },
    },
    {
      id: "terminal.rename",
      menu: "Terminal",
      label: "Rename Terminal…",
      disabled: !frontTerminal,
      reason: "No terminal is open",
      run: () => {
        const id = frontTerminal;
        if (!id) return;
        setDialog({
          title: "Rename terminal",
          input: terminalUi.service.get(id)?.title ?? "",
          submit: (value) => {
            if (!value.trim()) throw new Error("Enter a name.");
            terminalUi.rename(id, value);
          },
        });
      },
    },
    {
      id: "terminal.restart",
      menu: "Terminal",
      label: "Restart Terminal",
      disabled: !frontTerminal,
      reason: "No terminal is open",
      run: () => {
        if (frontTerminal) terminalUi.restart(frontTerminal);
      },
    },
    {
      // Ends the shell the way closing its window would, and forgets the terminal.
      id: "terminal.close",
      menu: "Terminal",
      label: "Close Terminal",
      disabled: !frontTerminal,
      reason: "No terminal is open",
      run: () => {
        if (frontTerminal) terminalUi.close(frontTerminal);
      },
    },
    {
      // Ends the shell and everything it started, now.
      id: "terminal.kill",
      menu: "Terminal",
      label: "Kill Terminal",
      disabled: !frontTerminal,
      reason: "No terminal is open",
      run: () => {
        if (frontTerminal) terminalUi.kill(frontTerminal);
      },
    },
    {
      id: "help.shortcuts",
      menu: "Help",
      label: "Keyboard Shortcuts",
      run: () =>
        setDialog({
          title: "Keyboard shortcuts",
          message: commands
            .filter((command) => command.shortcut)
            .map((command) => command.label + " — " + shortcutLabel(command.shortcut!))
            .join("\n"),
        }),
    },
    {
      // Unresolved recovery items are kept until the user says they have dealt with them.
      id: "help.dismissRecovery",
      menu: "Help",
      label: "Dismiss Recovery Items",
      disabled: !desktop,
      reason: "Available in the desktop app",
      run: () =>
        run(async () => {
          const { unresolved } = asRecoveryReport(await native("recovery_report"));
          await native("recovery_dismiss", { ids: unresolved.map((item) => item.id) });
          createOutputChannel("Recovery").appendLine(
            unresolved.length
              ? `Dismissed ${unresolved.length} recovery item${unresolved.length === 1 ? "" : "s"}.`
              : "There were no recovery items to dismiss.",
            "info",
          );
        }),
    },
    {
      // The welcome page holds the recent folders, so there has to be a way back to it once
      // its tab has been closed.
      id: "help.welcome",
      menu: "Help",
      label: "Welcome",
      run: () => void handleOpenFile("welcome"),
    },
    {
      // REL-9.3: the notices the installer carries, shown in the product.
      //
      // A licence that requires its text be distributed is not satisfied by a file nobody can
      // open, so the file is bundled *and* reachable -- from the Help menu, from the command
      // palette, and from About, which is where people look for it.
      //
      // Read on demand rather than at start-up: it is some 650 KB of text that almost nobody opens
      // in a session, and holding it in memory for the whole session to save one read would be the
      // wrong trade.
      id: "help.licences",
      menu: "Help",
      label: "Third-Party Licences",
      disabled: !desktop,
      reason: "Available in the desktop app",
      run: showLicences,
    },
    {
      id: "help.about",
      menu: "Help",
      label: "About Yavin",
      run: () =>
        setDialog({
          title: "About Yavin IDE",
          message: `Yavin IDE ${APP_VERSION}\nReact + TypeScript + Vite + Tauri\n\nBrowser preview keeps edits only in memory; open the desktop application to save files.`,
          // Not a confirmation: About has nothing to confirm, so its one action is the one thing
          // somebody opens About looking for besides the version.
          confirmLabel: "Third-Party Licences",
          submit: showLicences,
        }),
    },
  ];
  // One command registry (IDE-08): Yavin's own commands, as the window states them now, and
  // extensions' (the registry's), run through the workspace's extension host. Shortcuts: Yavin's
  // first, then extensions' in order of their ids; conflicts are reported, never taken.
  commandRegistry.setCore(builtInCommands);
  commandRegistry.setExtensions(
    extensionSnapshot.commands,
    runExtensionCommand,
    (id) => extensionRegistry.get(id)?.manifest.displayName ?? id,
  );
  // WS20: the user's keybinding overrides, read (not owned) by the registry, so every command's
  // effective shortcut below already reflects a reassignment. Re-pushed each render; the store's
  // change subscription (above) re-renders, so a live reassignment recomposes the one command list.
  commandRegistry.setKeybindings(keybindings);
  const commands: AppCommand[] = commandRegistry.list();
  const extensionConflicts = commandRegistry.conflicts();

  /**
   * The keyboard hints the welcome page shows, taken from the commands themselves so the
   * page cannot end up teaching a shortcut that has since changed.
   */
  const welcomeHints = ["file.folder", "file.new", "view.commands", "go.file"]
    .map((id) => commands.find((command) => command.id === id))
    .filter((command): command is AppCommand => !!command)
    .map((command) => ({
      label: command.label.replace(/[.…]+$/, ""),
      shortcut: command.shortcut ? shortcutLabel(command.shortcut) : undefined,
    }));

  /**
   * The keyboard handler reads the commands, the open dialog and the palette through a ref.
   *
   * All three change identity on most renders, so an effect that closed over them had to be
   * listed without a dependency array -- which removed and re-added a window listener on
   * every single render of the application, several times a second while Git polls.
   */
  // `modal`: anything in front of the window that must be answered first. A shortcut is not
  // run against the window behind it -- Ctrl+W under the trust prompt closed a tab (ED-9).
  const modal = dialog !== null || isCommandPaletteOpen || trustDialog !== null;
  const keyContext = useRef({ commands, modal, run });
  keyContext.current = { commands, modal, run };
  useEffect(() => {
    const handler = (event: KeyboardEvent) => {
      const { commands, modal, run } = keyContext.current;
      if (event.defaultPrevented || event.isComposing || event.repeat || modal) return;
      const command = commands.find(
        (item) =>
          item.shortcut && item.scope !== "terminal" && matchesShortcut(event, item.shortcut),
      );
      if (!command) return;
      const target = event.target;
      // Monaco's input is neither a textarea nor contentEditable (it uses EditContext), but it
      // is a text control: its own clipboard handling copies a whole line when nothing is
      // selected, which the menu's commands do not.
      const inEditor = target instanceof Element && !!target.closest("[data-editor=monaco]");
      const textControl =
        inEditor ||
        target instanceof HTMLInputElement ||
        target instanceof HTMLTextAreaElement ||
        (target instanceof HTMLElement && target.isContentEditable);
      const nativeTextCommand = [
        "edit.cut",
        "edit.copy",
        "edit.paste",
        "edit.undo",
        "edit.redo",
        "selection.all",
      ].includes(command.id);
      if (textControl && nativeTextCommand) return;
      // Editing keys belong to whatever has the keyboard. Outside the editor they never reach
      // into it: Ctrl+A in the Explorer does not select the editor's text, nor Ctrl+Z undo it.
      // (The menus still run these commands on the editor.)
      const editorCommand = nativeTextCommand || EDITOR_KEY_COMMANDS.includes(command.id);
      if (editorCommand && !inEditor) {
        // Without this, Ctrl+A would select the whole window's text.
        if (command.id === "selection.all" && !textControl) event.preventDefault();
        return;
      }
      event.preventDefault();
      if (!command.disabled)
        void run(async () => {
          await command.run();
        });
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, []);

  return (
    <ErrorBoundary>
      <div className="flex h-screen w-screen flex-col overflow-hidden bg-[#000000] text-zinc-100 font-sans antialiased">
        {!isTauri() && (
          <div role="status" className="bg-zinc-900 px-4 py-2 text-xs">
            Browser preview. Open the desktop app to work with local files.
          </div>
        )}
        {extensionNote && (
          <div
            role="status"
            aria-label="Extension message"
            className={`px-4 py-2 text-sm ${
              extensionNote.level === "error"
                ? "bg-red-950"
                : extensionNote.level === "warning"
                  ? "bg-amber-950"
                  : "bg-[#10213a]"
            }`}
          >
            {extensionNote.text}
            <button className="ml-4 underline" onClick={() => setExtensionNote(null)}>
              Dismiss
            </button>
          </div>
        )}
        {error && (
          <div role="alert" className="bg-red-950 px-4 py-2 text-sm">
            {error}
            <button className="ml-4 underline" onClick={() => setError(null)}>
              Dismiss
            </button>
          </div>
        )}
        {/* Top TitleBar */}
        <TitleBar
          onToggleSidebar={() => setIsSidebarOpen((prev) => !prev)}
          onToggleTerminal={() => showTerminal((prev) => !prev)}
          onToggleAI={() => setIsAIOpen((prev) => !prev)}
          onOpenCommandPalette={() => openPalette("files")}
          isAIOpen={isAIOpen}
          showAI={showAI}
          commands={commands}
          onError={reportError}
        />

        {/* Main Workspace Area */}
        <div className="flex flex-1 min-h-0 w-full overflow-hidden">
          {/* Leftmost Activity Bar */}
          <ActivityBar
            activeTab={activeActivityTab}
            showLocalHistory={showLocalHistory}
            extensionTabs={extensionSnapshot.viewContainers.map((container) => ({
              id: `ext:${container.id}`,
              title: container.title,
            }))}
            gitBadge={totalGitChanges > 0 ? String(totalGitChanges) : ""}
            extensionsBadge={(() => {
              // EXT-22: an update the shown registry refuses is not one to install.
              const trust =
                marketplaceSnapshot.providerId !== "openvsx" ? registryTrust.latest() : null;
              const updates = Object.keys(marketplaceSnapshot.updates).filter(
                (id) => !registryRefusal(trust, !!extensionRegistry.get(id)?.manifest.main),
              ).length;
              return updates ? String(updates) : "";
            })()}
            onSelectTab={(tabId) => {
              if (activeActivityTab === tabId && isSidebarOpen) {
                setIsSidebarOpen(false);
              } else {
                setActiveActivityTab(tabId);
                setIsSidebarOpen(true);
              }
            }}
            onOpenSettings={() => setSettingsOpen(true)}
          />

          {/* Dynamic File Tree Explorer */}
          <SearchPanel
            key={`search:${workspacePath}`}
            workspace={workspacePath}
            buffers={readBuffers}
            visible={isSidebarOpen && activeActivityTab === "search"}
            focusRequest={searchFocus}
            replaceRequest={replaceRequest}
            onOpen={(hit) => {
              setPendingHit(hit);
              // Not opened (the failure is reported once): nothing is left waiting to jump.
              void handleOpenFile(hit.path).then(() => {
                if (!documents.get(hit.path))
                  setPendingHit((pending) => (pending === hit ? null : pending));
              });
            }}
            modified={(path) => documents.get(path)?.dirty ?? true}
            read={(path) => {
              const doc = documents.get(path);
              return doc ? Promise.resolve(doc.text) : native("read_file_content", { path });
            }}
            apply={applyReplacements}
            onDialog={setDialog}
          />
          <SourceControlPanel
            key={`git:${workspacePath}`}
            workspace={workspacePath}
            hasUnsavedEdits={hasUnsavedEdits}
            visible={isSidebarOpen && activeActivityTab === "git"}
            dirty={hasUnsavedChanges}
            onDiff={setDiff}
            onResolveConflict={openConflictEditor}
            onChanged={reconcileWorkspace}
            apply={(changes) => applyReplacements(changes, true)}
            onEntries={(entries) => {
              // Kept when it says the same thing: the explorer takes these as a prop, and a
              // rebuilt-but-identical map re-rendered the whole tree for nothing.
              const next = buildDecorations(entries, workspacePath);
              setDecorations((previous) => (sameDecorations(previous, next) ? previous : next));
            }}
            activeDiffPath={diff?.path}
            onShowOutput={() => {
              // The Output view in the bottom panel, with Git selected -- where VS Code
              // shows it, rather than a second, Git-only view of the same log.
              showTerminal(true);
              showPanelView("output", "git");
            }}
            onDialog={setDialog}
            onOpenFile={(path) => void handleOpenFile(path)}
            onReveal={handleReveal}
          />
          {/* LG-08: Local History, from the workspace's Local Git service. */}
          {/* IDE-04: the workspace's tasks and their executions. */}
          <RunPanel
            key={`run:${workspacePath}`}
            service={tasks}
            visible={isSidebarOpen && activeActivityTab === "run"}
            hasWorkspace={!!taskSnapshot.workspace}
            onRun={runTask}
            onRerun={(id) => void tasks.restart(id).catch(reportTaskError)}
            onRunGroup={runGroup}
            onStop={(id) => tasks.cancel(id)}
            onShowTerminal={showTaskTerminal}
            onConfigure={configureTasks}
          />
          {/* IDE-07: the extensions, their state here, and the views they contribute. */}
          <ExtensionsPanel
            key={`extensions:${workspacePath}`}
            registry={extensionRegistry}
            manager={extensionHost}
            marketplace={marketplace}
            installer={extensionInstaller}
            visible={isSidebarOpen && activeActivityTab === "extensions"}
            trusted={trust.trusted}
            showRecommendations={showRecommendations}
            conflicts={extensionConflicts}
            command={extensionsCommand}
            onRunCommand={runExtensionCommand}
            onOpenDetails={openExtensionPage}
            onUninstall={confirmUninstall}
            onChooseMarketplace={(source) => settings.set(MARKETPLACE_SOURCE, "user", source)}
          />
          {/* IDE-08: extensions' own Activity Bar containers. */}
          {extensionSnapshot.viewContainers.map((container) => (
            <ExtensionContainerPanel
              key={`${container.id}:${workspacePath}`}
              registry={extensionRegistry}
              manager={extensionHost}
              containerId={container.id}
              visible={isSidebarOpen && activeActivityTab === `ext:${container.id}`}
              onRunCommand={runExtensionCommand}
            />
          ))}
          {/* IDE-05: the workspace's debug session and breakpoints. */}
          <DebugPanel
            key={`debug:${workspacePath}`}
            service={debug}
            breakpoints={workspaceBreakpoints}
            visible={isSidebarOpen && activeActivityTab === "debug"}
            hasWorkspace={!!debugSnapshot.workspace}
            onStart={startDebugging}
            onCommand={debugCommand}
            onConfigure={configureDebugging}
            onOpenBreakpoint={(path, line) =>
              openLocation(path, {
                startLineNumber: line,
                startColumn: 1,
                endLineNumber: line,
                endColumn: 1,
              })
            }
            onError={reportDebugError}
          />
          <LocalHistoryPanel
            key={`history:${workspacePath}`}
            service={workspace.services.localGit}
            visible={showLocalHistory && isSidebarOpen && activeActivityTab === "history"}
            onDiff={setDiff}
            onChanged={reconcileWorkspace}
          />
          <Sidebar
            key={`explorer:${workspacePath}`}
            extensionMenuItems={explorerExtensionItems}
            // The Explorer is the fallback for any view nothing else owns (ED-12.3), which is
            // why this asks whether a panel claims the tab rather than listing the tabs it is
            // not. `asLayout` validates the *shape* of a restored `sidebarView`, so a
            // well-formed name for a view that no longer exists -- an uninstalled extension's
            // container -- passes validation and arrives here. That tolerance is deliberate (the
            // extension may come back), so the falling back belongs here, not in the validator.
            visible={isSidebarOpen && !claimedView(activeActivityTab)}
            workspacePath={workspacePath}
            // Only once the window has taken the folder: the provider's tree arrives through a
            // synchronous store update, a render before the workspace path does, and an
            // explorer shown it then -- keyed to no folder -- reported its own fresh state over
            // the session's before the real one mounted.
            roots={workspacePath ? explorerRoots : NO_ROOTS}
            decorations={decorations}
            provider={explorer}
            store={explorerStore}
            onLoadDirectory={loadDirectory}
            onOpenFile={handleOpenFile}
            activeFile={activeTab?.path || ""}
            onRefresh={() => run(refreshTree)}
            onCreateFile={handleCreateFile}
            onCreateFolder={handleCreateFolder}
            onRename={handleRename}
            onDelete={handleDelete}
            onDuplicate={handleDuplicate}
            onCopyFile={handleCopyPath}
            onMoveFile={handleMovePath}
            onReveal={handleReveal}
            onOpenFolderDialog={handleOpenFolderDialog}
            onOpenTerminal={(target) => {
              const cwd = terminalCwdFor(target);
              if (cwd) openTerminalIn(cwd);
              else reportError(`${target.path} cannot be opened in a terminal.`);
            }}
            initialScroll={explorerRef.current.scroll}
            onExplorerState={rememberExplorer}
            outline={
              <OutlineSection store={outline} cursor={cursorStatus} onReveal={revealSymbol} />
            }
          />

          {/* Center: Editor + Bottom Terminal Panel */}
          <div className="flex flex-1 flex-col min-w-0 bg-[#000000]">
            {keybindingsOpen ? (
              <KeyboardShortcutsView
                registry={commandRegistry}
                keybindings={keybindings}
                onClose={() => setKeybindingsOpen(false)}
              />
            ) : extensionPage && !settingsOpen ? (
              <ExtensionDetails
                key={extensionPage}
                id={extensionPage}
                registry={extensionRegistry}
                manager={extensionHost}
                marketplace={marketplace}
                installer={extensionInstaller}
                trusted={trust.trusted}
                onClose={() => setExtensionPage(null)}
                onUninstall={confirmUninstall}
                declarative={declarativeContributions}
                settingsRegistry={settings}
                workspace={settingsWorkspace}
              />
            ) : settingsOpen ? (
              <SettingsView
                registry={settings}
                workspace={settingsWorkspace}
                workspaceName={workspacePath.split(/[\\/]/).filter(Boolean).pop()}
                terminal={{
                  settings: terminalSettings,
                  profiles: terminalProfiles.forWorkspace(workspace.id),
                }}
                initialQuery={settingsQuery}
                onClose={() => {
                  setSettingsOpen(false);
                  setSettingsQuery("");
                }}
              />
            ) : conflictSession ? (
              <ConflictEditor
                key={conflictSession.getState().path}
                session={conflictSession}
                onClose={() => {
                  conflictSession.dispose();
                  setConflictSession(null);
                  bumpGitRevision();
                }}
                onOpenInEditor={() => {
                  const path = conflictSession.getState().path;
                  conflictSession.dispose();
                  setConflictSession(null);
                  void handleOpenFile(path);
                }}
              />
            ) : diff ? (
              <DiffEditor
                key={diff.path + diff.title + diff.text}
                document={diff}
                onClose={() => setDiff(null)}
                onOpen={() => void handleOpenFile(diff.path)}
                onStageHunk={
                  diff.repoId && diff.kind === "unstaged"
                    ? (i) => void handleHunkAction("stage", i)
                    : undefined
                }
                onUnstageHunk={
                  diff.repoId && diff.kind === "staged"
                    ? (i) => void handleHunkAction("unstage", i)
                    : undefined
                }
                onDiscardHunk={
                  diff.repoId && diff.kind === "unstaged"
                    ? (i) => void handleHunkAction("discard", i)
                    : undefined
                }
                onDialog={setDialog}
              />
            ) : (
              <EditorArea
                webviews={{ store: extensionWebviews, panels: webviewPanels, light: editorLight }}
                tabs={tabs}
                activeTabId={activeTabId}
                onSelectTab={(path) => handleOpenFile(path)}
                onCloseTab={handleCloseTab}
                onNewFile={newFile}
                onOpenCommandPalette={() => openPalette("commands")}
                onOpenFolderDialog={handleOpenFolderDialog}
                documents={documents}
                views={views}
                cursorStatus={cursorStatus}
                readOnly={editorReadOnly}
                minimap={minimap}
                onMinimapChange={changeMinimap}
                markdownMode={markdownMode}
                onMarkdownMode={showMarkdown}
                onOpenLink={openMarkdownLink}
                loadImage={loadImage}
                onOpenCode={openCode}
                previewRef={previewRef}
                languageFeatures={languageFeatures}
                symbolCrumbs={
                  <SymbolCrumbs
                    store={outline}
                    cursor={cursorStatus}
                    activeKey={activeKey}
                    onReveal={revealSymbol}
                  />
                }
                tabMenu={tabMenu}
                onMenuError={reportError}
                notice={notice}
                onSaveFile={handleSaveFile}
                recentFiles={recentFiles}
                workspacePath={workspacePath || null}
                recentFolders={session.folders}
                hints={welcomeHints}
                onOpenRecentFolder={handleOpenRecentFolder}
                onForgetRecentFolder={handleForgetRecentFolder}
                onCloneRepository={() =>
                  cloneRepository(setDialog, (root) => {
                    // From the welcome page there is no folder open, so the point of
                    // cloning is to work in what was cloned.
                    if (!workspacePath) void handleOpenRecentFolder(root);
                  })
                }
                details={documentDetails}
                editorRef={editorRef}
                onEditorState={setEditorState}
                wordWrap={wordWrap}
                zoom={zoom}
                editorSettings={editorView.settings}
                debug={editorDebug}
                extensions={editorExtensions}
                blame={editorBlame}
              />
            )}

            {wasTerminalOpened && (
              <Suspense fallback={null}>
                <TerminalPanel
                  // One panel per workspace: leaving a folder detaches its views (its shells
                  // keep running in its TerminalService, TERMINAL-03); coming back attaches again.
                  key={workspace.id}
                  hidden={!isTerminalOpen}
                  onClose={() => setIsTerminalOpen(false)}
                  isMaximized={isTerminalMaximized}
                  onToggleMaximize={() => setIsTerminalMaximized((prev) => !prev)}
                  request={panelRequest}
                  trusted={trust.trusted}
                  onManageTrust={() => setTrustDialog("manage")}
                  onDialog={setDialog}
                  activeFile={activeTab?.path}
                  ide={terminalIde}
                  debugService={debug}
                  workspaceFolder={workspace.folders[0] ?? null}
                  extensionViews={extensionSnapshot.views
                    .filter((view) => view.location === "panel")
                    .map((view) => ({
                      id: view.id,
                      label: view.name,
                      content: (
                        <ExtensionViewSection
                          view={view}
                          manager={extensionHost}
                          visible
                          actionTitle={(command) =>
                            extensionSnapshot.commands.find((one) => one.command === command)
                              ?.title ?? command
                          }
                          onRunCommand={runExtensionCommand}
                        />
                      ),
                    }))}
                  onOpenProblem={(file, line, column) =>
                    // The editor's own navigation: it waits for the file to be in front, then
                    // selects the exact line and column (the editor clamps a stale location).
                    openLocation(file, {
                      startLineNumber: line,
                      startColumn: column,
                      endLineNumber: line,
                      endColumn: column,
                    })
                  }
                  // WS13: Quick Fix from Problems — navigate to the diagnostic, then open the
                  // editor's own code-action menu (the WS12 request/resolve/apply pipeline). This
                  // reuses runCodeAction entirely; App requests and applies nothing itself.
                  canQuickFix={codeActionCapable}
                  onQuickFixProblem={(file, line, column) =>
                    openLocation(
                      file,
                      {
                        startLineNumber: line,
                        startColumn: column,
                        endLineNumber: line,
                        endColumn: column,
                      },
                      { quickFix: true },
                    )
                  }
                />
              </Suspense>
            )}
          </div>

          {/* Right AI Drawer */}
          {showAI && isAIOpen && <AIAssistantPanel onClose={() => setIsAIOpen(false)} />}

          {/* WS14/WS15: the shared hierarchy drawer (call or type) — the editor stays visible so
              navigating a node updates it. onNavigate converts the LSP (0-based) item location to
              the editor's. The kind picks the labels; the tree, drawer and navigation are shared. */}
          {hierarchy && (
            <div className="w-[320px] shrink-0 border-l border-[#141414]">
              <HierarchyView
                session={hierarchy.session}
                kindLabel={hierarchy.kind === "type" ? "Type hierarchy" : "Call hierarchy"}
                directionLabels={
                  hierarchy.kind === "type"
                    ? { supertypes: "Supertypes", subtypes: "Subtypes" }
                    : { incoming: "Callers", outgoing: "Callees" }
                }
                onClose={() => {
                  hierarchy.session.dispose();
                  setHierarchy(null);
                }}
                onNavigate={(item: HierarchyItem) => {
                  // Parsed as every other server URI is, so a UNC path keeps its host (ED-12).
                  const path = lspPath(item.uri);
                  if (!path) return;
                  openLocation(path, {
                    startLineNumber: item.selectionRange.start.line + 1,
                    startColumn: item.selectionRange.start.character + 1,
                    endLineNumber: item.selectionRange.end.line + 1,
                    endColumn: item.selectionRange.end.character + 1,
                  });
                }}
              />
            </div>
          )}
        </div>

        {/* Status Bar */}
        <StatusBar
          activeFile={activeTab?.path || ""}
          details={documentDetails}
          onToggleTerminal={() => showTerminal((prev) => !prev)}
          restricted={!trust.trusted}
          onManageTrust={() => setTrustDialog("manage")}
          cursorStatus={cursorStatus}
          languageStatus={languageStatus}
          extensionItems={extensionStatusItems}
          extensionCrash={extensionCrash}
          busy={busy}
          onGoToLine={() => {
            const goToLine = commands.find((command) => command.id === "go.line");
            if (goToLine && !goToLine.disabled) void run(async () => goToLine.run());
          }}
          onShowProblems={() => {
            showTerminal(true);
            showPanelView("problems");
          }}
        />

        {trustDialog && (
          <WorkspaceTrustDialog
            trust={trust}
            mode={trustDialog}
            onDecided={setTrust}
            onClose={() => setTrustDialog(null)}
          />
        )}
        {/* EXT-29: an extension's picker or input box, one at a time. */}
        <ExtensionPrompt prompts={extensionPrompts} />
        {dialog && (
          <AppDialog
            key={dialogKey(dialog)}
            request={dialog}
            onClose={() => dialogs.close(dialog)}
          />
        )}
        {/* Command Palette */}
        <CommandPalette
          commands={commands}
          mode={paletteMode}
          onError={reportError}
          files={quickOpen?.files ?? []}
          filesNote={
            quickOpen?.note ?? (desktop ? "" : "Open the desktop application to search files.")
          }
          isOpen={isCommandPaletteOpen}
          onClose={() => setIsCommandPaletteOpen(false)}
          onSelectFile={handleOpenFile}
          symbols={paletteSymbols}
        />
      </div>
    </ErrorBoundary>
  );
}
