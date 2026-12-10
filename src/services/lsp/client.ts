import { APP_VERSION } from "../../appVersion.ts";
import { createConnection } from "./jsonrpc.ts";
import type { Connection, MessageChannel, RequestOptions } from "./jsonrpc.ts";
import { encodingOf } from "./positions.ts";
import type { PositionEncoding } from "./positions.ts";
import type {
  InitializeResult,
  PublishDiagnosticsParams,
  ServerCapabilities,
  WorkspaceEdit,
} from "./protocol.ts";
import { settingAt } from "./registry.ts";
import type { LanguageServerDefinition } from "./registry.ts";

/**
 * One language server process and the protocol conversation with it:
 *
 * ```text
 * starting -> initializing -> ready -> stopping -> stopped
 *     |            |            |
 *     +------------+------------+--> crashed (the process went away) / failed (never came up)
 * unavailable: not installed          restarting: between a crash and the next start (manager)
 * ```
 *
 * It knows nothing about documents -- the manager decides what the server is told -- and
 * nothing about Monaco. What a server asks of the client (configuration, applying an edit,
 * publishing diagnostics) is handed to the `ClientHandlers` it was given.
 */

export type ServerState =
  | "starting"
  | "initializing"
  | "ready"
  | "stopping"
  | "stopped"
  | "crashed"
  | "restarting"
  | "failed"
  | "unavailable"
  | "disabled"
  /** EXT-33 E0.1: the project provides its own server, which runs only once the user chooses. */
  | "approval";

/** How a server process is reached: natively (`lsp.rs`), or an in-memory fake in tests. */
export interface ServerTransport {
  /** Starts server `serverId` in folder `root`; rejects when it cannot run at all. */
  start(serverId: string, root: string): Promise<ServerChannel>;
}

export interface ServerChannel extends MessageChannel {
  /** Ends the process (after, or instead of, a polite shutdown). */
  stop(): Promise<void> | void;
  /** Where it runs from, for messages. */
  program: string;
}

export interface WorkspaceFolderInfo {
  uri: string;
  name: string;
  path: string;
}

/**
 * LANG-5.1: work a server says it is doing (`$/progress`, work-done): indexing a project,
 * building, loading metadata. `title` is what the work is, from `begin`; `message` and
 * `percentage` are the latest detail, which a `report` may leave unchanged.
 */
export interface WorkDoneProgress {
  title: string;
  message?: string;
  percentage?: number;
}

export interface ClientHandlers {
  diagnostics(params: PublishDiagnosticsParams): void;
  /** `workspace/applyEdit`: the server wants the workspace changed (a command's result). */
  applyEdit(
    edit: WorkspaceEdit,
    label: string | undefined,
  ): Promise<{ applied: boolean; failureReason?: string }>;
  log(text: string, level: "error" | "warning" | "info" | "log"): void;
  /** The server asked for something to be refreshed (semantic tokens, inlay hints...). */
  refresh?(what: string): void;
  /**
   * Work the server reports under a token it created: the latest of it, or `null` when the
   * work has ended -- which also happens, for everything still running, when the process goes.
   */
  progress?(token: string, work: WorkDoneProgress | null): void;
}

/** A transport's error for a server that is not installed starts with this. */
export const NOT_INSTALLED = "not-installed:";
/**
 * EXT-33 E0.1: a transport's error for a server the project provides that the user has not
 * chosen to run (`lsp.rs`, `NEEDS_APPROVAL`) starts with this.
 */
export const NEEDS_APPROVAL = "needs-approval:";

const SHUTDOWN_TIMEOUT = 2_000;
const EXIT_TIMEOUT = 2_000;

/** A server's request to hear about files (`workspace/didChangeWatchedFiles` registration). */
export interface FileWatcher {
  globPattern: string | { baseUri: string | { uri: string }; pattern: string };
  /** Created 1, Changed 2, Deleted 4 (a bit set); all by default. */
  kind?: number;
}

export interface LanguageClient {
  readonly definition: LanguageServerDefinition;
  /** The files the server asked to be told about. */
  readonly watchers: readonly FileWatcher[];
  readonly state: ServerState;
  /** Why the state is what it is, when that needs saying. */
  readonly message: string;
  readonly capabilities: ServerCapabilities;
  readonly encoding: PositionEncoding;
  readonly serverInfo: InitializeResult["serverInfo"];
  start(): Promise<void>;
  stop(): Promise<void>;
  request<T>(method: string, params: unknown, options?: RequestOptions): Promise<T>;
  notify(method: string, params: unknown): void;
  onState(listener: (state: ServerState) => void): () => void;
  /** Mark as restarting (the manager's decision, between a crash and the next start). */
  setState(state: ServerState, message?: string): void;
  /**
   * Replaces the live definition after a configuration change, so the settings served on
   * pull (`workspace/configuration`) and the launch parameters of the next `start` are the
   * new ones. It does not itself tell a running server: the manager decides whether to push
   * the change live (`notifyConfiguration`) or restart.
   */
  reconfigure(next: LanguageServerDefinition): void;
  /** Pushes the current settings to a ready server (`workspace/didChangeConfiguration`). */
  notifyConfiguration(): void;
}

export function createLanguageClient(init: {
  definition: LanguageServerDefinition;
  root: WorkspaceFolderInfo;
  folders: () => WorkspaceFolderInfo[];
  transport: ServerTransport;
  handlers: ClientHandlers;
}): LanguageClient {
  const { root, transport, handlers } = init;
  // Reassignable: a configuration change replaces it (see `reconfigure`). Every closure below
  // -- the settings served on pull, the launch parameters -- reads the current one.
  let definition = init.definition;
  let state: ServerState = "stopped";
  let message = "";
  let capabilities: ServerCapabilities = {};
  let encoding: PositionEncoding = "utf-16";
  let serverInfo: InitializeResult["serverInfo"];
  let connection: Connection | null = null;
  let channel: ServerChannel | null = null;
  let closed: Promise<void> = Promise.resolve();
  let generation = 0;
  const listeners = new Set<(state: ServerState) => void>();
  /** Capabilities the server registered after `initialize`, by registration id. */
  const registrations = new Map<string, { method: string; registerOptions?: unknown }>();
  /**
   * Work-done tokens this client agreed to (`window/workDoneProgress/create`) and the latest
   * each reported (`null` until its `begin`). Progress under any other token is never shown,
   * so a server that invents tokens cannot pin a bar nobody can clear.
   */
  const progress = new Map<string, WorkDoneProgress | null>();
  /**
   * Progress reported under a token whose `window/workDoneProgress/create` has not been
   * answered yet: a server sends the request and the first `$/progress` in one breath, and
   * this client reads a notification a turn before it answers a request, so the `begin` can
   * arrive first. Each is held until its token is created -- and only the newest few are held,
   * so a server reporting under tokens it never creates cannot grow this without bound.
   */
  const early = new Map<string, WorkDoneProgress | null>();
  const EARLY_LIMIT = 8;

  /** Every token's work ends: the process is going, or has gone. */
  const endProgress = () => {
    const tokens = [...progress.keys()];
    progress.clear();
    early.clear();
    for (const token of tokens) handlers.progress?.(token, null);
  };

  const setState = (next: ServerState, why = "") => {
    state = next;
    message = why;
    for (const listener of [...listeners]) listener(next);
  };

  const wire = (conn: Connection) => {
    conn.onNotification("textDocument/publishDiagnostics", (params) =>
      handlers.diagnostics(params as PublishDiagnosticsParams),
    );
    const levels = ["log", "error", "warning", "info", "log"] as const;
    const logMessage = (params: unknown) => {
      const { type, message: text } = (params ?? {}) as { type?: number; message?: string };
      handlers.log(String(text ?? ""), levels[type ?? 4] ?? "log");
    };
    conn.onNotification("window/logMessage", logMessage);
    conn.onNotification("window/showMessage", logMessage);
    conn.onNotification("$/progress", (params) => {
      const { token, value } = (params ?? {}) as {
        token?: string | number;
        value?: { kind?: string; title?: string; message?: string; percentage?: number };
      };
      if (token === undefined || token === null || !value) return;
      const key = String(token);
      // Work under a token this client agreed to is shown; the rest is only held, in case its
      // token is on its way, and never shown until it is.
      const agreed = progress.has(key);
      const store = agreed ? progress : early;
      if (value.kind === "end") {
        store.delete(key);
        if (agreed) handlers.progress?.(key, null);
        return;
      }
      const started = store.get(key);
      // `report` carries only what changed, so the rest stands; without a `begin` there is no
      // title to show it under, and inventing one would describe work nobody named.
      const work =
        value.kind === "begin"
          ? {
              title: String(value.title ?? ""),
              message: value.message,
              percentage: value.percentage,
            }
          : value.kind === "report" && started
            ? {
                title: started.title,
                message: value.message ?? started.message,
                percentage: value.percentage ?? started.percentage,
              }
            : null;
      if (!work?.title) return;
      if (!agreed && !early.has(key) && early.size >= EARLY_LIMIT)
        early.delete(early.keys().next().value as string);
      store.set(key, work);
      if (agreed) handlers.progress?.(key, work);
    });
    conn.onUnhandledNotification(() => {});
    conn.onRequest("workspace/configuration", (params) =>
      ((params as { items?: { section?: string }[] })?.items ?? []).map((item) =>
        settingAt(definition, item.section),
      ),
    );
    conn.onRequest("workspace/workspaceFolders", () =>
      init.folders().map((folder) => ({ uri: folder.uri, name: folder.name })),
    );
    conn.onRequest("client/registerCapability", (params) => {
      for (const registration of (
        params as { registrations?: { id: string; method: string; registerOptions?: unknown }[] }
      )?.registrations ?? [])
        registrations.set(registration.id, registration);
      return null;
    });
    conn.onRequest("client/unregisterCapability", (params) => {
      // The protocol's own misspelling: `unregisterations`.
      const list =
        (params as { unregisterations?: { id: string }[]; unregistrations?: { id: string }[] }) ??
        {};
      for (const one of list.unregisterations ?? list.unregistrations ?? [])
        registrations.delete(one.id);
      return null;
    });
    conn.onRequest("window/workDoneProgress/create", (params) => {
      const { token } = (params ?? {}) as { token?: string | number };
      if (token === undefined || token === null) return null;
      const key = String(token);
      // Anything reported before this answer was held rather than dropped (see `early`).
      const current = early.get(key) ?? progress.get(key) ?? null;
      early.delete(key);
      progress.set(key, current);
      if (current) handlers.progress?.(key, current);
      return null;
    });
    conn.onRequest("window/showMessageRequest", (params) => {
      logMessage(params);
      return null;
    });
    conn.onRequest("window/showDocument", () => ({ success: false }));
    conn.onRequest("workspace/applyEdit", async (params) => {
      const { edit, label } = (params ?? {}) as { edit?: WorkspaceEdit; label?: string };
      if (!edit) return { applied: false, failureReason: "No edit" };
      return await handlers.applyEdit(edit, label);
    });
    for (const what of ["semanticTokens", "inlayHint", "codeLens", "diagnostic"])
      conn.onRequest(`workspace/${what}/refresh`, () => {
        handlers.refresh?.(what);
        return null;
      });
  };

  const initializeParams = () => ({
    processId: null,
    clientInfo: { name: "Yavin", version: APP_VERSION },
    locale: "en",
    rootPath: root.path,
    rootUri: root.uri,
    workspaceFolders: init.folders().map((folder) => ({ uri: folder.uri, name: folder.name })),
    initializationOptions: definition.initializationOptions,
    trace: "off",
    capabilities: CLIENT_CAPABILITIES,
  });

  const client: LanguageClient = {
    get definition() {
      return definition;
    },
    get state() {
      return state;
    },
    get message() {
      return message;
    },
    get capabilities() {
      return capabilities;
    },
    get encoding() {
      return encoding;
    },
    get serverInfo() {
      return serverInfo;
    },
    get watchers() {
      return [...registrations.values()]
        .filter((one) => one.method === "workspace/didChangeWatchedFiles")
        .flatMap(
          (one) =>
            (one.registerOptions as { watchers?: FileWatcher[] } | undefined)?.watchers ?? [],
        );
    },
    setState,
    onState(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },

    async start() {
      if (state === "starting" || state === "initializing" || state === "ready") return;
      const mine = ++generation;
      // A new process registers afresh, and reports its own work from the beginning.
      registrations.clear();
      endProgress();
      setState("starting");
      let opened: ServerChannel;
      try {
        opened = await transport.start(definition.id, root.path);
      } catch (error) {
        const text = String(error instanceof Error ? error.message : error);
        if (text.startsWith(NOT_INSTALLED))
          setState("unavailable", text.slice(NOT_INSTALLED.length).trim());
        else if (text.startsWith(NEEDS_APPROVAL))
          setState("approval", text.slice(NEEDS_APPROVAL.length).trim());
        else setState("failed", text);
        return;
      }
      if (mine !== generation) {
        void opened.stop();
        return;
      }
      channel = opened;
      let resolveClosed!: () => void;
      closed = new Promise((resolve) => (resolveClosed = resolve));
      const conn = createConnection(opened, {
        timeout: definition.requestTimeout,
        onMalformed: (text, reason) =>
          handlers.log(`Ignored a malformed message (${reason}): ${text.slice(0, 200)}`, "warning"),
      });
      connection = conn;
      wire(conn);
      opened.onClose((reason) => {
        resolveClosed();
        if (mine !== generation) return;
        connection = null;
        channel = null;
        endProgress();
        if (state === "stopping" || state === "stopped") setState("stopped");
        else setState("crashed", reason);
      });

      setState("initializing");
      try {
        const result = await conn.sendRequest<InitializeResult>("initialize", initializeParams(), {
          timeout: definition.startupTimeout,
        });
        if (mine !== generation) return;
        capabilities = result?.capabilities ?? {};
        serverInfo = result?.serverInfo;
        encoding = encodingOf(capabilities.positionEncoding);
        conn.sendNotification("initialized", {});
        if (definition.settings)
          conn.sendNotification("workspace/didChangeConfiguration", {
            settings: definition.settings,
          });
        setState("ready");
      } catch (error) {
        if (mine !== generation) return;
        // It never came up: nothing to shut down politely. Its process ending now is this
        // decision, not a crash, so it is no longer listened to first.
        generation++;
        conn.close("initialization failed");
        connection = null;
        channel = null;
        void opened.stop();
        setState(
          "failed",
          `Initialization failed: ${error instanceof Error ? error.message : String(error)}`,
        );
      }
    },

    async stop() {
      const conn = connection;
      const open = channel;
      generation++;
      endProgress();
      if (!open) {
        if (state !== "unavailable" && state !== "disabled" && state !== "approval")
          setState("stopped");
        return;
      }
      setState("stopping");
      if (conn && !conn.isClosed()) {
        try {
          await conn.sendRequest("shutdown", undefined, { timeout: SHUTDOWN_TIMEOUT });
          conn.sendNotification("exit");
        } catch {
          // A server that does not answer shutdown is ended anyway.
        }
        await Promise.race([closed, new Promise((resolve) => setTimeout(resolve, EXIT_TIMEOUT))]);
        conn.close("stopped");
      }
      await open.stop();
      connection = null;
      channel = null;
      setState("stopped");
    },

    request<T>(method: string, params: unknown, options?: RequestOptions) {
      if (!connection || state !== "ready")
        return Promise.reject(new Error(`${definition.label} is not ready.`));
      return connection.sendRequest<T>(method, params, options);
    },

    notify(method: string, params: unknown) {
      if (connection && state === "ready") connection.sendNotification(method, params);
    },

    reconfigure(next) {
      definition = next;
    },

    notifyConfiguration() {
      if (connection && state === "ready")
        connection.sendNotification("workspace/didChangeConfiguration", {
          settings: definition.settings ?? {},
        });
    },
  };
  return client;
}

const SEMANTIC_TOKEN_TYPES = [
  "namespace",
  "type",
  "class",
  "enum",
  "interface",
  "struct",
  "typeParameter",
  "parameter",
  "variable",
  "property",
  "enumMember",
  "event",
  "function",
  "method",
  "macro",
  "keyword",
  "modifier",
  "comment",
  "string",
  "number",
  "regexp",
  "operator",
  "decorator",
];
const SEMANTIC_TOKEN_MODIFIERS = [
  "declaration",
  "definition",
  "readonly",
  "static",
  "deprecated",
  "abstract",
  "async",
  "modification",
  "documentation",
  "defaultLibrary",
];
const range = (count: number) => Array.from({ length: count }, (_, i) => i + 1);

/** What Yavin can do, as `initialize` tells a server. Every feature here is implemented. */
export const CLIENT_CAPABILITIES = {
  general: { positionEncodings: ["utf-16", "utf-8", "utf-32"] },
  workspace: {
    applyEdit: true,
    workspaceEdit: {
      documentChanges: true,
      resourceOperations: ["create", "rename", "delete"],
      failureHandling: "abort",
    },
    configuration: true,
    workspaceFolders: true,
    didChangeConfiguration: { dynamicRegistration: false },
    didChangeWatchedFiles: { dynamicRegistration: true, relativePatternSupport: true },
    symbol: { symbolKind: { valueSet: range(26) } },
    executeCommand: {},
    semanticTokens: { refreshSupport: true },
    inlayHint: { refreshSupport: true },
    codeLens: { refreshSupport: true },
  },
  textDocument: {
    synchronization: { dynamicRegistration: false, willSave: false, didSave: true },
    completion: {
      contextSupport: true,
      completionItem: {
        snippetSupport: true,
        commitCharactersSupport: true,
        documentationFormat: ["markdown", "plaintext"],
        deprecatedSupport: true,
        preselectSupport: true,
        insertReplaceSupport: true,
        labelDetailsSupport: true,
        tagSupport: { valueSet: [1] },
        resolveSupport: { properties: ["documentation", "detail", "additionalTextEdits"] },
      },
      completionItemKind: { valueSet: range(25) },
    },
    hover: { contentFormat: ["markdown", "plaintext"] },
    signatureHelp: {
      contextSupport: true,
      signatureInformation: {
        documentationFormat: ["markdown", "plaintext"],
        parameterInformation: { labelOffsetSupport: true },
        activeParameterSupport: true,
      },
    },
    declaration: { linkSupport: true },
    definition: { linkSupport: true },
    typeDefinition: { linkSupport: true },
    implementation: { linkSupport: true },
    references: {},
    callHierarchy: { dynamicRegistration: false },
    typeHierarchy: { dynamicRegistration: false },
    documentSymbol: {
      hierarchicalDocumentSymbolSupport: true,
      symbolKind: { valueSet: range(26) },
    },
    codeAction: {
      isPreferredSupport: true,
      disabledSupport: true,
      dataSupport: true,
      codeActionLiteralSupport: {
        codeActionKind: {
          valueSet: [
            "",
            "quickfix",
            "refactor",
            "refactor.extract",
            "refactor.inline",
            "refactor.rewrite",
            "source",
            "source.organizeImports",
            "source.fixAll",
          ],
        },
      },
    },
    codeLens: {},
    documentLink: { tooltipSupport: true },
    formatting: {},
    rangeFormatting: {},
    onTypeFormatting: {},
    rename: { prepareSupport: true },
    publishDiagnostics: {
      relatedInformation: true,
      versionSupport: true,
      tagSupport: { valueSet: [1, 2] },
      codeDescriptionSupport: true,
      dataSupport: true,
    },
    semanticTokens: {
      requests: { full: { delta: true }, range: false },
      tokenTypes: SEMANTIC_TOKEN_TYPES,
      tokenModifiers: SEMANTIC_TOKEN_MODIFIERS,
      formats: ["relative"],
      overlappingTokenSupport: false,
      multilineTokenSupport: false,
    },
    inlayHint: {},
  },
  window: { workDoneProgress: true, showMessage: {} },
};
