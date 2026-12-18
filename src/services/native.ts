import { invoke, isTauri } from "@tauri-apps/api/core";
import type { Channel } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { FileNode } from "../types";
import type {
  SubscriptionId,
  TerminalAckRequest,
  TerminalSubscribeRequest,
  TerminalUnsubscribeRequest,
  TerminalCloseRequest,
  TerminalKillRequest,
  TerminalOpenRequest,
  TerminalResizeRequest,
  TerminalSession,
  TerminalWriteRequest,
} from "./terminalProtocol.ts";
import type { BackupRecord } from "./backups";
import type { ExpectedContent } from "./documents";
import type { Session, WorkspaceSession } from "./session";
import type { TrustState } from "./trust";
import type {
  LocalGitBlobInfo,
  LocalGitBranch,
  LocalGitAiCommitResult,
  LocalGitAiRun,
  LocalGitAiUndoResult,
  LocalGitComparison,
  LocalGitGcJournal,
  LocalGitGcOutcome,
  LocalGitGcPlan,
  LocalGitIntegrityReport,
  LocalGitPromoteResult,
  LocalGitRetentionPolicy,
  LocalGitStorageStats,
  LocalGitOperationResult,
  LocalGitOperationState,
  LocalGitResetResult,
  LocalGitRevertResult,
  LocalGitStashApplyResult,
  LocalGitStashList,
  LocalGitStashPushResult,
  LocalGitCheckpointEntry,
  LocalGitIndexInfo,
  LocalGitPath,
  LocalGitStageResult,
  LocalGitSwitchResult,
  LocalGitTag,
  LocalGitCommit,
  LocalGitCreated,
  LocalGitDiff,
  LocalGitHeadInfo,
  LocalGitHistoryPage,
  LocalGitRestorePolicy,
  LocalGitRestoreResult,
  LocalGitSignature,
  LocalGitTreeItem,
  LocalGitFinding,
  LocalGitInfo,
  LocalGitOverlayArg,
  LocalGitOverlayRef,
  LocalGitProgress,
  LocalGitReflogRecord,
  LocalGitRefs,
  LocalGitSnapshot,
  LocalGitSnapshotMode,
  LocalGitStatus,
  LocalGitTreeEntry,
  LocalGitUntitledArg,
} from "./localgit/types";
import { asResourceChangeBatch, asWatcherStatus } from "./resourceEvents.ts";
import type { ResourceChangeBatch, WatcherStatus } from "./resourceEvents.ts";

/**
 * What `copy_path` says when the thing that stopped it was an entry it could not take, rather
 * than one of the refusals it makes before creating anything (WS-7.1).
 *
 * **Must stay identical to `file_tree::PARTIAL_COPY_HINT`** in
 * `src-tauri/crates/ide-workspace/src/file_tree.rs`. Nothing can check the two against each
 * other at build time, so each side has a test that pins its own copy and names the other file.
 */
export const PARTIAL_COPY_HINT = "Some entries could not be copied.";

interface Commands {
  get_default_workspace: { args: undefined; result: string | null };
  list_workspace_files: { args: { path: string; maxDepth: number }; result: FileNode };
  read_file_content: { args: { path: string }; result: string };
  is_read_only: { args: { path: string }; result: boolean };
  read_image_file: { args: { path: string }; result: ArrayBuffer };
  lsp_servers: {
    args: Record<string, never>;
    result: {
      trusted: boolean;
      servers: { id: string; label: string; program: string | null }[];
    };
  };
  lsp_start: {
    args: { server: string; root: string };
    result: { session: number; program: string };
  };
  /** EXT-33 E0.1: run the project's own server (that very file) or the installed one. */
  lsp_choose_program: {
    args: { server: string; root: string; choice: "project" | "installed" };
    result: void;
  };
  lsp_send: { args: { session: number; message: string }; result: void };
  lsp_stop: { args: { session: number }; result: void };
  lsp_stop_all: { args: Record<string, never>; result: void };
  /** Debug adapters (IDE-05, `src-tauri/src/dap.rs`): by id from the native allow-list. */
  dap_start: {
    args: { adapter: string; root: string; python: string | null };
    result: { session: number; program: string };
  };
  dap_send: { args: { session: number; message: string }; result: void };
  dap_stop: { args: { session: number }; result: void };
  dap_stop_all: { args: Record<string, never>; result: void };
  /** Which allow-listed DAP adapters actually resolve in this workspace (WS6): the renderer gates
   * Debug Test on this, so a framework is enabled only when its debugger is installed. */
  dap_available_adapters: { args: { root: string }; result: string[] };
  /** Installed extensions' manifests (IDE-07, `src-tauri/src/extensions.rs`); never their code. */
  /** Extension host processes (IDE-08, `src-tauri/src/extension_host.rs`); trust-gated. */
  /** Starts a host in its OS sandbox (EXT-10), with the user's resources (bounded natively). */
  ext_host_start: { args: { resources?: NativeHostResources }; result: number };
  ext_host_send: { args: { session: number; message: string }; result: void };
  ext_host_stop: { args: { session: number }; result: void };
  ext_host_stop_all: { args: Record<string, never>; result: void };
  /** The extension inventory (EXT-02, `src-tauri/src/extension_service.rs`). */
  extensions_list: {
    args: { legacyDisabled?: string[] };
    result: {
      root: string;
      extensions: {
        id: string | null;
        folder: string;
        manifest: string | null;
        error: string | null;
        source: "installed" | "development";
        shadowed: { folder: string; version: string | null; reason: string }[];
        /** What it requests and what of it is allowed, for this copy (EXT-07). */
        permissions: NativePermissions | null;
        /** What its package's signature was found to be when installed (EXT-09). */
        signature: NativeSignature | null;
        /** Whether its files are the package's (EXT-17). */
        integrity: NativeIntegrity | null;
        /** The copy its intact previous one replaced (EXT-17). */
        replaced: NativeReplaced | null;
        /** Where the copy in use came from, and its package's SHA-256 (EXT-22). */
        provenance: NativeProvenance | null;
      }[];
      skipped: number;
      disabled: string[];
      recoveries: { at: number; id: string | null; reason: string }[];
      /** The extension profiles and the active one's settings (EXT-13). */
      profiles: import("./extensions/profiles.ts").ProfilesView;
      /** An inventory an older Yavin set aside, offered back (EXT-21). */
      setAside: import("./extensions/inventoryState.ts").SetAside | null;
    };
  };
  /** EXT-21: restore what an older Yavin set aside (the inventory in use is kept). */
  extensions_restore_set_aside: {
    args: { file: string };
    result: Commands["extensions_list"]["result"];
  };
  /** EXT-21: keep the inventory in use; the set-aside one is no longer offered. */
  extensions_dismiss_set_aside: {
    args: { file: string };
    result: Commands["extensions_list"]["result"];
  };
  /** EXT-21: set aside an inventory this Yavin cannot use, and start over. */
  extensions_start_over: {
    args: Record<string, never>;
    result: Commands["extensions_list"]["result"];
  };
  /** EXT-21: set aside an unreadable record of accepted registry indexes (kept). */
  marketplace_reset_registry_state: {
    args: Record<string, never>;
    result: null;
  };
  /** Extension diagnostics (EXT-14): the calling window's records and the application's. */
  extensions_diagnostics: {
    args: { id: string | null };
    result: import("./extensions/diagnostics.ts").ExtensionDiagnostic[];
  };
  extensions_diagnostics_report: { args: { id: string | null }; result: string };
  extensions_diagnostics_clear: { args: { id: string | null }; result: number };
  extensions_diagnostics_note: {
    args: { code: string; id: string | null; detail: string | null };
    result: import("./extensions/diagnostics.ts").ExtensionDiagnostic;
  };
  /** Safe mode (EXT-14): on, no extension code loads; returns the state. */
  extensions_safe_mode: { args: { enabled: boolean | null }; result: boolean };
  /** Extension profiles (EXT-13): each answers what the native side now holds. */
  extensions_profiles: {
    args: Record<string, never>;
    result: import("./extensions/profiles.ts").ProfilesView;
  };
  extensions_profile_create: {
    args: { name: string };
    result: import("./extensions/profiles.ts").ProfilesView;
  };
  extensions_profile_rename: {
    args: { id: string; name: string };
    result: import("./extensions/profiles.ts").ProfilesView;
  };
  extensions_profile_delete: {
    args: { id: string };
    result: import("./extensions/profiles.ts").ProfilesView;
  };
  extensions_profile_select: {
    args: { id: string };
    result: import("./extensions/profiles.ts").ProfileSwitch;
  };
  extensions_profile_setting: {
    args: { id: string; key: string; value: unknown };
    result: import("./extensions/profiles.ts").ProfilesView;
  };
  /** All of an extension's setting changes in a profile, or none (EXT-18). */
  extensions_profile_settings: {
    args: {
      id: string;
      profile: string;
      changes: { key: string; value: unknown; expected: unknown }[];
    };
    result: import("./extensions/profiles.ts").ProfilesView;
  };
  // `force` (EXT-5.2): disable it even though enabled extensions still require it. Optional, so
  // a caller that does not pass it gets the refusal rather than silently breaking them.
  extensions_set_enabled: { args: { id: string; enabled: boolean; force?: boolean }; result: void };
  /**
   * One extension's stored state in one scope (FEXT-7.1), shared by every window: read as it
   * stands, or merged key by key under the lock. `changes` carries `null` to remove a key, and
   * a key it does not name is left alone. Both answer the record afterwards.
   */
  extension_state_read: {
    args: { scope: "global" | "workspace"; workspace: string | null; id: string };
    result: { version: number; values: Record<string, unknown> };
  };
  extension_state_update: {
    args: {
      scope: "global" | "workspace";
      workspace: string | null;
      id: string;
      changes: Record<string, unknown>;
    };
    result: { version: number; values: Record<string, unknown> };
  };
  extension_state_remove_all: { args: { id: string }; result: number };
  /** Allows exactly `capabilities` for the installed copy (EXT-07); the state it then holds. */
  extensions_set_grants: {
    args: { id: string; version: string; capabilities: string[] };
    result: NativePermissions;
  };
  /** One of an installed extension's files (its themes, snippets: EXT-04), contained. */
  extensions_read_resource: { args: { id: string; path: string }; result: string };
  // EXT-31: a webview panel's page, served natively to an isolated frame (`extension_webviews.rs`).
  extensions_webview_open: {
    args: {
      token: string;
      extensionId: string;
      html: string;
      state: string | null;
      scripts: boolean;
      /**
       * Absent: the extension named no resource roots, so its whole copy is served, as VS Code's
       * default is the extension's own folder. `[]`: it named roots and none were inside the
       * copy, so nothing is served (EXT-6.2). Native takes the two as `Option<Vec<String>>`.
       */
      roots?: string[];
    };
    result: string;
  };
  extensions_webview_update: {
    args: {
      token: string;
      html?: string;
      state?: string | null;
      setState?: boolean;
      scripts?: boolean;
      roots?: string[];
    };
    result: null;
  };
  extensions_webview_close: { args: { token: string }; result: null };
  // --- Extension marketplace and installer (IDE-09) ---
  marketplace_default_registry: { args: Record<string, never>; result: string };
  marketplace_get_text: { args: { registryUrl: string; path: string }; result: string };
  /** Yavin's registry index, authenticated natively (EXT-20), with what that found. */
  marketplace_index: {
    args: { registryUrl: string };
    result: {
      text: string;
      verification: import("./extensions/marketplace/registryTrust.ts").IndexVerification;
    };
  };
  marketplace_get_icon: { args: { registryUrl: string; path: string }; result: string };
  /** Open VSX (EXT-03, `src-tauri/src/openvsx.rs`): an answer's text, validated by the caller. */
  marketplace_openvsx: {
    args: {
      registryUrl: string;
      request: import("./extensions/marketplace/openVsxProvider.ts").OpenVsxRequest;
    };
    result: string;
  };
  marketplace_openvsx_icon: {
    args: { registryUrl: string; namespace: string; name: string; version: string };
    result: string;
  };
  extensions_stage: {
    args: {
      source:
        | { kind: "registry"; registryUrl: string; path: string; sha256: string; size: number }
        | { kind: "file"; path: string }
        | { kind: "openVsx"; registryUrl: string; namespace: string; name: string };
      expectedId: string;
      expectedVersion: string;
    };
    result: {
      token: string;
      manifest: string;
      files: number;
      bytes: number;
      sha256: string;
      packageSize: number;
    };
  };
  extensions_commit: {
    args: { token: string; id: string };
    result: { folder: string; replaced: boolean };
  };
  extensions_finish: { args: { token: string; id: string; keep: boolean }; result: void };
  extensions_discard: { args: { token: string }; result: void };
  // `force` (EXT-5.2): remove it even though enabled extensions still require it.
  extensions_uninstall: { args: { id: string; force?: boolean }; result: string };
  create_file: { args: { path: string }; result: void };
  /** Exclusive: fails if anything is there. Resolves to the operation's id (Module 03). */
  create_file_with_content: { args: { path: string; content: string }; result: number };
  create_directory: { args: { path: string }; result: void };
  rename_path: { args: { oldPath: string; newPath: string }; result: void };
  /**
   * `permanent: false` moves the entry to the Recycle Bin and fails where there is no bin;
   * `true` deletes it for good (ED-4.1). The window asks the user which act this is.
   */
  delete_path: { args: { path: string; recursive: boolean; permanent: boolean }; result: void };
  duplicate_path: { args: { path: string }; result: string };
  copy_path: {
    args: { src: string; dest: string; copyWhatIsReadable: boolean };
    /** WS-7.1: what the copy took, and what it left behind with the reason for each. */
    result: { copied: number; skipped: { path: string; reason: string }[] };
  };
  reveal_in_explorer: { args: { path: string }; result: void };
  open_folder_dialog: { args: undefined; result: string | null };
  pick_folder_dialog: { args: undefined; result: string | null };
  open_file_dialog: { args: undefined; result: string | null };
  /**
   * ED-2.1: makes the session's files that are outside the open folder readable again, and
   * answers with the ones it did. A grant does not survive the process, so without this a
   * restored tab over such a file has nothing to show.
   *
   * Read-only, even for a file originally chosen in a dialog: see `note_restored` natively.
   */
  restore_external_files: {
    args: { paths: string[] };
    result: { restored: string[]; refused: string[] };
  };
  /** Hot exit (ED-1): the unsaved text of one document, kept beside the session. */
  backup_write: { args: { backup: BackupRecord }; result: void };
  backup_list: { args: { workspace: string }; result: BackupRecord[] };
  backup_clear: { args: { workspace: string; key: string }; result: void };
  /**
   * Discard (GIT-04): a copy of a file's working-tree bytes, kept until the next discard, so
   * "Undo last discard" puts back exactly what was there. Bytes, because Git restores bytes --
   * a file committed in an encoding that is not UTF-8 did not survive a text round trip. The
   * token names the copy, and a copy goes back only to the path whose token it is.
   */
  discard_copy_save: { args: { path: string }; result: string };
  discard_copy_restore: { args: { path: string; token: string }; result: void };
  discard_copy_clear: { args: undefined; result: void };
  save_file_dialog: { args: { defaultName?: string }; result: string | null };
  /** Resolves to the operation's id, which the watcher credits the write to (Module 03). */
  write_file_guarded: {
    args: { path: string; expected: ExpectedContent; content: string };
    result: number;
  };
  search_project: {
    args: { workspace: string; id: string; options: SearchOptions };
    result: SearchOutput;
  };
  /** The capture groups of each matched text, from the engine that searched (ED-3). */
  search_captures: {
    args: { query: string; caseSensitive: boolean; texts: string[] };
    result: ({ groups: (string | null)[]; names: Record<string, string> } | null)[];
  };
  cancel_search: { args: { id: string }; result: void };
  /**
   * The third-party notices the installer carries (REL-9.3), read out of the bundle. Refused
   * rather than truncated when the file is absent or implausibly large, so the dialog never shows
   * a partial notice as though it were the whole one.
   */
  read_notices: { args: Record<string, never>; result: string };
  git_open_repo: { args: { path: string }; result: OpenedRepository };
  git_init_repo: { args: { path: string }; result: OpenedRepository };
  git_clone_repo: {
    /**
     * `cloneId` is the window's own id for this clone (GIT-03): the repository does not exist
     * yet, so it is what the clone's progress events carry and what `git_cancel_repo` stops.
     */
    args: { parent: string; url: string; folder: string; cloneId: string };
    result: OpenedRepository;
  };
  git_close_repo: { args: { repoId: string }; result: void };
  git_probe_worktree: { args: { repoId: string }; result: "ready" | "missing" | "invalid" };
  open_external_url: { args: { url: string }; result: void };
  /** TERM-8.1: a link a program printed, with whether the user was shown it and agreed. */
  open_terminal_link: { args: { url: string; confirmed: boolean }; result: void };
  list_listening_ports: { args: undefined; result: ListeningPort[] };
  available_checkers: { args: undefined; result: { id: string; label: string }[] };
  /** A stopped or timed-out run is an `outcome`, not an error; `root` is where it ran. */
  run_checker: {
    args: { id: string };
    result: {
      outcome: "completed" | "cancelled" | "timedOut";
      output: string;
      code: number;
      root: string;
    };
  };
  cancel_checker: { args: undefined; result: void };
  /**
   * Run a project test framework through the authorized, allow-listed runner (WS5). Mirrors
   * `run_checker`: the renderer names an `adapter` id (never a program) and passes the adapter's
   * argv; the native side re-authorizes it — the program is resolved natively (the project's own
   * `node_modules/.bin` first), the argv is rebuilt against the adapter's grammar, and a file
   * selector is confined to the workspace root. `args` cross the boundary as a structured vector,
   * never a shell string, so a test name or path with shell metacharacters is one argument. A
   * stopped or timed-out run is an `outcome`, not an error; `root` is where it ran.
   */
  run_test: {
    args: { adapter: string; args: string[] };
    result: {
      outcome: "completed" | "cancelled" | "timedOut";
      output: string;
      code: number;
      root: string;
    };
  };
  cancel_test: { args: undefined; result: void };
  open_workspace: { args: { path: string }; result: string };
  read_session: { args: undefined; result: Session };
  save_workspace_session: { args: { state: WorkspaceSession }; result: void };
  forget_workspace: { args: { folder: string }; result: Session };
  workspace_trust: { args: undefined; result: TrustState };
  set_workspace_trust: { args: { trusted: boolean; parent: boolean }; result: TrustState };
  trusted_folders: { args: undefined; result: string[] };
  forget_trusted_folder: { args: { folder: string }; result: TrustState };
  // Read through `asRecoveryReport` (services/recovery.ts), never trusted as typed.
  recovery_report: { args: undefined; result: unknown };
  recovery_dismiss: { args: { ids: string[] }; result: unknown };
  // Read through `asRecoveryHealth` (services/recovery.ts), never trusted as typed.
  recovery_health: { args: undefined; result: unknown };
  stop_listening_process: { args: { port: number; pid: number }; result: void };
  /** WS-9.2: the second, explicit action -- the process and everything it started. */
  stop_listening_process_tree: { args: { port: number; pid: number }; result: void };
  git_exec: {
    args: { repoId: string; args: string[]; id: string; input?: string };
    result: ToolOutput;
  };
  git_cancel_repo: { args: { repoId: string }; result: void };
  /**
   * A leftover `index.lock` (GIT-03): what one looks like, and removing it. Git leaves the
   * file behind when a command is killed, and until it goes every command that writes the
   * index refuses. `git_stale_lock` only reports -- removing it is the separate, explicit
   * act, which re-checks that it is still stale.
   */
  git_stale_lock: {
    args: { repoId: string };
    result: { present: boolean; removable: boolean; ageSeconds: number; reason: string };
  };
  git_remove_stale_lock: { args: { repoId: string }; result: string };
  git_repo_state: { args: { repoId: string }; result: string };
  git_watch_repo: {
    args: { repositoryId: string; worktreeRepoIds: string[] };
    result: void;
  };
  git_unwatch_repo: { args: { repositoryId: string }; result: void };
  /** Discovery (TERMINAL-05): every shell looked for, found or not; read with `parseShells`. */
  terminal_shells: { args: undefined; result: unknown };
  /** The Terminal contract's requests (`terminalProtocol.ts`); failures are `"Cause: message"`. */
  /** `events` is this launch's own channel: every message for it, acknowledged with `terminal_ack`. */
  terminal_open: {
    args: {
      request: TerminalOpenRequest;
      subscriptionId: SubscriptionId;
      events: Channel<unknown>;
    };
    result: TerminalSession;
  };
  terminal_ack: { args: { request: TerminalAckRequest }; result: void };
  terminal_subscribe: {
    args: { request: TerminalSubscribeRequest; events: Channel<unknown> };
    result: void;
  };
  terminal_unsubscribe: { args: { request: TerminalUnsubscribeRequest }; result: void };
  /** What a session's output stream is doing, for development; never terminal content. */
  terminal_write: { args: { request: TerminalWriteRequest }; result: void };
  terminal_resize: { args: { request: TerminalResizeRequest }; result: void };
  terminal_close: { args: { request: TerminalCloseRequest }; result: void };
  terminal_kill: { args: { request: TerminalKillRequest }; result: void };
  terminal_close_all: { args: undefined; result: void };
  /** Local Git (`services/localgit`): by handle and object id only, never by path. */
  localgit_open: { args: { folders: string[] }; result: LocalGitInfo };
  localgit_close: { args: { handle: string }; result: void };
  localgit_info: { args: { handle: string }; result: LocalGitInfo };
  localgit_verify: { args: { handle: string; full: boolean }; result: LocalGitFinding[] };
  localgit_refs: { args: { handle: string }; result: LocalGitRefs };
  localgit_reflog: { args: { handle: string; limit: number }; result: LocalGitReflogRecord[] };
  localgit_read_commit: { args: { handle: string; id: string }; result: LocalGitCommit };
  localgit_read_tree: { args: { handle: string; id: string }; result: LocalGitTreeEntry[] };
  localgit_blob_info: { args: { handle: string; id: string }; result: LocalGitBlobInfo };
  localgit_read_blob: {
    args: { handle: string; id: string; maxBytes: number };
    result: ArrayBuffer;
  };
  localgit_put_overlays: {
    args: { handle: string; overlays: LocalGitOverlayArg[]; untitled: LocalGitUntitledArg[] };
    result: void;
  };
  localgit_snapshot: {
    args: {
      handle: string;
      jobId: string;
      mode: LocalGitSnapshotMode;
      persist: boolean;
      overlays: LocalGitOverlayRef[];
      untitled: LocalGitOverlayRef[];
    };
    result: LocalGitSnapshot;
  };
  localgit_status: {
    args: {
      handle: string;
      jobId: string;
      mode: LocalGitSnapshotMode;
      overlays: LocalGitOverlayRef[];
      limit: number;
    };
    result: { snapshot: LocalGitSnapshot; status: LocalGitStatus };
  };
  localgit_cancel: { args: { handle: string; jobId: string }; result: void };
  localgit_checkpoint: {
    args: {
      handle: string;
      jobId: string;
      message: string | null;
      overlays: LocalGitOverlayRef[];
      untitled: LocalGitOverlayRef[];
      by: LocalGitSignature;
    };
    result: LocalGitCreated & { snapshot: LocalGitSnapshot };
  };
  localgit_commit: {
    args: {
      handle: string;
      message: string;
      fromCheckpoint: string | null;
      by: LocalGitSignature;
    };
    result: LocalGitCreated;
  };
  localgit_index: { args: { handle: string }; result: LocalGitIndexInfo };
  localgit_stage: {
    args: {
      handle: string;
      jobId: string;
      paths: LocalGitPath[];
      all: boolean;
      overlays: LocalGitOverlayRef[];
    };
    result: LocalGitStageResult;
  };
  localgit_unstage: {
    args: { handle: string; paths: LocalGitPath[]; all: boolean };
    result: LocalGitStageResult;
  };
  localgit_stage_hunks: {
    args: {
      handle: string;
      jobId: string;
      folderId: string | null;
      path: string;
      hunks: number[];
      expectedIndex: string | null;
      expectedWorking: string | null;
      overlays: LocalGitOverlayRef[];
    };
    result: LocalGitStageResult;
  };
  localgit_branches: { args: { handle: string }; result: LocalGitBranch[] };
  localgit_create_branch: {
    args: { handle: string; name: string; start: string | null };
    result: LocalGitBranch;
  };
  localgit_delete_branch: { args: { handle: string; name: string }; result: void };
  localgit_tags: { args: { handle: string }; result: LocalGitTag[] };
  localgit_get_tag: { args: { handle: string; name: string }; result: LocalGitTag };
  localgit_create_tag: {
    args: { handle: string; name: string; target: string | null };
    result: LocalGitTag;
  };
  localgit_delete_tag: { args: { handle: string; name: string }; result: void };
  localgit_reset: {
    args: {
      handle: string;
      jobId: string;
      target: { kind: "commit" | "branch" | "tag"; value: string };
      mode: "soft" | "mixed" | "hard";
      policy: "refuseIfDirty" | "allowDestructive";
      dryRun: boolean;
      overlays: LocalGitOverlayRef[];
    };
    result: LocalGitResetResult;
  };
  localgit_revert: {
    args: {
      handle: string;
      jobId: string;
      commit: string;
      message: string | null;
      overlays: LocalGitOverlayRef[];
      by: LocalGitSignature;
    };
    result: LocalGitRevertResult;
  };
  localgit_stash_push: {
    args: {
      handle: string;
      jobId: string;
      message: string | null;
      includeUntracked: boolean;
      overlays: LocalGitOverlayRef[];
      by: LocalGitSignature;
    };
    result: LocalGitStashPushResult;
  };
  localgit_stash_list: { args: { handle: string; limit: number }; result: LocalGitStashList };
  localgit_stash_apply: {
    args: {
      handle: string;
      jobId: string;
      id: string;
      pop: boolean;
      overlays: LocalGitOverlayRef[];
    };
    result: LocalGitStashApplyResult;
  };
  localgit_stash_drop: { args: { handle: string; id: string }; result: void };
  localgit_merge: {
    args: {
      handle: string;
      jobId: string;
      target: { kind: "commit" | "branch" | "tag"; value: string };
      message: string | null;
      dryRun: boolean;
      overlays: LocalGitOverlayRef[];
      by: LocalGitSignature;
    };
    result: LocalGitOperationResult;
  };
  localgit_cherry_pick: {
    args: {
      handle: string;
      jobId: string;
      commit: string;
      dryRun: boolean;
      overlays: LocalGitOverlayRef[];
      by: LocalGitSignature;
    };
    result: LocalGitOperationResult;
  };
  localgit_operation: { args: { handle: string }; result: LocalGitOperationState | null };
  localgit_resolve: {
    args: {
      handle: string;
      jobId: string;
      folderId: string | null;
      path: string;
      resolution: "takeOurs" | "takeTheirs" | "delete" | "manual" | "markResolved";
      policy: "refuseIfDirty" | "allowDestructive";
      overlays: LocalGitOverlayRef[];
    };
    result: LocalGitOperationResult;
  };
  localgit_continue: {
    args: {
      handle: string;
      jobId: string;
      message: string | null;
      overlays: LocalGitOverlayRef[];
      by: LocalGitSignature;
    };
    result: LocalGitOperationResult;
  };
  localgit_ai_checkpoint: {
    args: {
      handle: string;
      jobId: string;
      agentRunId: string;
      taskId: string | null;
      changeSetId: string | null;
      changeSetRevision: string | null;
      reason: string;
      model: string | null;
      overlays: LocalGitOverlayRef[];
      by: LocalGitSignature;
    };
    result: LocalGitAiRun;
  };
  localgit_ai_run: { args: { handle: string; agentRunId: string }; result: LocalGitAiRun };
  localgit_ai_runs: {
    args: { handle: string; limit: number };
    result: { items: LocalGitAiRun[]; total: number };
  };
  localgit_ai_report: {
    args: {
      handle: string;
      agentRunId: string;
      event: "started" | "validated" | "failed" | "cancelled";
      passed: boolean | null;
      reference: string | null;
      note: string | null;
    };
    result: LocalGitAiRun;
  };
  localgit_ai_associate: {
    args: { handle: string; agentRunId: string; changeSetId: string; revision: string | null };
    result: LocalGitAiRun;
  };
  localgit_ai_record_changes: {
    args: {
      handle: string;
      jobId: string;
      agentRunId: string;
      paths: { folderId: string | null; path: string; expected: string | null; deleted: boolean }[];
      overlays: LocalGitOverlayRef[];
    };
    result: LocalGitAiRun;
  };
  localgit_ai_commit: {
    args: {
      handle: string;
      jobId: string;
      agentRunId: string;
      message: string | null;
      changeSetRevision: string | null;
      overlays: LocalGitOverlayRef[];
      by: LocalGitSignature;
    };
    result: LocalGitAiCommitResult;
  };
  localgit_ai_undo: {
    args: {
      handle: string;
      jobId: string;
      agentRunId: string;
      dryRun: boolean;
      overlays: LocalGitOverlayRef[];
    };
    result: LocalGitAiUndoResult;
  };
  localgit_compare_git: {
    args: { handle: string; jobId: string; commit: string | null; limit: number };
    result: LocalGitComparison;
  };
  localgit_promote: {
    args: {
      handle: string;
      jobId: string;
      commit: string;
      dryRun: boolean;
      overlays: LocalGitOverlayRef[];
      by: LocalGitSignature;
    };
    result: LocalGitPromoteResult;
  };
  localgit_gc_plan: {
    args: { handle: string; policy: LocalGitRetentionPolicy };
    result: LocalGitGcPlan;
  };
  localgit_gc_run: {
    args: { handle: string; policy: LocalGitRetentionPolicy };
    result: LocalGitGcOutcome;
  };
  localgit_gc_roll_back: { args: { handle: string }; result: LocalGitGcJournal | null };
  localgit_gc_purge: {
    args: { handle: string };
    result: { folders: string[]; bytes: number };
  };
  localgit_storage: { args: { handle: string }; result: LocalGitStorageStats };
  localgit_integrity: {
    args: { handle: string; full: boolean };
    result: LocalGitIntegrityReport;
  };
  localgit_abort: {
    args: {
      handle: string;
      jobId: string;
      policy: "refuseIfDirty" | "allowDestructive";
      overlays: LocalGitOverlayRef[];
    };
    result: LocalGitOperationResult;
  };
  localgit_switch: {
    args: {
      handle: string;
      jobId: string;
      branch: string | null;
      commit: string | null;
      dryRun: boolean;
      overlays: LocalGitOverlayRef[];
    };
    result: LocalGitSwitchResult;
  };
  localgit_head: { args: { handle: string }; result: LocalGitHeadInfo };
  localgit_history: {
    args: { handle: string; cursor: string | null; limit: number };
    result: LocalGitHistoryPage;
  };
  localgit_checkpoints: {
    args: { handle: string; limit: number };
    result: LocalGitCheckpointEntry[];
  };
  localgit_tree: {
    args: { handle: string; commit: string; folderId: string | null; path: string };
    result: LocalGitTreeItem[];
  };
  localgit_diff_commits: {
    args: { handle: string; from: string | null; to: string; lineDiffs: boolean };
    result: LocalGitDiff;
  };
  localgit_diff_workspace: {
    args: {
      handle: string;
      jobId: string;
      from: string | null;
      overlays: LocalGitOverlayRef[];
      lineDiffs: boolean;
    };
    result: { snapshot: LocalGitSnapshot; diff: LocalGitDiff };
  };
  localgit_restore: {
    args: {
      handle: string;
      jobId: string;
      commit: string;
      folderId: string | null;
      path: string | null;
      policy: LocalGitRestorePolicy;
      dryRun: boolean;
      overlays: LocalGitOverlayRef[];
      by: LocalGitSignature;
    };
    result: LocalGitRestoreResult;
  };
}

/**
 * What a listening process is relative to Yavin (WS-9.2). The Ports view picks its actions
 * from this: a process Yavin started is stopped through the feature that owns it, and what
 * started Yavin is not stopped at all.
 */
export type PortOwner =
  | "unknown"
  | "system"
  | "yavin"
  | "startedYavin"
  | "yavinFeature"
  | "startedByYavin"
  | "freeStanding";

/** Which part of Yavin holds a process, as the live registries answer it (WS-9.2). */
export type OwningFeature = "debugSession" | "terminal" | "languageServer" | "extensionHost";

/** A local TCP port something is listening on, as the Ports view shows it. */
export interface ListeningPort {
  port: number;
  /** The interface it listens on, e.g. `127.0.0.1` or `0.0.0.0` (any). */
  address: string;
  pid: number;
  /** Empty when the owning process could not be named -- normal for system-owned ports. */
  process: string;
  /** WS-9.2: what it is relative to Yavin, decided before anything is offered. */
  owner: PortOwner;
  /** Which part of Yavin owns it, for the two owners that are Yavin's own. */
  feature?: OwningFeature | null;
}

export interface ToolOutput {
  stdout: string;
  stderr: string;
  code: number;
  truncated: boolean;
  /**
   * GIT-12.3: `stdout` is a lossy rendering of bytes that were not valid UTF-8, so every byte
   * that could not be decoded has become U+FFFD.
   *
   * Optional because the native side has always sent `ToolOutput` and a window may still be
   * reading a reply from before this field existed; absent means "not known to be invalid",
   * which is the same answer as `false` and the safe one.
   *
   * What it is for: a replacement character on its own cannot be told from a file genuinely
   * named with one. This flag is what distinguishes them, and it is a refusal signal rather than
   * a step towards support -- a pathspec that is not valid UTF-8 cannot be sent back through an
   * argv of `string`, so such a file can be *named* but never acted on.
   */
  stdout_not_utf8?: boolean;
}
/**
 * A search's output, and whether it ran out of time (WS-5.2). `stoppedAfterSeconds` is set
 * only when the search was stopped at its own deadline: `stdout` then holds the records it had
 * written by then -- whole records, never half of one -- so it is a success with less in it
 * than asked for, never a failure and never "no results".
 */
export interface SearchOutput extends ToolOutput {
  stoppedAfterSeconds?: number | null;
}
export interface SearchOptions {
  query: string;
  caseSensitive: boolean;
  wholeWord: boolean;
  regex: boolean;
  hidden: boolean;
  ignored: boolean;
  include: string[];
  exclude: string[];
  folder: string;
  buffer: string | null;
  filesOnly: boolean;
}

/**
 * Subscribes to a native event whose payload `parse` checks, dropping any that do not parse.
 * Returns an unsubscribe function that is safe to call before the listener has finished
 * registering.
 */
function onNativeEvent<T>(
  name: string,
  parse: (payload: unknown) => T | null,
  handler: (value: T) => void,
): () => void {
  if (!isTauri()) return () => {};
  let cancelled = false;
  const pending = listen(name, (event) => {
    if (cancelled) return;
    const value = parse(event.payload);
    if (value) handler(value);
  }).catch(() => undefined);
  return () => {
    cancelled = true;
    void pending.then((unlisten) => unlisten?.());
  };
}

/** Changes under the watched folder, as the native watcher batches them. */
export const onResourceChanges = (handler: (batch: ResourceChangeBatch) => void) =>
  onNativeEvent("resource-changes", asResourceChangeBatch, handler);

/**
 * A folder chosen in the native dialog, the moment the dialog closes (WS-11.1).
 *
 * The one boundary the window cannot see for itself: `open_folder_dialog` shows the dialog and
 * enters the folder in a single command, so from here there is no moment at which the user
 * stopped choosing and the opening began. Without this the window sits silent for the seconds
 * of work after the dialog closes -- and since it no longer freezes, silent reads as ignored.
 */
export const onWorkspaceOpening = (handler: (path: string) => void) =>
  onNativeEvent(
    "workspace-opening",
    (payload) => (typeof payload === "string" && payload ? payload : null),
    handler,
  );

/**
 * Which shared store another Yavin window has written (WS-6.4).
 *
 * Every window is its own process, and these files are shared between them. A window that reads
 * one is never stale -- the native side re-reads under the lock when the count beside the file
 * has moved -- but a window that is only sitting there has no reason to read, so what it is
 * showing is whatever it last had reason to ask for. This is the reason.
 */
export type SharedStore = "session" | "trust" | "grants";

const SHARED_STORES: readonly string[] = ["session", "trust", "grants"];

export const asSharedStoreChange = (payload: unknown): SharedStore | null => {
  const store = (payload as { store?: unknown } | null)?.store;
  // An unknown name is ignored rather than passed on: a newer native side may watch a store
  // this renderer knows nothing about, and the answer to being told about it is to do nothing.
  return typeof store === "string" && SHARED_STORES.includes(store) ? (store as SharedStore) : null;
};

/** Another window has written a store this one is showing; what it holds must be read again. */
export const onSharedStoreChanged = (handler: (store: SharedStore) => void) =>
  onNativeEvent("shared-store-changed", asSharedStoreChange, handler);

/**
 * Re-reads something when another window writes `store`, and hands the result on.
 *
 * The event carries no contents, only a name, so the refresh is a read through the commands
 * this renderer already uses. Sending the contents in the event would be a second way of saying
 * the same thing, and the two could disagree -- the read cannot, because it is the same read
 * that produced what is on screen now.
 *
 * `subscribe` is a parameter so this can be tested without a native side; nothing else passes
 * it. A read that fails leaves what is shown as it was: the next event, or the next thing the
 * person does, asks again, and nothing is worse off for one refresh not having happened.
 */
export function refreshWhenWritten<T>(
  store: SharedStore,
  read: () => Promise<T>,
  refreshed: (value: T) => void,
  subscribe: (handler: (store: SharedStore) => void) => () => void = onSharedStoreChanged,
): () => void {
  return subscribe((written) => {
    if (written !== store) return;
    void read().then(refreshed, () => {});
  });
}

/** The watcher starting, or failing to keep watching. */
export const onWatcherStatus = (handler: (status: WatcherStatus) => void) =>
  onNativeEvent("watcher-status", asWatcherStatus, handler);

const asLocalGitProgress = (payload: unknown): LocalGitProgress | null =>
  payload && typeof payload === "object" && typeof (payload as LocalGitProgress).jobId === "string"
    ? (payload as LocalGitProgress)
    : null;

/** One step of a clone's progress, as Git reported it (GIT-03). */
export interface CloneProgress {
  cloneId: string;
  phase: string;
  percent: number | null;
  counted: string | null;
}

const asCloneProgress = (payload: unknown): CloneProgress | null =>
  payload &&
  typeof payload === "object" &&
  typeof (payload as CloneProgress).cloneId === "string" &&
  typeof (payload as CloneProgress).phase === "string"
    ? (payload as CloneProgress)
    : null;

/** What a clone is doing, while it runs: the window matches `cloneId` to its own clone. */
export const onCloneProgress = (handler: (progress: CloneProgress) => void) =>
  onNativeEvent("git-clone-progress", asCloneProgress, handler);

/** A Local Git snapshot's progress (at most 10 a second), for every handle's jobs. */
export const onLocalGitProgress = (handler: (progress: LocalGitProgress) => void) =>
  onNativeEvent("localgit-progress", asLocalGitProgress, handler);

/** The payload `git_watch_repo`'s Rust-side watcher emits -- see the Git State &
 * Synchronization plan's Section H/Z. `worktreeRoot` is only present for the two
 * per-worktree kinds; the three repository-shared kinds apply to every worktree. */
/**
 * A repository as the native side just opened it.
 *
 * `repositoryId` is the canonicalised common directory (GIT-12.1): two worktrees of one repository
 * report the same value, so the registry can group them without deriving an identity from path
 * text -- which cannot be done correctly on Windows, where a drive letter's case, a short name and
 * a UNC spelling all name the same directory.
 *
 * `repoId` is this *worktree's* handle, which is a different thing and stays per-worktree.
 */
export interface OpenedRepository {
  repoId: string;
  root: string;
  repositoryId: string;
}

export interface GitChangeEvent {
  repositoryId: string;
  kind: "head" | "operation-state" | "refs" | "remotes" | "stash" | "worktrees";
  worktreeRoot?: string;
}

/**
 * Subscribes to external Git ref changes reported by the per-repository `.git`
 * watcher (see `backend.ts`'s `watchRepo`/`unwatchRepo`). Returns an unsubscribe
 * function that is safe to call before the listener has finished registering.
 */
export function onGitChanged(handler: (event: GitChangeEvent) => void): () => void {
  if (!isTauri()) return () => {};
  let cancelled = false;
  const pending = listen<GitChangeEvent>("git-changed", (event) => {
    if (!cancelled) handler(event.payload);
  }).catch(() => undefined);
  return () => {
    cancelled = true;
    void pending.then((unlisten) => unlisten?.());
  };
}

/**
 * What an installed copy's package signature was found to be (EXT-09, `package_trust.rs`),
 * bound to its SHA-256. Only `registrySigned` and `publisherSigned` were checked under a
 * pinned key; `missing` is a package with no signature (integrity by SHA-256 only).
 */
export interface NativeSignature {
  status:
    | "registrySigned"
    | "publisherSigned"
    | "missing"
    | "invalid"
    | "unknownKey"
    | "keyRevoked"
    | "keyExpired"
    | "wrongNamespace"
    | "malformed"
    | "unavailable"
    /** Yavin's registry (EXT-20): the package is the one its signed index lists. */
    | "indexSigned";
  /** The registry's origin, or `file` (for a signed index: the registry's base URL). */
  registry: string;
  keyId?: string | null;
  namespace: string;
  sha256: string;
  storeRevision: number;
}

/** What is known of a copy's files (EXT-17, `Integrity` in `extension_service.rs`). */
export interface NativeIntegrity {
  state: "verified" | "unchecked" | "untrusted" | "changed" | "development";
  /** unchecked: legacy, adopted, rebuilt; untrusted (EXT-19): why its record does not verify. */
  reason:
    | "legacy"
    | "adopted"
    | "rebuilt"
    | "missing"
    | "mismatch"
    | "key"
    | "schema"
    | "unavailable"
    | null;
  /** Whether its code may run. */
  runs: boolean;
}

/** Where an installed copy came from (EXT-22, `Provenance` in `extension_service.rs`): what
 *  the inventory recorded when it was installed, never what the window is browsing now. */
export interface NativeProvenance {
  kind: "registry" | "openvsx" | "file" | "unknown";
  /** The registry's address, for a registry or Open VSX. */
  location: string | null;
  /** The verified package's SHA-256, if a package is on record. */
  sha256: string | null;
}

/** A copy that could not be used, replaced by its intact previous one (EXT-17). */
export interface NativeReplaced {
  version: string;
  reason: string;
  at: number;
}

/** The extension host's resources (EXT-10, `HostResources` in `extension_host.rs`). */
export interface NativeHostResources {
  memoryMb: number;
  extensionMemoryMb: number;
  cpuCores: number;
  callMs: number;
  loadMs: number;
}

/** An extension copy's permissions, as the native inventory holds them (EXT-07). */
export interface NativePermissions {
  legacy: boolean;
  requested: string[];
  granted: string[];
  previous: { version: string; granted: string[] } | null;
}

export function native<K extends keyof Commands>(
  command: K,
  ...parameters: Commands[K]["args"] extends undefined ? [] : [Commands[K]["args"]]
): Promise<Commands[K]["result"]> {
  if (!isTauri())
    return Promise.reject(new Error("Open the desktop application to access local files."));
  return invoke<Commands[K]["result"]>(command, parameters[0]);
}
