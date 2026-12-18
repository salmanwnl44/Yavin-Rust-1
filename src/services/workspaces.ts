import { useSyncExternalStore } from "react";
import { setContributedLanguages } from "./language.ts";
import { Channel, isTauri } from "@tauri-apps/api/core";
import { GitRegistry } from "./git/registry.ts";
import { native, onLocalGitProgress } from "./native.ts";
import { clearProblems, publishProblems } from "./panel/problems.ts";
import { createCheckerService, type CheckerService } from "./panel/checkers.ts";
import { createLocalGitService } from "./localgit/service.ts";
import type { LocalGitService } from "./localgit/service.ts";
import { EMPTY_WORKSPACE, createWorkspaceManager } from "./workspaceManager.ts";
import { createTerminalServices } from "./terminalService.ts";
import type { TerminalService } from "./terminalService.ts";
import { createTerminalUi } from "./terminalUi.ts";
import type { TerminalUi } from "./terminalUi.ts";
import { createProfileRegistry } from "./terminalProfiles.ts";
import { createTerminalSettings } from "./terminalSettings.ts";
import { createSettingsRegistry } from "./settings/settings.ts";
import { PREVIEW_SETTING_LIST } from "./previewFeatures.ts";
import { AUTO_SAVE_SETTING_LIST } from "./autosave.ts";
import { createKeybindingsStore } from "./settings/keybindings.ts";
import { commandRegistry } from "./commandRegistry.ts";
import { ICON_THEME_SETTING, iconThemes } from "./extensions/iconThemes.ts";
import { createWebviewStore } from "./extensions/webviews.ts";
import { EDITOR_SETTING_LIST } from "../editor/editorSettings.ts";
import { TASK_DEFINITIONS, type ResolvedTask } from "./tasks/model.ts";
import { createTaskService, type TaskService } from "./tasks/service.ts";
import { createTaskDiscovery, type TaskDiscovery } from "./tasks/taskDiscovery.ts";
import { onResourceChanges, refreshWhenWritten } from "./native.ts";
import { readTrust } from "./trust.ts";
import { createBreakpointRegistry } from "./debug/breakpoints.ts";
import { DEBUG_SETTING_LIST } from "./debug/config.ts";
import { createNativeAdapterTransport } from "./debug/nativeTransport.ts";
import { createDebugService, type DebugService } from "./debug/service.ts";
import { createExtensionRegistry } from "./extensions/registry.ts";
import { createDeclarativeContributions } from "./extensions/declarative.ts";
import { createExtensionStorage, nativeStateBackend } from "./extensions/storage.ts";
import { createExtensionHostManager, type ExtensionHostManager } from "./extensions/manager.ts";
import { createNativeHostTransport } from "./extensions/transport.ts";
import { attachInventoryFeed } from "./extensions/inventoryFeed.ts";
import { HOST_RESOURCE_SETTING_LIST, hostResources } from "./extensions/hostResources.ts";
import { profileStore } from "./extensions/profiles.ts";
import { nativeDiagnostics } from "./extensions/diagnostics.ts";
import { installedRoot, rediscoverExtensions, refreshGrants } from "./extensions/discovery.ts";
import {
  createExtensionInstaller,
  type PermissionRequest,
} from "./extensions/marketplace/installer.ts";
import { createMarketplaceService } from "./extensions/marketplace/service.ts";
import {
  configuredProvider,
  MARKETPLACE_PROVIDER_SETTINGS,
  MARKETPLACE_SETTING_LIST,
} from "./extensions/marketplace/setup.ts";
import {
  createDecorationStore,
  createStatusBarStore,
  createWindowProxy,
  createProviderRegistry,
  type ExtensionWindow,
} from "./extensions/window.ts";
import type { WorkspaceContext, WorkspaceId } from "./workspaceManager.ts";

/**
 * The window's workspaces (see `workspaceManager.ts`): the one application-level owner of
 * which workspace is open, and of the services that belong to it.
 *
 * Owned by the workspace, and ended by its disposal (not by any view unmounting): its Git
 * registry (repositories, their `.git` watchers and polling, which one is selected, the list
 * remembered for it), the checker it is running and its Problems. Its terminals are the
 * exception: they belong to the workspace but outlive a switch (`terminals` below). The
 * window's own per-workspace UI state -- documents, editor views, tabs, the Explorer -- is
 * reset by the window on the same switch (`App.tsx`, `enterWorkspace`); language servers
 * follow the Explorer's roots.
 */

export interface WorkspaceServices {
  git: GitRegistry;
  /** The workspace's Local Git (its own history store, never real Git); none without a folder. */
  localGit: LocalGitService | null;
  /**
   * The workspace's terminals (TERMINAL-03). Not disposed with the context: leaving the
   * workspace detaches their views and the shells go on, and opening it again finds them. They
   * end when the window does, or when they are closed.
   */
  terminals: TerminalService;
  /**
   * How the workspace's terminals are shown, and the commands on them (TERMINAL-04): panes,
   * split, focus, zoom, find, bells. View state only -- the sessions are `terminals`' -- and
   * kept with it, so a workspace's terminals come back laid out as they were left.
   */
  terminalUi: TerminalUi;
  /**
   * The workspace's checkers (IDE-01): which apply, the run in progress, its outcome. Disposed
   * with the workspace: a run still going is stopped and its answer never published.
   */
  checkers: CheckerService;
  /**
   * The workspace's tasks (IDE-04): which there are and what each execution is doing. Tasks
   * run in the workspace's terminals; disposing the workspace stops what they are running.
   */
  tasks: TaskService;
  /** Keeps the workspace's discovered tasks live (WS7 Part 3); disposed with the workspace. */
  taskDiscovery: TaskDiscovery | null;
  /**
   * The workspace's debugger (IDE-05): its debug session, over a debug adapter the native side
   * runs. Disposing the workspace ends the session, the adapter and the program it debugs.
   */
  debug: DebugService;
  /**
   * The workspace's extension host manager (IDE-08): the host process generation running its
   * extensions. Disposing the workspace ends it; nothing of it reaches the next workspace.
   */
  extensions: ExtensionHostManager;
}

/**
 * Every workspace's terminals, for the life of the window: one service per WorkspaceId, each
 * subscription on its own channel.
 */
export const terminalServices = createTerminalServices({
  open: (args) => native("terminal_open", args as Parameters<typeof native<"terminal_open">>[1]),
  subscribe: (args) =>
    native("terminal_subscribe", args as Parameters<typeof native<"terminal_subscribe">>[1]),
  unsubscribe: (request) => native("terminal_unsubscribe", { request }),
  ack: (request) => native("terminal_ack", { request }),
  write: (request) => native("terminal_write", { request }),
  resize: (request) => native("terminal_resize", { request }),
  close: (request) => native("terminal_close", { request }),
  kill: (request) => native("terminal_kill", { request }),
  closeAll: () => native("terminal_close_all"),
  channel: (receive) => new Channel<unknown>(receive),
});

/** Where a workspace's Git repositories are remembered. */
export const gitStorageKey = (id: WorkspaceId) => `yavin.git.repos:${id}`;
/** Where they were remembered for every folder at once, before workspaces had their own. */
const LEGACY_GIT_KEY = "yavin.git.repos";

/**
 * The window's settings (IDE-03): user and per-workspace preferences, each defined by the
 * subsystem it belongs to and applied there -- the editor's, autosave's (ED-1.1) and the rest;
 * the terminal keeps its own (`terminalSettings`, below).
 */
export const settings = createSettingsRegistry([
  ...EDITOR_SETTING_LIST,
  TASK_DEFINITIONS,
  ...DEBUG_SETTING_LIST,
  ...MARKETPLACE_SETTING_LIST,
  ...HOST_RESOURCE_SETTING_LIST,
  ICON_THEME_SETTING,
  ...PREVIEW_SETTING_LIST,
  ...AUTO_SAVE_SETTING_LIST,
]);

/**
 * The window's user keybinding overrides (IDE-03 / WS20): the shortcuts the user has reassigned,
 * kept across restarts. It owns no commands -- the command registry reads it so each command's
 * effective shortcut already reflects the user's choice (`commandRegistry.setKeybindings`), and
 * the keyboard handler, menus and palette need no change. User scope, like `editor.zoom`.
 */
export const keybindings = createKeybindingsStore();
commandRegistry.setKeybindings(keybindings);
keybindings.subscribe(() => commandRegistry.setKeybindings(keybindings));

/**
 * The window's breakpoints (IDE-05), one set per workspace by resource identity: kept while the
 * window lives, so switching file or workspace and back keeps them.
 */
export const breakpoints = createBreakpointRegistry();

/**
 * The window's extensions (IDE-07): which are known and enabled, and what they contribute
 * (`extensions/registry.ts`). Their settings go to `settings` above, which stays their owner.
 */
export const extensionRegistry = createExtensionRegistry({
  settings,
  // The desktop app keeps enabled state in the native extension inventory (EXT-02).
  // Awaited, not forgotten (FEXT-3.1): the registry shows the state asked for at once, holds the
  // extension back until this settles, and puts it back -- with the reason on the entry, which
  // the Extensions view shows -- if it is refused.
  persistEnabled: isTauri()
    ? (id, enabled, force) => native("extensions_set_enabled", { id, enabled, force })
    : undefined,
  // Grants are decided and kept natively (EXT-07): what is shown is what it then holds.
  persistGrants: isTauri()
    ? async (id, version, capabilities) => {
        const state = await native("extensions_set_grants", { id, version, capabilities });
        return { granted: state.granted, previous: state.previous };
      }
    : undefined,
});
/**
 * Extensions' own state, per extension and scope (`extensions/storage.ts`).
 *
 * Native in Yavin, so every window of the same user shares one locked record and a change is
 * merged rather than written over (FEXT-7.1); `localStorage` in a browser, where the dev server
 * and the tests run and there is only one window.
 */
export const extensionStorage = createExtensionStorage(
  undefined,
  (id, message) => console.warn(`${id}: ${message}`),
  isTauri() ? nativeStateBackend(native) : null,
);
/**
 * The extension marketplace (IDE-09): the window's one service for it, on the provider Settings
 * choose, and the installer that puts its packages into Yavin's extensions folder and the
 * registry. Neither runs extension code; the workspace's extension host does.
 */
export const marketplace = createMarketplaceService(configuredProvider(settings));
settings.subscribe(null, (change) => {
  if (MARKETPLACE_PROVIDER_SETTINGS.includes(change.id))
    marketplace.setProvider(configuredProvider(settings));
});
/**
 * Every live workspace's `reconcile` (FEXT-3.2).
 *
 * The installer is the window's, one of them, while hosts are per workspace -- and removing an
 * extension's files removes them for every host in the process, so every host is made to agree
 * with the registry before they go, not only the one in front.
 */
const extensionReconcilers = new Set<() => Promise<unknown>>();
/**
 * Every live manager's `refreshInventory` (FEXT-3.3), for the same reason as the set above: a
 * window can hold more than one workspace context, and an inventory another window wrote is news
 * to all of them, not only the one in front.
 */
const extensionInventoryRefreshers = new Set<() => Promise<unknown>>();
/** Keeps a host's `reconcile` where the installer can reach it, for as long as it lives. */
const registerReconcile = (manager: ExtensionHostManager): ExtensionHostManager => {
  extensionReconcilers.add(manager.reconcile);
  extensionInventoryRefreshers.add(manager.refreshInventory);
  return manager;
};

/**
 * What this window does when another window installs, removes, enables or disables an extension
 * (FEXT-3.3). One line of wiring; the module does the rest, so this file holds no event handling.
 *
 * Started here, at module scope, because the subscription's life is the window's: there is no
 * earlier moment to start it and nothing before the window closes that should end it. The stop is
 * exported rather than dropped so a test, or a future teardown, has it.
 *
 * Only under Tauri. There is no window to listen to in the browser build or under `node --test`,
 * and without this guard every one of them would report a subscription it could not make.
 */
export const stopWindowInventoryFeed: () => void = isTauri()
  ? attachInventoryFeed({
      refreshInventory: () =>
        Promise.allSettled([...extensionInventoryRefreshers].map((one) => one())),
    })
  : () => {};

/**
 * What this window does when another window grants or revokes a capability (WS-6.4).
 *
 * `grants` is the third of `SHARED_STORES`, watched natively and emitted like the other two, and
 * until now it reached nobody: `App.tsx` subscribes `session` and `trust`, and its comment said
 * nothing showed grants yet. Something does -- `ExtensionPermissions` shows exactly them -- so a
 * capability revoked in another window stayed on screen here until this window next had its own
 * reason to read the file.
 *
 * Here rather than beside those two, because the grants are held by the extension registry and
 * not by `App`: `refreshGrants` is the reader either way, and this is where the other
 * inventory-shaped refresh already lives.
 *
 * The window is not *acting* on what it shows -- the native side is the authority and checks on
 * every call -- so this is about a stale statement of what an extension may do, not a stale
 * permission. A statement about permissions is still worth keeping true.
 */
export const stopWindowGrantsFeed: () => void = isTauri()
  ? refreshWhenWritten(
      "grants",
      () => refreshGrants(extensionRegistry),
      () => {},
    )
  : () => {};
export const extensionInstaller = createExtensionInstaller({
  service: marketplace,
  registry: extensionRegistry,
  storage: extensionStorage,
  root: installedRoot,
  rediscover: () => rediscoverExtensions(extensionRegistry),
  // FEXT-3.2: the running instances are retired before their files go. One host failing to let
  // go does not stop the others being asked, nor the removal -- `reconcile` already leaves a
  // host it could not reach ended rather than half-alive.
  reconcile: () => Promise.allSettled([...extensionReconcilers].map((one) => one())),
  // What a package asks to be allowed is reviewed in the window (EXT-07); none can be asked
  // before the window offers it, so none is allowed then.
  consent: (request) => (askPermissions ? askPermissions(request) : Promise.resolve([])),
  refreshGrants: isTauri() ? () => refreshGrants(extensionRegistry) : undefined,
});
let askPermissions: ((request: PermissionRequest) => Promise<readonly string[] | null>) | null =
  null;
/** How the window asks the user to review a package's permissions (EXT-07; App sets it). */
export const setPermissionReview = (
  ask: ((request: PermissionRequest) => Promise<readonly string[] | null>) | null,
) => {
  askPermissions = ask;
};
/** Extensions' language providers and decorations, for the editor (IDE-08). */
export const extensionProviders = createProviderRegistry();
export const extensionDecorations = createDecorationStore();
/** Extensions' status bar items (EXT-25), for the status bar. */
export const extensionStatusBar = createStatusBarStore();
/**
 * Extensions' webview panels (EXT-31): pages served natively to isolated frames, as editor tabs
 * (`extensions/webviews.ts`). Only the desktop application serves them.
 */
export const extensionWebviews = createWebviewStore(
  {
    open: (request) =>
      isTauri()
        ? native("extensions_webview_open", request)
        : Promise.reject(new Error("Unavailable: webviews are shown by the desktop application.")),
    update: (request) => native("extensions_webview_update", request).then(() => undefined),
    close: (token) => native("extensions_webview_close", { token }).then(() => undefined),
  },
  (text) => console.warn(text),
);
/**
 * Enabled extensions' colour themes and snippets (EXT-04), read from their installed copy by
 * the native side; the editor applies them (`editor/declarativeMonaco.ts`).
 */
// Which files are written in a language an extension contributes (EXT-25), from the start.
const followContributedLanguages = () =>
  setContributedLanguages(extensionRegistry.getSnapshot().languages);
extensionRegistry.subscribe(followContributedLanguages);
followContributedLanguages();
const readExtensionResource = (id: string, path: string): Promise<string> =>
  isTauri()
    ? native("extensions_read_resource", { id, path })
    : Promise.reject(new Error("Open the desktop application to read extensions."));
export const declarativeContributions = createDeclarativeContributions({
  registry: extensionRegistry,
  read: readExtensionResource,
});
// File icon themes (EXT-30): enabled extensions' themes, the one the setting chooses.
iconThemes.follow(extensionRegistry, readExtensionResource);
iconThemes.select(settings.get(ICON_THEME_SETTING, null));
settings.subscribe(null, (change) => {
  if (change.id === ICON_THEME_SETTING.id)
    iconThemes.select(settings.get(ICON_THEME_SETTING, null));
});

/**
 * What extensions may do to the window (documents, the editor, workspace files), provided by
 * the window once it exists (`App.tsx`). The hosts reach it through `windowProxy` -- never the
 * window's own objects -- and before it is provided those requests are refused.
 */
let extensionWindow: ExtensionWindow | null = null;
export const provideExtensionWindow = (window: ExtensionWindow | null) => {
  extensionWindow = window;
};
const windowProxy: ExtensionWindow = createWindowProxy(() => extensionWindow);

/** What extensions say to the user (`window.show*Message`), for the window to show. */
export type ExtensionMessage = {
  level: "info" | "warning" | "error";
  extensionId: string;
  text: string;
};
const extensionMessageListeners = new Set<(message: ExtensionMessage) => void>();
export function onExtensionMessage(listener: (message: ExtensionMessage) => void): () => void {
  extensionMessageListeners.add(listener);
  return () => {
    extensionMessageListeners.delete(listener);
  };
}

/**
 * What the terminal keeps across restarts (TERMINAL-07): profiles, defaults, the integration
 * setting and the layout -- never sessions or their output. Written as it changes; a layout
 * still settling is written when the page goes.
 */
export const terminalSettings = createTerminalSettings();
if (typeof window !== "undefined")
  window.addEventListener("pagehide", () => terminalSettings.flush());

/**
 * Terminal profiles (TERMINAL-05): built-in profiles from discovery (asked for once, for the
 * window), user profiles, and each workspace's own, kept by `terminalSettings`.
 */
export const terminalProfiles = createProfileRegistry(
  () => native("terminal_shells"),
  terminalSettings,
);

const terminalUis = new Map<WorkspaceId, TerminalUi>();
/**
 * A workspace's terminal UI, for the life of the window like its TerminalService. Declared
 * before `workspaces`, which makes the first (empty) workspace as soon as it is created.
 */
function terminalUiFor(id: WorkspaceId): TerminalUi {
  let ui = terminalUis.get(id);
  if (!ui) {
    ui = createTerminalUi(terminalServices.forWorkspace(id), terminalProfiles.forWorkspace(id), {
      // Its own layout, else the one last used anywhere, else the defaults.
      layout: terminalSettings.workspace(id).layout ?? terminalSettings.user().layout,
      saveLayout(layout) {
        terminalSettings.updateWorkspace(id, { layout });
        terminalSettings.updateUser({ layout });
      },
      shellIntegration: () => terminalSettings.shellIntegration(id),
      killProcessTreeOnClose: () => terminalSettings.killProcessTreeOnClose(id),
    });
    terminalUis.set(id, ui);
  }
  return ui;
}

export const workspaces = createWorkspaceManager<WorkspaceServices>(
  {
    create(id, folders, lifecycle) {
      const git = new GitRegistry(
        id === EMPTY_WORKSPACE
          ? // No folder: repositories added by hand are kept for as long as the window is,
            // and remembered nowhere.
            { storageKey: null }
          : // The first folder opened after the upgrade adopts the old shared list, once.
            { storageKey: gitStorageKey(id), adoptFrom: LEGACY_GIT_KEY },
      );
      // The workspace's repositories: those remembered for it, and each of its folders' own.
      if (folders.length)
        void git
          .restore()
          .then(() => Promise.all(folders.map((folder) => git.open(folder, { silent: true }))));
      // Local Git opens the store of the workspace the native side has open (which these
      // folders must be); only in the app, where there is a native side.
      const localGit =
        folders.length && isTauri()
          ? createLocalGitService(
              folders,
              lifecycle,
              (command, args) =>
                (native as unknown as (c: string, a: unknown) => Promise<unknown>)(command, args),
              { onProgress: onLocalGitProgress },
            )
          : null;
      // Discovered tasks (WS7): npm/pnpm/yarn scripts, Cargo subcommands and Makefile targets read
      // from the folders' convention files (no execution). A user/workspace task of the same id
      // overrides a discovered one. The list is kept **live** (WS7 Part 3): a coordinator re-reads
      // it when a manifest/lockfile changes, through the existing filesystem watch.
      let discoveredTasks: readonly ResolvedTask[] = [];
      const tasks = createTaskService({
        workspace: folders.length ? id : null,
        folders,
        settings,
        terminals: terminalServices.forWorkspace(id),
        ui: terminalUiFor(id),
        profiles: terminalProfiles.forWorkspace(id),
        // Workspace Trust, asked of the native side before every execution.
        trusted: () => readTrust().then((trust) => trust.trusted),
        discovered: () => discoveredTasks,
        publish: publishProblems,
      });
      const taskDiscovery =
        folders.length && isTauri()
          ? createTaskDiscovery({
              folders,
              read: (path) =>
                native("read_file_content", { path }).then(
                  (content) => content,
                  () => null,
                ),
              // Lists a directory's immediate children so monorepo workspace globs (`packages/*`)
              // can be expanded; native listing is workspace-confined. Failure → null (no members).
              listDir: (path) =>
                native("list_workspace_files", { path, maxDepth: 1 }).then(
                  (node) =>
                    (node.children ?? []).map((child) => ({
                      name: child.name,
                      isDir: child.is_dir,
                    })),
                  () => null,
                ),
              subscribe: onResourceChanges,
              onTasks: (found) => {
                discoveredTasks = found;
                tasks.refresh();
              },
            })
          : null;
      return {
        git,
        localGit,
        terminals: terminalServices.forWorkspace(id),
        terminalUi: terminalUiFor(id),
        checkers: createCheckerService(
          {
            available: () => native("available_checkers"),
            run: (checker) => native("run_checker", { id: checker }),
            cancel: () => native("cancel_checker"),
          },
          publishProblems,
        ),
        tasks,
        taskDiscovery,
        extensions: registerReconcile(
          createExtensionHostManager({
            registry: extensionRegistry,
            settings,
            storage: extensionStorage,
            workspace: folders.length ? id : null,
            folder: folders[0] ?? null,
            workspaceGeneration: lifecycle.generation,
            // What only the window sees of an extension's failures, recorded natively (EXT-14).
            report: (code, id) => void nativeDiagnostics.note(code, id).catch(() => undefined),
            // The active extension profile's setting values (EXT-13).
            profileSettings: () => profileStore.settings(),
            // ... and their changes, which reach running extensions (EXT-18).
            onProfileSettings: (listener) => profileStore.subscribe(listener),
            // Each host starts with the user's resource settings (EXT-10).
            transport: createNativeHostTransport(() => hostResources(settings)),
            window: windowProxy,
            decorations: extensionDecorations,
            statusBar: extensionStatusBar,
            webviews: extensionWebviews,
            providers: extensionProviders,
            // EXT-29: extensions' diagnostics in the Problems view, under owners of their own.
            problems: { publish: publishProblems, clear: clearProblems },
            rediscover: () => rediscoverExtensions(extensionRegistry),
            // FEXT-3.3: and each copy's grants, signature and integrity, for when the inventory
            // this re-reads was written by another window. A grant revoked there is a decision
            // this window must show, and rediscovery alone does not carry it: `refreshGrants` is
            // what reads `permissions.granted` back out of the inventory.
            refreshGrants: isTauri() ? () => refreshGrants(extensionRegistry) : undefined,
            // Workspace Trust, asked before any extension code runs.
            trusted: () => readTrust().then((trust) => trust.trusted),
            notify: (level, extensionId, text) => {
              // Only the workspace in front speaks: a closed one's host is already inert.
              if (!lifecycle.isActive()) return;
              for (const listener of [...extensionMessageListeners])
                listener({ level, extensionId, text });
            },
          }),
        ),
        debug: createDebugService({
          workspace: folders.length ? id : null,
          folders,
          settings,
          breakpoints: folders.length ? breakpoints.forWorkspace(id) : null,
          transport: createNativeAdapterTransport(),
          // Workspace Trust, asked of the native side before every session.
          trusted: () => readTrust().then((trust) => trust.trusted),
          // A configuration's preLaunchTask runs as any task does (IDE-04), to its end.
          runTask: (taskId) =>
            tasks.run(taskId).then((run) => ({ state: run.state, error: run.error })),
        }),
      };
    },
    async dispose(services) {
      services.git.dispose();
      // Its Local Git handle is given back (the store closes, releasing its writer lock, when
      // no handle is left); anything still in flight is refused.
      await services.localGit?.close();
      // A checker still running in the folder left is stopped, and its answer never published.
      services.checkers.dispose();
      // Its live task rediscovery stops watching (no leaked filesystem subscription).
      services.taskDiscovery?.dispose();
      // What its tasks are running is ended: they ran for its folders.
      services.tasks.dispose();
      // Its debug session ends, and the adapter and the program it debugs with it.
      services.debug.dispose();
      // Its extensions are deactivated: their subscriptions disposed, nothing of them left.
      extensionReconcilers.delete(services.extensions.reconcile);
      await services.extensions.dispose();
      if (isTauri()) {
        // Its terminals are not ended: their views detach (the panel is remounted per
        // workspace) and the workspace's TerminalService keeps them for its return.
      }
      // What it reported is about its files, not the next workspace's.
      clearProblems();
    },
  },
  { log: (message) => console.warn(message) },
);

/** The workspace in the window, re-rendering when another one is opened. */
export function useWorkspace(): WorkspaceContext<WorkspaceServices> {
  return useSyncExternalStore(workspaces.subscribe, workspaces.current);
}

/**
 * The Git registry of the workspace in the window, for code outside React that acts on the
 * workspace in front (a watcher event, a clone, a guarded operation). A registry held from an
 * earlier workspace is disposed and empty; it can never act on this one.
 */
export const currentGit = (): GitRegistry => workspaces.current().services.git;
