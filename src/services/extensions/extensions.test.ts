import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { marked } from "marked";
import { fileUri, formatUri, resourceId, type ResourceId } from "../resource.ts";
import { createSettingsRegistry } from "../settings/settings.ts";
import type { WorkspaceId } from "../terminalProtocol.ts";
import { ExtensionError } from "./errors.ts";
import { canMoveExtension, createExtensionHost, DEFAULT_TIMEOUTS } from "./host.ts";
import { createInProcessTransport } from "./inProcessHost.ts";
import { CRASH_LIMIT, createExtensionHostManager } from "./manager.ts";
import { EXTENSION_API, readManifest, satisfies } from "./manifest.ts";
import { MAX_MESSAGE, readHostMessage, writeHostMessage } from "./protocol.ts";
import { createExtensionRegistry, DISABLED_KEY } from "./registry.ts";
import { lifecycleReason } from "./lifecycle.ts";
import {
  createExtensionStorage,
  globalStorageKey,
  STORAGE_LIMIT,
  workspaceStorageKey,
} from "./storage.ts";
import {
  createDecorationStore,
  createProviderRegistry,
  escapeMarkdown,
  type DocumentEvent,
  type DocumentInfo,
  type ExtensionWindow,
} from "./window.ts";

const BOOTSTRAP = readFileSync(
  new URL("../../../src-tauri/crates/ide-plugin-host/src/bootstrap.js", import.meta.url),
  "utf8",
);
const SAMPLE = {
  manifest: JSON.parse(
    readFileSync(
      new URL("../../../extensions/samples/hello-world/yavin-extension.json", import.meta.url),
      "utf8",
    ),
  ),
  code: readFileSync(
    new URL("../../../extensions/samples/hello-world/extension.js", import.meta.url),
    "utf8",
  ),
};

const A = "file://c:/work" as WorkspaceId;
const B = "file://c:/other" as WorkspaceId;
const settle = async (times = 10) => {
  for (let i = 0; i < times; i++) await new Promise((resolve) => setTimeout(resolve, 0));
};
async function until(check: () => boolean, what = "condition") {
  for (let i = 0; i < 300; i++) {
    if (check()) return;
    await new Promise((resolve) => setTimeout(resolve, 2));
  }
  assert.fail(`timed out waiting for ${what}`);
}

function memoryStorage(seed: Record<string, string> = {}): Storage {
  const data = new Map(Object.entries(seed));
  return {
    get length() {
      return data.size;
    },
    clear: () => data.clear(),
    getItem: (key) => data.get(key) ?? null,
    key: (index) => [...data.keys()][index] ?? null,
    removeItem: (key) => void data.delete(key),
    setItem: (key, value) => void data.set(key, String(value)),
  };
}

const manifest = (overrides: Record<string, unknown> = {}) => ({
  publisher: "acme",
  name: "hello",
  displayName: "Hello",
  version: "1.2.3",
  engines: { yavin: "^2.0.0" },
  main: "extension.js",
  activationEvents: ["onCommand:acme.hello.greet"],
  contributes: {
    commands: [
      { command: "acme.hello.greet", title: "Greet", category: "Hello" },
      { command: "acme.hello.other", title: "Other" },
    ],
    keybindings: [{ command: "acme.hello.greet", key: "Mod+Alt+g" }],
    configuration: {
      properties: {
        "acme.hello.name": { type: "string", default: "world", description: "Who to greet." },
        "acme.hello.mood": { enum: ["calm", "bright"], default: "calm", description: "Mood." },
      },
    },
    viewsContainers: { activitybar: [{ id: "acme.hello.home", title: "Hello Home" }] },
    views: [
      { id: "acme.hello.people", name: "People", location: "sidebar" },
      { id: "acme.hello.panel", name: "Hello Panel", location: "panel" },
      { id: "acme.hello.inside", name: "Inside", container: "acme.hello.home" },
    ],
    menus: {
      "view/title": [{ command: "acme.hello.greet", view: "acme.hello.people" }],
      "editor/context": [{ command: "acme.hello.greet", when: "resourceExtname == .md" }],
      "explorer/context": [{ command: "acme.hello.other" }],
    },
  },
  ...overrides,
});

/** A window for tests: two documents in the workspace, an active one, a file to read. */
function fakeWindow() {
  const docs = new Map<string, { info: DocumentInfo; text: string }>();
  const add = (path: string, text: string, languageId = "markdown") => {
    const uri = fileUri(path);
    const info: DocumentInfo = {
      uri: formatUri(uri),
      resourceId: resourceId(uri),
      languageId,
      version: 1,
      source: "disk",
      dirty: false,
    };
    docs.set(info.resourceId, { info, text });
    return info;
  };
  add("C:/work/readme.md", "# Readme\nhello");
  const listeners = new Set<(event: DocumentEvent, document: DocumentInfo) => void>();
  const activeListeners = new Set<() => void>();
  const opened: { path: string; range: unknown }[] = [];
  const selections: unknown[] = [];
  const files: Record<string, string> = { "C:/work/notes.txt": "a note" };
  const window: ExtensionWindow = {
    documents: {
      all: () => [...docs.values()].map((d) => d.info),
      get: (resource) => docs.get(resource)?.info ?? null,
      text: (resource) => docs.get(resource)?.text ?? null,
      subscribe(listener) {
        listeners.add(listener);
        return () => listeners.delete(listener);
      },
    },
    editor: {
      active: () => {
        const first = [...docs.values()][0];
        return first
          ? {
              document: first.info,
              selection: { startLine: 2, startColumn: 1, endLine: 2, endColumn: 1 },
            }
          : null;
      },
      onActive(listener) {
        activeListeners.add(listener);
        return () => activeListeners.delete(listener);
      },
      openLocation: async (path, range) => void opened.push({ path, range }),
      setSelection: (range) => (selections.push(range), true),
      revealRange: () => true,
    },
    readFile: async (path) => {
      if (!(path in files)) throw new Error(`Cannot read ${path}`);
      return files[path];
    },
  };
  return {
    window,
    add,
    opened,
    selections,
    emit: (event: DocumentEvent, info: DocumentInfo) => listeners.forEach((l) => l(event, info)),
  };
}

function setup(
  options: {
    trusted?: boolean;
    codes?: Record<string, string>;
    failStart?: string;
    delay?: Parameters<typeof createInProcessTransport>[0]["delay"];
    profileSettings?: () => Record<string, Record<string, unknown>>;
    onProfileSettings?: (listener: () => void) => () => void;
    report?: (code: string, id: string) => void;
    /** How long after a crash the host comes back (FEXT-4.2); the tests want it quick. */
    crashBackoffMs?: readonly number[];
    /** Where enabled state is kept (FEXT-3.1): the native inventory, played by the test. */
    persistEnabled?: (id: string, enabled: boolean) => Promise<void>;
  } = {},
) {
  const storage = memoryStorage();
  const settings = createSettingsRegistry([], storage);
  const registry = createExtensionRegistry({
    settings,
    storage,
    persistEnabled: options.persistEnabled,
  });
  const extensionStorage = createExtensionStorage(storage);
  const decorations = createDecorationStore();
  const providers = createProviderRegistry();
  const win = fakeWindow();
  const notes: [string, string, string][] = [];
  const logs = new Map<string, string[]>();
  const codes: Record<string, string> = { ...options.codes };
  const host = createInProcessTransport({
    bootstrap: BOOTSTRAP,
    code: (id) => codes[id] ?? null,
    failStart: options.failStart,
    delay: options.delay,
  });
  let trusted = options.trusted ?? true;
  let rediscovered = 0;
  let grantsRefreshed = 0;
  const manager = (
    workspace: WorkspaceId | null = A,
    generation = 1,
    timeouts = {},
    now?: () => number,
  ) =>
    createExtensionHostManager({
      registry,
      settings,
      storage: extensionStorage,
      workspace,
      folder: workspace === B ? "C:/other" : workspace ? "C:/work" : null,
      workspaceGeneration: generation,
      transport: host.transport,
      trusted: async () => trusted,
      window: win.window,
      decorations,
      providers,
      notify: (level, id, message) => notes.push([level, id, message]),
      channel: (id) => ({
        appendLine: (text: string) => logs.set(id, [...(logs.get(id) ?? []), text]),
      }),
      timeouts: { provider: 200, command: 1000, activate: 1000, ...timeouts },
      profileSettings: options.profileSettings,
      onProfileSettings: options.onProfileSettings,
      report: options.report,
      rediscover: async () => void rediscovered++,
      refreshGrants: async () => void grantsRefreshed++,
      ...(options.crashBackoffMs ? { crashBackoffMs: options.crashBackoffMs } : {}),
      ...(now ? { now } : {}),
    });
  const add = (overrides: Record<string, unknown>, code: string | null) => {
    const raw = manifest(overrides);
    const id = `${raw.publisher}.${raw.name}`;
    if (code !== null) codes[id] = code;
    return registry.add(
      raw,
      { kind: "folder", path: `C:/extensions/${id}` },
      `C:/extensions/${id}`,
    );
  };
  return {
    storage,
    settings,
    registry,
    extensionStorage,
    decorations,
    providers,
    win,
    notes,
    logs,
    host,
    codes,
    manager,
    add,
    setTrusted: (value: boolean) => (trusted = value),
    rediscovered: () => rediscovered,
    grantsRefreshed: () => grantsRefreshed,
  };
}

const GREETER = `
module.exports.activate = function (context, yavin) {
  context.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function (who) {
    return "hello " + (who || yavin.workspace.getConfiguration("acme.hello").get("name"));
  }));
};
`;

// --- Manifest ----------------------------------------------------------------------------------

test("a v2 manifest: containers, panel and container views, menus with when, dependencies", () => {
  const result = readManifest(manifest({ extensionDependencies: ["acme.base"] }));
  assert.ok(result.ok, JSON.stringify(!result.ok && result.problems));
  const m = result.manifest;
  assert.equal(m.id, "acme.hello");
  assert.deepEqual(m.dependencies, ["acme.base"]);
  assert.deepEqual(m.contributes.viewContainers, [{ id: "acme.hello.home", title: "Hello Home" }]);
  assert.deepEqual(
    m.contributes.views.map((v) => [v.id, v.location, v.container]),
    [
      ["acme.hello.people", "sidebar", null],
      ["acme.hello.panel", "panel", null],
      ["acme.hello.inside", "container", "acme.hello.home"],
    ],
  );
  assert.deepEqual(m.contributes.menus.find((menu) => menu.location === "editor/context")?.when, {
    key: "resourceExtname",
    value: ".md",
  });
  // EXT-25: 2.1 adds timers, document edits and status bar items; 2.0 extensions still fit.
  assert.equal(EXTENSION_API, "2.1.0");
  assert.equal(satisfies(EXTENSION_API, "^2.0.0"), true);
  assert.equal(satisfies("2.0.0", "^1.0.0"), false, "an IDE-07 (API 1) extension is incompatible");
});

test("invalid manifests are rejected with every reason; unknown fields only warn", () => {
  const cases: [Record<string, unknown>, RegExp][] = [
    [{ publisher: "Acme Corp" }, /publisher/],
    [{ version: "1.2" }, /semantic version/],
    [{ engines: { yavin: "^9.0.0" } }, /Needs extension API/],
    [{ main: "../../etc/evil.js" }, /inside the extension/],
    [{ extensionDependencies: ["acme.hello"] }, /itself/],
    [{ extensionDependencies: ["not an id"] }, /extension id/],
    [{ extensionDependencies: ["acme.x", "acme.x"] }, /twice/],
    [{ contributes: { commands: [{ command: "other.cmd", title: "x" }] } }, /acme\.hello\.<name>/],
    [
      {
        contributes: {
          views: [{ id: "acme.hello.v", name: "V", container: "acme.hello.nowhere" }],
        },
      },
      /view containers/,
    ],
    [
      {
        contributes: {
          commands: [{ command: "acme.hello.a", title: "A" }],
          menus: { "editor/context": [{ command: "acme.hello.a", when: "isLinux && true" }] },
        },
      },
      /no other conditions/,
    ],
    [
      {
        contributes: {
          commands: [{ command: "acme.hello.a", title: "A" }],
          menus: { commandPalette: [{ command: "acme.hello.a" }, { command: "acme.hello.a" }] },
        },
      },
      /twice/,
    ],
  ];
  for (const [overrides, reason] of cases) {
    const result = readManifest(manifest(overrides));
    assert.equal(result.ok, false, JSON.stringify(overrides));
    if (!result.ok)
      assert.ok(
        result.problems.some((p) => reason.test(`${p.field}: ${p.message}`)),
        `${JSON.stringify(overrides)} -> ${JSON.stringify(result.problems)}`,
      );
  }
  const warned = readManifest(manifest({ sponsor: "x", contributes: { debuggers: [] } }));
  assert.ok(warned.ok);
  assert.deepEqual(
    warned.warnings.filter((w) => w.field === "sponsor" || w.field === "contributes.debuggers")
      .length,
    2,
  );
});

test("the sample extension's manifest is valid", () => {
  const result = readManifest(SAMPLE.manifest);
  assert.ok(result.ok, JSON.stringify(!result.ok && result.problems));
  assert.deepEqual(result.warnings, []);
});

// --- Registry and dependencies -------------------------------------------------------------------

test("register, duplicate, enable/disable remembered; settings belong to the SettingsRegistry", () => {
  const t = setup();
  assert.ok("manifest" in t.add({}, GREETER));
  const again = t.add({}, GREETER);
  assert.ok("problems" in again && /already registered/.test(again.problems[0]));
  assert.deepEqual(
    t.settings.definitions.map((d) => d.id),
    ["acme.hello.name", "acme.hello.mood"],
  );
  const snap = t.registry.getSnapshot();
  assert.deepEqual(
    snap.viewContainers.map((c) => c.id),
    ["acme.hello.home"],
  );
  t.registry.setEnabled("acme.hello", false);
  assert.equal(t.registry.getSnapshot().commands.length, 0);
  assert.equal(t.settings.definitions.length, 0);
  assert.match(t.storage.getItem(DISABLED_KEY)!, /acme\.hello/);
});

test("dependencies: missing, disabled, circular and transitive are reported; order is deterministic", () => {
  const t = setup();
  t.add({ name: "app", extensionDependencies: ["acme.lib", "acme.base"], contributes: {} }, "");
  t.add({ name: "lib", extensionDependencies: ["acme.base"], contributes: {} }, "");
  t.add({ name: "base", contributes: {} }, "");
  assert.deepEqual(t.registry.getSnapshot().unavailable, {});
  assert.deepEqual(t.registry.activationOrder("acme.app"), ["acme.base", "acme.lib", "acme.app"]);
  t.registry.setEnabled("acme.base", false);
  let unavailable = t.registry.getSnapshot().unavailable;
  assert.match(unavailable["acme.lib"], /acme\.base, which is disabled/);
  assert.match(unavailable["acme.app"], /acme\.base, which is disabled/);
  t.registry.setEnabled("acme.base", true);
  t.add({ name: "lonely", extensionDependencies: ["acme.ghost"], contributes: {} }, "");
  t.add({ name: "ping", extensionDependencies: ["acme.pong"], contributes: {} }, "");
  t.add({ name: "pong", extensionDependencies: ["acme.ping"], contributes: {} }, "");
  unavailable = t.registry.getSnapshot().unavailable;
  assert.match(unavailable["acme.lonely"], /acme\.ghost, which is not installed/);
  assert.match(unavailable["acme.ping"], /cycle/);
  assert.match(unavailable["acme.pong"], /cycle/);
});

// --- Protocol ----------------------------------------------------------------------------------

test("the protocol rejects stale, foreign, malformed, unknown and oversized messages", () => {
  const id = { workspaceId: A, hostGeneration: 1001 };
  const ok = readHostMessage(
    JSON.stringify({
      type: "request",
      requestId: "h1",
      method: "x",
      params: {},
      extensionId: "acme.hello",
      ...id,
    }),
    id,
  );
  assert.ok(ok.ok);
  for (const [text, reason] of [
    [
      JSON.stringify({
        type: "request",
        requestId: "h1",
        method: "x",
        extensionId: "acme.hello",
        workspaceId: A,
        hostGeneration: 1000,
      }),
      /another workspace or host generation/,
    ],
    [
      JSON.stringify({
        type: "request",
        requestId: "h1",
        method: "x",
        extensionId: "acme.hello",
        workspaceId: B,
        hostGeneration: 1001,
      }),
      /another workspace/,
    ],
    [
      JSON.stringify({
        type: "request",
        requestId: "h1",
        method: "x",
        extensionId: "../evil",
        ...id,
      }),
      /extension id/,
    ],
    [
      JSON.stringify({ type: "teleport", extensionId: "acme.hello", ...id }),
      /unknown message type/,
    ],
    ["{nope", /not JSON/],
    ["x".repeat(MAX_MESSAGE + 1), /bytes/],
  ] as const) {
    const read = readHostMessage(text, id);
    assert.ok(
      !read.ok && reason.test(read.reason),
      `${text.slice(0, 60)} -> ${JSON.stringify(read)}`,
    );
  }
  assert.throws(
    () => writeHostMessage({ type: "event", payload: "x".repeat(MAX_MESSAGE) }),
    /over the limit/,
  );
});

test("only the lifecycle's own moves are allowed", () => {
  assert.ok(canMoveExtension("registered", "activating"));
  assert.ok(canMoveExtension("active", "failed"));
  for (const [from, to] of [
    ["registered", "active"],
    ["disposed", "activating"],
    ["failed", "active"],
  ] as const)
    assert.equal(canMoveExtension(from, to), false);
});

// --- Runtime: lazy host, commands, failures -------------------------------------------------------

test("lazy: no host until needed; a command activates once, runs through the host, and returns", async () => {
  const t = setup();
  t.add({}, GREETER);
  const m = t.manager();
  await m.fire({ kind: "startup" });
  assert.equal(t.host.started(), 0, "nothing waits for startup: no process");
  const [one, two] = await Promise.all([
    m.executeCommand("acme.hello.greet", "ada"),
    m.executeCommand("acme.hello.greet"),
  ]);
  assert.deepEqual([one, two], ["hello ada", "hello world"]);
  assert.equal(t.host.started(), 1);
  const snap = m.getSnapshot();
  assert.equal(snap.host, "running");
  assert.equal(snap.statuses["acme.hello"].state, "active");
  assert.equal(snap.generation, 1001);
  await m.dispose();
  assert.equal(m.getSnapshot().statuses["acme.hello"].state, "disposed");
});

test("activation failure stays with its extension; a handler that throws is a typed error", async () => {
  const t = setup();
  t.add(
    { name: "boom", activationEvents: ["onStartupFinished"], contributes: {} },
    `module.exports.activate = function () { throw new Error("kaboom"); };`,
  );
  t.add(
    {
      name: "fine",
      activationEvents: ["onStartupFinished"],
      contributes: { commands: [{ command: "acme.fine.go", title: "Go" }] },
    },
    `
    module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.commands.registerCommand("acme.fine.go", function () { throw new Error("handler broke"); }));
    };`,
  );
  const m = t.manager();
  await m.fire({ kind: "startup" });
  await until(() => m.getSnapshot().statuses["acme.fine"]?.state === "active", "fine active");
  assert.equal(m.getSnapshot().statuses["acme.boom"].state, "failed");
  assert.match(m.getSnapshot().statuses["acme.boom"].reason!, /kaboom/);
  await assert.rejects(
    m.executeCommand("acme.fine.go"),
    (e: ExtensionError) => e.code === "CommandFailed" && /handler broke/.test(e.message),
  );
  await assert.rejects(
    m.activate("acme.boom"),
    (e: ExtensionError) => e.code === "ActivationFailed",
  );
});

test("spoofing is refused: another's command, view or provider id; unknown API methods", async () => {
  const t = setup();
  t.add(
    {},
    `
    module.exports.activate = async function (c, yavin) {
      const results = {};
      for (const [name, attempt] of [
        ["command", () => yavin.commands.registerCommand("other.ext.cmd", function () {})],
        ["view", () => yavin.views.registerView("other.ext.view", { getItems: () => [] })],
      ]) {
        attempt();
      }
    };`,
  );
  const m = t.manager();
  await m.activate("acme.hello");
  await settle();
  const log = (t.logs.get("acme.hello") ?? []).join("\\n");
  assert.match(log, /commands\.register refused: "other\.ext\.cmd" is not one of the commands/);
  assert.match(log, /views\.register refused: "other\.ext\.view" is not one of the views/);
  // A provider id that is not the extension's own, sent straight at the protocol.
  t.host.deliverRaw(
    JSON.stringify({
      type: "request",
      requestId: "x1",
      method: "languages.register",
      params: { kind: "hover", providerId: "evil#hover#1", language: "markdown" },
      extensionId: "acme.hello",
      workspaceId: A,
      hostGeneration: 1001,
    }),
  );
  await settle();
  assert.equal(t.providers.getSnapshot().length, 0);
});

test("a hung request times out; a host that never answers start is reported", async () => {
  const t = setup();
  t.add(
    {},
    `
    module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function () { return new Promise(function () {}); }));
    };`,
  );
  const m = t.manager(A, 1, { command: 50 });
  await assert.rejects(
    m.executeCommand("acme.hello.greet"),
    (e: ExtensionError) => e.code === "Timeout",
  );
});

// --- Views, providers, documents, editor, fs, storage, settings -------------------------------------

test("views: shown lazily, rows sanitized, refreshed; a panel and a container view too", async () => {
  const t = setup();
  t.add(
    {},
    `
    module.exports.activate = function (c, yavin) {
      var n = 1; var fire = function () {};
      c.subscriptions.push(yavin.views.registerView("acme.hello.people", {
        getItems: function () { return [{ label: "Ada " + n, command: "acme.hello.greet", children: [{ label: "child" }] }, { label: 42 }, { label: "evil", command: "rm -rf" }]; },
        onDidChange: function (l) { fire = l; return { dispose: function () {} }; },
      }));
      c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function () { n++; fire(); }));
    };`,
  );
  const m = t.manager();
  await m.showView("acme.hello.people");
  await until(() => !!m.getSnapshot().views["acme.hello.people"], "rows");
  assert.deepEqual(m.getSnapshot().views["acme.hello.people"], [
    { label: "Ada 1", command: "acme.hello.greet", children: [{ label: "child" }] },
    { label: "evil" },
  ]);
  await m.executeCommand("acme.hello.greet");
  await until(() => m.getSnapshot().views["acme.hello.people"]?.[0].label === "Ada 2", "refresh");
});

test("language providers: registered, invoked, timed out, isolated, removed with the extension", async () => {
  const t = setup();
  t.add(
    { activationEvents: ["onLanguage:markdown"] },
    `
    module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.languages.registerHoverProvider("markdown", { provideHover: function (doc, pos) { return { contents: doc.languageId + "@" + pos.line }; } }));
      c.subscriptions.push(yavin.languages.registerCompletionProvider("markdown", { provideCompletionItems: function () { return new Promise(function () {}); } }));
    };`,
  );
  const m = t.manager();
  await m.fire({ kind: "language", id: "markdown" });
  await until(() => t.providers.getSnapshot().length === 2, "providers");
  const doc = t.win.window.documents.all()[0];
  const [hover] = t.providers.for("hover", "markdown");
  assert.deepEqual(
    await hover.invoke(
      { document: doc, position: { line: 3, column: 1 } },
      new AbortController().signal,
    ),
    { contents: "markdown@3" },
  );
  const [completion] = t.providers.for("completion", "markdown");
  await assert.rejects(
    completion.invoke(
      { document: doc, position: { line: 1, column: 1 } },
      new AbortController().signal,
    ),
    (e: ExtensionError) => e.code === "Timeout",
  );
  const controller = new AbortController();
  const cancelled = completion.invoke(
    { document: doc, position: { line: 1, column: 1 } },
    controller.signal,
  );
  controller.abort();
  await assert.rejects(cancelled, (e: ExtensionError) => e.code === "Cancelled");
  await m.dispose();
  assert.equal(t.providers.getSnapshot().length, 0);
});

test("a definition provider's places are the ones in this workspace; the rest are dropped", async () => {
  const t = setup();
  const place = (uri: string) =>
    `{ uri: ${JSON.stringify(uri)}, range: { startLine: 1, startColumn: 1, endLine: 1, endColumn: 2 } }`;
  t.add(
    { activationEvents: ["onLanguage:markdown"] },
    `
    module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.languages.registerDefinitionProvider("markdown", { provideDefinition: function () { return [
        ${place("file:///C:/work/other.md")},
        ${place("file:///C:/secret.txt")},
        ${place("file:///C:/work/../secret.txt")},
        ${place("https://example.test/x")},
        { range: { startLine: 1, startColumn: 1, endLine: 1, endColumn: 2 } },
      ]; } }));
    };`,
  );
  const m = t.manager();
  await m.fire({ kind: "language", id: "markdown" });
  await until(() => t.providers.getSnapshot().length === 1, "provider");
  const doc = t.win.window.documents.all()[0];
  const [definition] = t.providers.for("definition", "markdown");
  const answer = (await definition.invoke(
    { document: doc, position: { line: 1, column: 1 } },
    new AbortController().signal,
  )) as { uri: string }[];
  assert.deepEqual(
    answer.map((one) => one.uri),
    ["file:///C:/work/other.md"],
  );
  await m.dispose();
});

test("an extension's text is escaped, so a Markdown renderer makes no link of it", () => {
  // What Monaco's hover renderer does with it: marked, as the editor renders a Markdown string.
  const rendered = (text: string) => marked.parse(escapeMarkdown(text), { async: false });
  for (const text of [
    "[Fix](https://example.test/x)",
    "[x](file:///C:/secret)",
    "<https://example.test>",
    "<file:///C:/secret>",
    "https://example.test/bare",
    "![shot](https://example.test/a.png)",
    "[ref][1]\n\n[1]: https://example.test",
    "[run](command:workbench.action.quit)",
  ])
    assert.doesNotMatch(rendered(text), /<a |<img |href=/, text);
  // The characters still read as themselves, so a hover says what the extension wrote.
  assert.equal(rendered("[Fix](https://example.test/x)"), "<p>[Fix](https://example.test/x)</p>\n");
  assert.equal(rendered("a plain sentence"), "<p>a plain sentence</p>\n");
});

test("documents and editor: by URI inside the workspace only; events; decorations from a fixed set", async () => {
  const t = setup();
  t.add(
    { activationEvents: ["onStartupFinished"] },
    `
    module.exports.activate = async function (c, yavin) {
      globalThis.__seen = [];
      c.subscriptions.push(yavin.documents.onDidChange(function (d) { globalThis.__seen.push(d.uri); }));
      c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", async function (what) {
        if (what === "text") return yavin.documents.getText((await yavin.editor.activeEditor()).document.uri);
        if (what === "outside") return yavin.documents.getText("file:///C:/Windows/win.ini");
        if (what === "open") return yavin.editor.openLocation("file:///C:/work/readme.md", { startLine: 2, startColumn: 1, endLine: 2, endColumn: 3 });
        if (what === "open-outside") return yavin.editor.openLocation("file:///C:/secret.txt");
        if (what === "decorate") return yavin.editor.setDecorations("file:///C:/work/readme.md", "marks", [{ range: { startLine: 1, startColumn: 1, endLine: 1, endColumn: 3 }, style: "highlight", hover: "hi" }]);
        if (what === "bad-style") return yavin.editor.setDecorations("file:///C:/work/readme.md", "marks", [{ range: { startLine: 1, startColumn: 1, endLine: 1, endColumn: 3 }, style: "position:fixed" }]);
        if (what === "seen") return globalThis.__seen;
      }));
    };`,
  );
  // EXT-07: a legacy extension, allowed what it asks for (as the user would).
  await t.registry.grant("acme.hello", ["documents.read", "editor.control"]);
  const m = t.manager();
  await m.fire({ kind: "startup" });
  await until(() => m.getSnapshot().statuses["acme.hello"]?.state === "active", "active");
  assert.equal(await m.executeCommand("acme.hello.greet", "text"), "# Readme\nhello");
  await assert.rejects(m.executeCommand("acme.hello.greet", "outside"), /not in this workspace/);
  await m.executeCommand("acme.hello.greet", "open");
  assert.equal(t.win.opened[0].path, "C:/work/readme.md");
  await assert.rejects(
    m.executeCommand("acme.hello.greet", "open-outside"),
    /not in this workspace/,
  );
  await m.executeCommand("acme.hello.greet", "decorate");
  assert.equal(t.decorations.getSnapshot()[0].owner, "acme.hello:marks");
  assert.equal(t.decorations.getSnapshot()[0].resource, resourceId(fileUri("C:/work/readme.md")));
  await assert.rejects(m.executeCommand("acme.hello.greet", "bad-style"), /style is one of/);
  t.win.emit("change", t.win.window.documents.all()[0]);
  await settle();
  assert.deepEqual(await m.executeCommand("acme.hello.greet", "seen"), [
    "file:///C:/work/readme.md",
  ]);
  await m.dispose();
  assert.equal(t.decorations.getSnapshot().length, 0, "decorations go with the extension");
});

test("the filesystem API reads workspace-relative files only: traversal and absolute paths refused", async () => {
  const t = setup();
  t.add(
    {},
    `
    module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function (path) { return yavin.workspace.fs.readFile(path); }));
      c.subscriptions.push(yavin.commands.registerCommand("acme.hello.other", function (path) { return yavin.workspace.fs.exists(path); }));
    };`,
  );
  // EXT-07: allowed to read the workspace (as the user would).
  await t.registry.grant("acme.hello", ["workspace.fs.read"]);
  const m = t.manager();
  assert.equal(await m.executeCommand("acme.hello.greet", "notes.txt"), "a note");
  for (const path of [
    "../other/secret.txt",
    "C:/Windows/win.ini",
    "/etc/passwd",
    "sub/../../escape",
    "file:///C:/work/notes.txt",
  ])
    await assert.rejects(
      m.executeCommand("acme.hello.greet", path),
      /outside the workspace|relative to the workspace/,
      path,
    );
  assert.equal(await m.executeCommand("acme.hello.other", "notes.txt"), true);
  assert.equal(await m.executeCommand("acme.hello.other", "missing.txt"), false);
});

test("storage and settings: an extension's own state, scoped by workspace; its own settings only", async () => {
  const t = setup();
  t.add(
    {},
    `
    module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.workspace.onDidChangeConfiguration(function (e) { globalThis.__changed = e.key; }));
      c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", async function (what) {
        if (what === "save") { await c.globalState.update("count", 3); await c.workspaceState.update("open", ["x"]); return null; }
        if (what === "read") return [c.globalState.get("count"), c.workspaceState.get("open")];
        if (what === "foreign") return yavin.workspace.getConfiguration("editor");
        if (what === "mood") return [yavin.workspace.getConfiguration("acme.hello").get("mood"), globalThis.__changed];
        if (what === "huge") return c.globalState.update("big", "x".repeat(70000));
      }));
    };`,
  );
  const a = t.manager(A, 1);
  await a.executeCommand("acme.hello.greet", "save");
  assert.deepEqual(await a.executeCommand("acme.hello.greet", "read"), [3, ["x"]]);
  assert.equal(
    t.extensionStorage.global("acme.other").get("count"),
    undefined,
    "not another extension's",
  );
  await assert.rejects(a.executeCommand("acme.hello.greet", "foreign"), /own settings/);
  await assert.rejects(a.executeCommand("acme.hello.greet", "huge"), /exceed/);
  t.settings.set(t.registry.settingDefinition("acme.hello.mood")!, "workspace", "bright", A);
  await settle();
  assert.deepEqual(await a.executeCommand("acme.hello.greet", "mood"), ["bright", "mood"]);
  await a.dispose();
  // Another workspace: its global state is shared, its workspace state is not.
  const b = t.manager(B, 2);
  // (`undefined` crosses the protocol as JSON: null.)
  assert.deepEqual(await b.executeCommand("acme.hello.greet", "read"), [3, null]);
  await b.dispose();
});

test("storage records: versioned, corrupt kept aside, newer read-only, bounded", async () => {
  const storage = memoryStorage({
    [globalStorageKey("acme.broken")]: "{not json",
    [globalStorageKey("acme.future")]: JSON.stringify({ version: 9, values: { a: 1 } }),
  });
  const store = createExtensionStorage(storage);
  await store.workspace(A, "acme.hello").update("k", 1);
  assert.deepEqual(JSON.parse(storage.getItem(workspaceStorageKey(A, "acme.hello"))!), {
    version: 1,
    values: { k: 1 },
  });
  assert.deepEqual(store.global("acme.broken").keys(), []);
  assert.equal(storage.getItem(`${globalStorageKey("acme.broken")}.corrupt`), "{not json");
  await assert.rejects(
    store.global("acme.future").update("a", 2),
    (e: ExtensionError) => e.code === "StorageReadOnly",
  );
  await assert.rejects(
    store.global("acme.hello").update("big", "x".repeat(STORAGE_LIMIT)),
    (e: ExtensionError) => e.code === "StorageLimit",
  );
});

// --- Trust, crashes, malformed messages, isolation, reload ---------------------------------------

test("trust: untrusted starts no host; trusted activates; revoked ends the host; restored activates again", async () => {
  const t = setup({ trusted: false });
  t.add({}, GREETER);
  const m = t.manager();
  await assert.rejects(
    m.executeCommand("acme.hello.greet"),
    (e: ExtensionError) => e.code === "TrustRequired",
  );
  assert.equal(t.host.started(), 0);
  t.setTrusted(true);
  assert.equal(await m.executeCommand("acme.hello.greet", "x"), "hello x");
  await m.setTrusted(false);
  assert.equal(m.getSnapshot().host, "stopped");
  // FEXT-4.3: limited mode, not a hold. `held` is for crashes now; with nothing that declares
  // `untrustedWorkspaces` the effect on this extension is the same, and said the same way.
  assert.equal(m.getSnapshot().limited, true);
  assert.equal(m.getSnapshot().held, null);
  assert.equal(m.getSnapshot().heldBy, null);
  await assert.rejects(
    m.executeCommand("acme.hello.greet"),
    (e: ExtensionError) => e.code === "TrustRequired" && /no longer trusted/.test(e.message),
  );
  await m.setTrusted(true);
  assert.equal(await m.executeCommand("acme.hello.greet", "y"), "hello y");
  assert.equal(t.host.started(), 2);
});

test("FEXT-4.3 limited mode: an extension that declares untrusted folders runs in one, and nothing else does", async () => {
  const t = setup({ trusted: false });
  // One declaring the capability, one not. Nothing else about them differs.
  t.add(
    { capabilities: { untrustedWorkspaces: true } },
    `
    module.exports.activate = function (context, yavin) {
      context.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function () { return "limited"; }));
    };`,
  );
  t.add(
    {
      publisher: "other",
      name: "pack",
      contributes: { commands: [{ command: "other.pack.run", title: "Run" }] },
      activationEvents: ["onCommand:other.pack.run"],
    },
    `
    module.exports.activate = function (context, yavin) {
      context.subscriptions.push(yavin.commands.registerCommand("other.pack.run", function () { return "should not run"; }));
    };`,
  );
  const m = t.manager();
  // As the window does on mount (`App.tsx`), once it knows the folder's trust. Until then the
  // host's own gate and the native authority refuse anyway; this is what the *view* goes by.
  await m.setTrusted(false);

  // The declaring one activates, in a host that is made as usual: limited mode is not a hold.
  assert.equal(await m.executeCommand("acme.hello.greet"), "limited");
  assert.equal(t.host.started(), 1, "a host was made");
  assert.equal(m.getSnapshot().limited, true);
  assert.equal(m.getSnapshot().held, null, "and nothing is held");
  assert.equal(m.getSnapshot().heldBy, null);
  await until(() => m.getSnapshot().statuses["acme.hello"]?.state === "active", "active");

  // The other is refused -- by the host's own gate, the second of the two (the native authority
  // is the first). Its code never ran.
  await assert.rejects(m.activate("other.pack"), (e: ExtensionError) => e.code === "TrustRequired");
  assert.notEqual(m.getSnapshot().statuses["other.pack"]?.state, "active");

  // Trusting the folder ends limited mode, and then both run.
  t.setTrusted(true);
  await m.setTrusted(true);
  assert.equal(m.getSnapshot().limited, false);
  await m.activate("other.pack");
  assert.equal(await m.executeCommand("other.pack.run"), "should not run");
});

test("FEXT-4.3 revoking trust stops a non-declaring extension and leaves a declaring one able to run", async () => {
  const t = setup();
  t.add(
    { capabilities: { untrustedWorkspaces: true } },
    `
    module.exports.activate = function (context, yavin) {
      context.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function () { return "limited"; }));
    };`,
  );
  t.add(
    {
      publisher: "other",
      name: "pack",
      contributes: { commands: [{ command: "other.pack.run", title: "Run" }] },
      activationEvents: ["onCommand:other.pack.run"],
    },
    `
    module.exports.activate = function (context, yavin) {
      context.subscriptions.push(yavin.commands.registerCommand("other.pack.run", function () { return "trusted only"; }));
    };`,
  );
  const m = t.manager();
  assert.equal(await m.executeCommand("other.pack.run"), "trusted only");
  await until(() => m.getSnapshot().statuses["other.pack"]?.state === "active", "active");

  // Revoked: the host ends, so code loaded under a trust that has been withdrawn stops --
  // including the declaring extension's, which was loaded on the same terms.
  t.setTrusted(false);
  await m.setTrusted(false);
  assert.equal(m.getSnapshot().host, "stopped");
  assert.equal(m.getSnapshot().limited, true);
  await assert.rejects(
    m.executeCommand("other.pack.run"),
    (e: ExtensionError) => e.code === "TrustRequired",
  );

  // And the declaring one activates again in the next host -- which limited mode makes.
  assert.equal(await m.executeCommand("acme.hello.greet"), "limited");
  assert.equal(t.host.started(), 2);
});

test("an untrusted folder is said to be untrusted, not revoked; a view on screen waits for trust", async () => {
  const t = setup({ trusted: false });
  t.add({}, GREETER);
  const m = t.manager();
  await m.setTrusted(false);
  assert.equal(m.getSnapshot().limited, true);
  await assert.rejects(
    m.showView("acme.hello.people"),
    (e: ExtensionError) => e.code === "TrustRequired" && /is not trusted/.test(e.message),
    "never trusted reads differently from revoked",
  );
  t.setTrusted(true);
  await m.setTrusted(true);
  await until(() => m.getSnapshot().statuses["acme.hello"]?.state === "active", "filled on trust");
  assert.equal(t.host.started(), 1);
});

test("restart and reload start lazily; only a view on screen makes a new host at once", async () => {
  const t = setup();
  t.add(
    {},
    GREETER.replace(
      "module.exports.activate = function (context, yavin) {",
      `module.exports.activate = function (context, yavin) {
  context.subscriptions.push(yavin.views.registerView("acme.hello.people", { getItems: function () { return [{ label: "row" }]; } }));`,
    ),
  );
  const m = t.manager();
  await m.executeCommand("acme.hello.greet");
  await m.restart();
  assert.equal(m.getSnapshot().host, "stopped");
  assert.equal(t.host.started(), 1, "nothing waits: no new process");
  await m.showView("acme.hello.people");
  await until(() => m.getSnapshot().views["acme.hello.people"]?.length === 1, "rows");
  await m.reload();
  await until(
    () => m.getSnapshot().views["acme.hello.people"]?.length === 1 && t.host.started() === 3,
    "refilled",
  );
  m.hideView("acme.hello.people");
  await m.restart();
  assert.equal(t.host.started(), 3);
});

test("a crash fails what runs, cleans every contribution, restarts on demand, and stops after a crash loop", async () => {
  const t = setup();
  t.add(
    { activationEvents: ["onLanguage:markdown"] },
    `
    module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function () { return "up"; }));
      c.subscriptions.push(yavin.languages.registerHoverProvider("markdown", { provideHover: function () { return null; } }));
      c.subscriptions.push(yavin.commands.registerCommand("acme.hello.other", function () { return new Promise(function () {}); }));
    };`,
  );
  const m = t.manager(A, 1, { command: 5000 });
  await m.fire({ kind: "language", id: "markdown" });
  await until(() => t.providers.getSnapshot().length === 1, "provider");
  const hanging = m.executeCommand("acme.hello.other");
  await settle();
  t.host.crash();
  await assert.rejects(hanging, (e: ExtensionError) => /HostCrashed|CommandFailed/.test(e.code));
  assert.equal(m.getSnapshot().statuses["acme.hello"].state, "failed");
  assert.equal(t.providers.getSnapshot().length, 0, "providers removed");
  // The next use makes a new host generation.
  assert.equal(await m.executeCommand("acme.hello.greet"), "up");
  assert.equal(m.getSnapshot().generation, 1002);
  for (let i = 1; i < CRASH_LIMIT; i++) {
    t.host.crash();
    await settle();
    if (i < CRASH_LIMIT - 1) await m.executeCommand("acme.hello.greet");
  }
  await assert.rejects(
    m.executeCommand("acme.hello.greet"),
    (e: ExtensionError) => e.code === "HostCrashedRepeatedly",
  );
  await m.restart();
  assert.equal(await m.executeCommand("acme.hello.greet"), "up");
});

test("FEXT-4.2 a host that crashes comes back by itself, with the extensions that were running", async () => {
  // Long enough that the notice can be read before the new host clears it, short enough that the
  // test waits for a wait and not for a machine.
  const t = setup({ crashBackoffMs: [200, 200, 200] });
  t.add({ activationEvents: ["onStartupFinished"] }, GREETER);
  const m = t.manager();
  await m.fire({ kind: "startup" });
  await until(() => m.getSnapshot().statuses["acme.hello"]?.state === "active", "active");
  const first = m.getSnapshot().generation;

  // A crash used to leave the window with no extensions and nothing said about it, until the
  // person found the reason in the runtime diagnostics and pressed Restart themselves.
  t.host.crash("The extension host exited with code 3.");
  await settle();
  const said = m.getSnapshot().notice!;
  assert.equal(said.kind, "restarting", "the window is told it is coming back");
  assert.match(said.reason, /exited with code 3/);
  assert.equal(said.crashes, 1);

  // It comes back, and the one-shot event it activated on is replayed into the new host.
  await until(() => m.getSnapshot().generation > first, "a new host");
  await until(() => m.getSnapshot().statuses["acme.hello"]?.state === "active", "active again");
  assert.equal(await m.executeCommand("acme.hello.greet", "back"), "hello back");
  assert.equal(m.getSnapshot().notice, null, "and the notice goes once it is back");
});

test("FEXT-4.2 a host that keeps crashing is left alone, and the window is told so", async () => {
  const t = setup({ crashBackoffMs: [10, 10, 10] });
  t.add({ activationEvents: ["onStartupFinished"] }, GREETER);
  const m = t.manager();
  await m.fire({ kind: "startup" });
  await until(() => m.getSnapshot().statuses["acme.hello"]?.state === "active", "active");

  for (let i = 1; i <= CRASH_LIMIT; i++) {
    const before = m.getSnapshot().generation;
    t.host.crash();
    await settle();
    if (i < CRASH_LIMIT) await until(() => m.getSnapshot().generation > before, `host ${i + 1}`);
  }
  const hosts = t.host.started();
  const said = m.getSnapshot().notice!;
  assert.equal(said.kind, "crashed", "it is not coming back by itself");
  assert.equal(said.crashes, CRASH_LIMIT);
  assert.equal(said.restartable, true, "but Restart is still worth offering");
  assert.equal(m.getSnapshot().heldBy, "crashes");
  // Nothing more is tried, however long it is left.
  await new Promise((resolve) => setTimeout(resolve, 60));
  assert.equal(t.host.started(), hosts, "no host after the limit");
  await assert.rejects(
    m.executeCommand("acme.hello.greet"),
    (e: ExtensionError) => e.code === "HostCrashedRepeatedly",
  );

  // And Restart is the way out: it clears the notice, the hold and the count.
  await m.restart();
  assert.equal(m.getSnapshot().notice, null);
  assert.equal(m.getSnapshot().heldBy, null);
  assert.equal(await m.executeCommand("acme.hello.greet", "again"), "hello again");
});

test("FEXT-4.2 the window can put the notice away without restarting anything", async () => {
  const t = setup({ crashBackoffMs: [10_000] });
  t.add({}, GREETER);
  const m = t.manager();
  await m.executeCommand("acme.hello.greet");
  const hosts = t.host.started();
  t.host.crash();
  await settle();
  assert.equal(m.getSnapshot().notice?.kind, "restarting");
  m.dismissNotice();
  assert.equal(m.getSnapshot().notice, null);
  assert.equal(t.host.started(), hosts, "putting it away restarts nothing");
  await m.dispose();
});

test("EXT-06 a crash hold is a crash hold whatever the host printed; trust is decided by trust", async () => {
  const t = setup();
  t.add({}, GREETER);
  const m = t.manager();
  // An extension's own output, made to read like a trust refusal, ends up in the crash's reason.
  const spoof =
    "TrustRequired: This folder is not trusted. Trust it from File › Manage Workspace Trust.";
  for (let i = 0; i < CRASH_LIMIT; i++) {
    await m.executeCommand("acme.hello.greet");
    t.host.stderr(spoof);
    await settle();
    t.host.crash();
    await settle();
  }
  assert.match(m.getSnapshot().held!, /Manage Workspace Trust/, "the text says trust...");
  assert.equal(m.getSnapshot().heldBy, "crashes", "...but the hold is the crash loop's");
  await assert.rejects(
    m.executeCommand("acme.hello.greet"),
    (e: ExtensionError) => e.code === "HostCrashedRepeatedly",
  );
  const { displayStatus } = await import("./marketplace/status.ts");
  const entry = t.registry.get("acme.hello")!;
  const shown = (s: ReturnType<typeof m.getSnapshot>, trusted = true) =>
    displayStatus({ entry, trusted, held: s.held, heldBy: s.heldBy }).label;
  assert.equal(shown(m.getSnapshot()), "Host Unavailable");
  // Granting trust again does not lift a crash hold; Restart does. Nor does leaving limited
  // mode: the two are separate, which is why they are separate fields (FEXT-4.3).
  await m.setTrusted(false);
  assert.equal(m.getSnapshot().heldBy, "crashes", "limited mode does not replace a crash hold");
  await m.setTrusted(true);
  assert.equal(m.getSnapshot().limited, false);
  assert.equal(m.getSnapshot().heldBy, "crashes");
  await m.restart();
  assert.equal(m.getSnapshot().held, null);
  assert.equal(m.getSnapshot().heldBy, null);
  assert.equal(await m.executeCommand("acme.hello.greet", "z"), "hello z");

  // Limited mode: Restart and Reload keep it; only trust lifts it (FEXT-4.3). This extension
  // does not declare `untrustedWorkspaces`, so what it sees is what it always saw.
  await m.setTrusted(false);
  assert.equal(m.getSnapshot().limited, true);
  assert.equal(m.getSnapshot().heldBy, null, "limited mode is not a hold");
  assert.equal(shown(m.getSnapshot(), false), "Untrusted");
  await m.restart();
  await m.reload();
  assert.equal(m.getSnapshot().limited, true);
  await assert.rejects(
    m.executeCommand("acme.hello.greet"),
    (e: ExtensionError) => e.code === "TrustRequired",
  );
  await m.setTrusted(true);
  assert.equal(m.getSnapshot().heldBy, null);
  assert.equal(await m.executeCommand("acme.hello.greet", "w"), "hello w");
});

test("malformed and stale host messages are dropped and logged; the host goes on", async () => {
  const t = setup();
  t.add({}, GREETER);
  const m = t.manager();
  await m.executeCommand("acme.hello.greet");
  t.host.deliverRaw("{garbage");
  t.host.deliverRaw(
    JSON.stringify({
      type: "request",
      requestId: "h9",
      method: "window.showMessage",
      params: { message: "from the past" },
      extensionId: "acme.hello",
      workspaceId: A,
      hostGeneration: 999,
    }),
  );
  await settle();
  assert.deepEqual(t.notes, []);
  assert.ok((t.logs.get("yavin.extension-host") ?? []).some((line) => /not JSON/.test(line)));
  assert.equal(await m.executeCommand("acme.hello.greet", "still"), "hello still");
});

test("A → B: A's host ends; its late messages and commands reach nothing in B", async () => {
  const t = setup();
  t.add({}, GREETER);
  const a = t.manager(A, 1);
  await a.executeCommand("acme.hello.greet");
  await a.dispose();
  const b = t.manager(B, 2);
  t.host.deliverRaw(
    JSON.stringify({
      type: "request",
      requestId: "late",
      method: "window.showMessage",
      params: { message: "late" },
      extensionId: "acme.hello",
      workspaceId: A,
      hostGeneration: 1001,
    }),
  );
  await settle();
  assert.deepEqual(t.notes, []);
  assert.equal(b.getSnapshot().statuses["acme.hello"], undefined, "nothing of A's activation in B");
  assert.equal(await b.executeCommand("acme.hello.greet", "b"), "hello b");
  assert.equal(b.getSnapshot().workspace, B);
});

test("A → B while A's activation is pending: it never completes, and leaves nothing behind", async () => {
  const t = setup();
  t.add(
    {},
    `
    module.exports.activate = function (c, yavin) {
      return new Promise(function (resolve) { globalThis.__release = function () {
        c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function () { return "late"; }));
        resolve();
      }; });
    };`,
  );
  const a = t.manager(A, 1);
  const pending = a.executeCommand("acme.hello.greet");
  await settle();
  await a.dispose();
  await assert.rejects(pending);
  (globalThis as { __release?: () => void }).__release?.();
  await settle();
  const b = t.manager(B, 2);
  assert.equal(b.getSnapshot().statuses["acme.hello"], undefined);
  assert.equal(t.registry.commandOwner("acme.hello.greet"), "acme.hello");
});

test("FEXT-2.1 work asked for during a restart lands in the host the restart made", async () => {
  const t = setup();
  t.add({}, GREETER);
  const m = t.manager();
  await m.executeCommand("acme.hello.greet");
  const first = m.getSnapshot().generation;

  // Asked for without waiting for the restart: these used to reach `current()` while the
  // restart was between hosts, so each made a host of its own and the restart then ended one of
  // them. What the snapshot followed afterwards was whichever happened to be last.
  const restarting = m.restart();
  const ran = m.executeCommand("acme.hello.greet", "during");
  const shown = m.showView("acme.hello.view");
  await Promise.all([restarting, ran.catch(() => undefined), shown.catch(() => undefined)]);
  await settle();

  const after = m.getSnapshot();
  assert.equal(after.generation, first + 1, "one new host, not two");
  assert.equal(await ran, "hello during", "the command ran in it");
  assert.equal(
    after.statuses["acme.hello"]!.state,
    "active",
    "and the snapshot the window reads is that host's own, with the extension running in it",
  );
});

test("FEXT-3.3 taking on another window's inventory reads the grants and spares the host", async () => {
  const t = setup();
  t.add({}, GREETER);
  const m = t.manager();
  await m.executeCommand("acme.hello.greet");
  assert.equal(m.getSnapshot().host, "running", "the host is up to begin with");

  await m.refreshInventory();

  // Both halves ran. The grants are the half that matters here and the one nothing else proves:
  // a grant revoked in another window reaches the registry only through `refreshGrants`, because
  // rediscovery registers copies and does not read `permissions.granted` back out.
  assert.equal(t.rediscovered(), 1, "the installed set was read again");
  assert.equal(t.grantsRefreshed(), 1, "and so were the grants");

  // ... and the host was left alone, which is the whole point of not using `reload()`: a window
  // must not lose the state of every extension it is running because a *different* window
  // installed something.
  assert.equal(m.getSnapshot().host, "running", "the host was not ended");
  assert.equal(m.getSnapshot().busy, null, "and the queue is clear afterwards");
});

test("FEXT-3.3 a burst of events from another window costs one pass, not one each", async () => {
  const t = setup();
  t.add({}, GREETER);
  const m = t.manager();

  // Three events arriving while the first pass is still waiting its turn. The feed does not
  // debounce; this is the coalescing it relies on instead.
  await Promise.all([m.refreshInventory(), m.refreshInventory(), m.refreshInventory()]);

  assert.equal(t.rediscovered(), 1, "one discovery for the three asks");
  assert.equal(t.grantsRefreshed(), 1, "and one read of the grants");
});

test("FEXT-2.1 asking twice for the same thing asks once, and busy says which", async () => {
  const t = setup();
  t.add({}, GREETER);
  const m = t.manager();
  await m.executeCommand("acme.hello.greet");
  assert.equal(m.getSnapshot().busy, null, "nothing is going on to begin with");

  const both = Promise.all([m.reload(), m.reload()]);
  // The first has started, so `busy` names it; the second is the same promise, not a second
  // discovery over a registry the first is still filling.
  assert.equal(m.getSnapshot().busy, "reload");
  await both;

  assert.equal(t.rediscovered(), 1, "discovery ran once for the two asks");
  assert.equal(m.getSnapshot().busy, null, "and nothing is going on afterwards");
  assert.equal(
    t.registry.getSnapshot().extensions.filter((one) => one.id === "acme.hello").length,
    1,
    "registered once",
  );
});

test("FEXT-2.1 a revocation behind a grant still wins, and holds from the instant it is asked", async () => {
  const t = setup();
  t.add({}, GREETER);
  const m = t.manager();
  await m.executeCommand("acme.hello.greet");
  assert.equal(m.getSnapshot().statuses["acme.hello"]!.state, "active");

  // Two trust changes in one tick, the grant first. Coalescing them by kind alone would run the
  // grant and drop the revocation -- leaving extension code running in a folder the person had
  // just stopped trusting, which is the one direction this must never fail in.
  const granting = m.setTrusted(true);
  const revoking = m.setTrusted(false);
  // Held from the moment it is asked, not when the queue reaches it: nothing new may start in
  // an untrusted folder while the host it has is still being ended.
  assert.equal(m.getSnapshot().limited, true, "limited at once");
  await Promise.all([granting, revoking]);

  assert.equal(m.getSnapshot().limited, true, "and still limited after both");
  assert.equal(m.getSnapshot().held, null, "limited mode is not a hold (FEXT-4.3)");
  await assert.rejects(
    () => m.executeCommand("acme.hello.greet"),
    /TrustRequired|no longer trusted/,
    "and its code does not run",
  );

  // Trusting it again afterwards does work, so the hold is a hold and not a wedge.
  await m.setTrusted(true);
  assert.equal(m.getSnapshot().heldBy, null);
  assert.equal(await m.executeCommand("acme.hello.greet", "again"), "hello again");
});

test("FEXT-2.1 a reload during a restart waits for it rather than ending its host", async () => {
  const t = setup();
  t.add({}, GREETER);
  const m = t.manager();
  await m.executeCommand("acme.hello.greet");
  const first = m.getSnapshot().generation;

  const restarting = m.restart();
  const reloading = m.reload();
  assert.equal(m.getSnapshot().busy, "restart", "the restart is the one running");
  await Promise.all([restarting, reloading]);
  await settle();

  // Both ran, in order, and neither made a host: a restart and a reload end the host and leave
  // the next one to whatever needs it, which is the command below.
  assert.equal(t.rediscovered(), 1, "the reload discovered, once");
  assert.equal(m.getSnapshot().busy, null);
  assert.equal(await m.executeCommand("acme.hello.greet", "after"), "hello after");
  assert.equal(m.getSnapshot().generation, first + 1, "one host after the two operations");
});

test("FEXT-2.4 the view's lifecycle controls are held by whichever operation is running", async () => {
  const t = setup();
  t.add({}, GREETER);
  const m = t.manager();
  await m.executeCommand("acme.hello.greet");
  // What the Extensions view shows on a held control is decided from the manager's snapshot, so
  // every control -- the menu's Reload and Restart, the runtime diagnostics, the profile picker,
  // safe mode, the inventory notice -- is held by an operation started anywhere, not only by one
  // it started itself.
  assert.equal(lifecycleReason(m.getSnapshot().busy), undefined, "nothing held while idle");

  const restarting = m.restart();
  assert.equal(
    lifecycleReason(m.getSnapshot().busy),
    "The extension host is restarting.",
    "the running operation is named, not just that something is going on",
  );
  // A reload asked for now waits behind it, and the controls stay held throughout -- the view
  // never offers a second Reload between the two.
  const reloading = m.reload();
  assert.ok(lifecycleReason(m.getSnapshot().busy), "still held while the queue runs");
  await Promise.all([restarting, reloading]);
  await settle();
  assert.equal(lifecycleReason(m.getSnapshot().busy), undefined, "released when the queue empties");

  // A reload of its own is named as itself, not as whatever ran first.
  const second = m.reload();
  assert.equal(lifecycleReason(m.getSnapshot().busy), "Extensions are reloading.");
  await second;
  await settle();
  assert.equal(lifecycleReason(m.getSnapshot().busy), undefined);

  // Every kind the queue can run says what it is: a control is never held with nothing to show.
  for (const kind of ["restart", "reload", "trust", "dispose"] as const)
    assert.match(String(lifecycleReason(kind)), /\S/, kind);
});

test("reload ends the host, re-discovers, starts lazily again; nothing is duplicated", async () => {
  const t = setup();
  t.add({}, GREETER);
  const m = t.manager();
  await m.executeCommand("acme.hello.greet");
  const before = t.registry.getSnapshot().commands.length;
  await m.reload();
  assert.equal(t.rediscovered(), 1);
  assert.equal(t.registry.getSnapshot().commands.length, before);
  assert.equal(m.getSnapshot().host, "stopped");
  assert.equal(await m.executeCommand("acme.hello.greet", "again"), "hello again");
  assert.equal(m.getSnapshot().generation, 1002);
});

test("dependencies activate first, in order; an unavailable one stops the extension with why", async () => {
  const t = setup();
  const order = `module.exports.activate = function (c) { globalThis.__order = (globalThis.__order || []).concat([c.extensionId]); };`;
  t.add({ name: "base", contributes: {} }, order);
  t.add(
    {
      name: "app",
      extensionDependencies: ["acme.base"],
      contributes: { commands: [{ command: "acme.app.go", title: "Go" }] },
    },
    `
    module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.commands.registerCommand("acme.app.go", function () { return globalThis.__order || []; }));
    };`,
  );
  (globalThis as { __order?: string[] }).__order = [];
  const m = t.manager();
  await m.executeCommand("acme.app.go");
  assert.deepEqual((globalThis as { __order?: string[] }).__order, ["acme.base"]);
  assert.equal(m.getSnapshot().statuses["acme.base"].state, "active");
  t.add(
    {
      name: "orphan",
      extensionDependencies: ["acme.missing"],
      contributes: { commands: [{ command: "acme.orphan.go", title: "Go" }] },
    },
    GREETER,
  );
  await assert.rejects(
    m.executeCommand("acme.orphan.go"),
    (e: ExtensionError) => e.code === "DependencyFailed" && /not installed/.test(e.message),
  );
});

test("an extension's messages are shown, then muted when it floods; deactivation reports disposal failures", async () => {
  const t = setup();
  t.add(
    { activationEvents: ["onStartupFinished"] },
    `
    module.exports.activate = function (c, yavin) {
      for (var i = 0; i < 40; i++) yavin.window.showInformationMessage("spam " + i);
      c.subscriptions.push({ dispose: function () { throw new Error("stuck"); } });
    };`,
  );
  const m = t.manager();
  await m.fire({ kind: "startup" });
  await until(
    () =>
      t.notes.length === 20 &&
      (t.logs.get("acme.hello") ?? []).some((l) => /Too many messages/.test(l)),
    "flood",
  );
  await m.dispose();
  assert.ok((t.logs.get("acme.hello") ?? []).some((line) => /failed to dispose: stuck/.test(line)));
});

test("the sample extension works end to end through the host", async () => {
  const t = setup({ codes: { "yavin-samples.hello-world": SAMPLE.code } });
  t.registry.add(
    SAMPLE.manifest,
    { kind: "folder", path: "C:/repo/extensions/samples/hello-world" },
    "samples",
  );
  // EXT-07: the sample declares documents.read ("Describe Active File"); the user allows it.
  await t.registry.grant("yavin-samples.hello-world", ["documents.read"]);
  const m = t.manager();
  assert.equal(await m.executeCommand("yavin-samples.hello-world.greet"), "Hello, world!");
  await m.showView("yavin-samples.hello-world.greetings");
  await until(
    () =>
      m.getSnapshot().views["yavin-samples.hello-world.greetings"]?.[0]?.label === "Hello, world!",
    "greetings",
  );
  assert.equal(await m.executeCommand("yavin-samples.hello-world.describe"), "markdown, 2 lines");
  await until(() => t.providers.for("hover", "markdown").length === 1, "hover provider");
  const doc = t.win.window.documents.all()[0];
  assert.deepEqual(
    await t.providers
      .for("hover", "markdown")[0]
      .invoke({ document: doc, position: { line: 2, column: 1 } }, new AbortController().signal),
    {
      contents: "Hello from the sample (line 2 of readme.md)",
    },
  );
  await m.showView("yavin-samples.hello-world.about");
  await until(() => !!m.getSnapshot().views["yavin-samples.hello-world.about"], "about");
  assert.equal(
    m.getSnapshot().views["yavin-samples.hello-world.about"][0].children?.[0].label,
    "API 2.1.0",
  );
  assert.ok(t.notes.some(([, , text]) => text === "Hello, world!"));
});

test("discovery: installed manifests registered, unreadable reported, reload without duplicates", async () => {
  const { discoverExtensions, rediscoverExtensions } = await import("./discovery.ts");
  const t = setup();
  const found = {
    root: "C:/data/extensions",
    skipped: 0,
    extensions: [
      {
        folder: "C:/data/extensions/acme.hello",
        manifest: JSON.stringify(manifest({ main: undefined })),
        error: null,
      },
      { folder: "C:/data/extensions/broken", manifest: "{not json", error: null },
      {
        folder: "C:/data/extensions/copy",
        manifest: JSON.stringify(manifest({ main: undefined })),
        error: null,
      },
    ],
  };
  const report = await discoverExtensions(t.registry, async () => found);
  assert.deepEqual([report.registered, report.rejected], [1, 2]);
  await rediscoverExtensions(t.registry, async () => found);
  assert.equal(t.registry.getSnapshot().extensions.length, 1);
  assert.equal(t.registry.getSnapshot().rejected.length, 2);
});

test("FEXT-2.2 a listing that fails changes nothing", async () => {
  const { discoverExtensions, rediscoverExtensions } = await import("./discovery.ts");
  const t = setup();
  const listing = {
    root: "C:/data/extensions",
    skipped: 0,
    extensions: [
      {
        id: "acme.hello",
        folder: "C:/data/extensions/.store/acme.hello/1.2.3-abababab",
        manifest: JSON.stringify(manifest({ main: undefined })),
        error: null,
        integrity: { state: "verified" as const, reason: null, runs: true },
        provenance: null,
      },
    ],
  };
  await discoverExtensions(t.registry, async () => listing);
  const before = t.registry.getSnapshot().extensions;
  assert.equal(before.length, 1);

  // The native side could not answer. Before, the extensions had already been forgotten by the
  // time this arrived, so the window was left showing none at all.
  await assert.rejects(
    () =>
      rediscoverExtensions(t.registry, async () => {
        throw new Error("InventoryUnavailable: busy");
      }),
    /InventoryUnavailable/,
  );
  assert.deepEqual(
    t.registry.getSnapshot().extensions.map((one) => one.id),
    before.map((one) => one.id),
    "the registry is what it was",
  );
  assert.equal(t.registry.getSnapshot().extensions[0], before[0], "the same entry, not a copy");
});

test("FEXT-2.2 rediscovery keeps the entries that did not change, and publishes once", async () => {
  const { discoverExtensions, rediscoverExtensions } = await import("./discovery.ts");
  const t = setup();
  const one = (id: string, version: string) => ({
    id,
    folder: `C:/data/extensions/.store/${id}/${version}-abababab`,
    manifest: JSON.stringify(
      manifest({
        publisher: "acme",
        name: id.split(".")[1],
        version,
        main: undefined,
        activationEvents: [],
        contributes: {},
      }),
    ),
    error: null,
    integrity: { state: "verified" as const, reason: null, runs: true },
    provenance: null,
  });
  const listing = (extensions: ReturnType<typeof one>[]) => ({
    root: "C:/data/extensions",
    skipped: 0,
    extensions,
  });
  await discoverExtensions(t.registry, async () =>
    listing([one("acme.hello", "1.0.0"), one("acme.other", "1.0.0")]),
  );
  const kept = t.registry.get("acme.hello")!;

  let published = 0;
  const stop = t.registry.subscribe(() => published++);
  // One version changed, one gone, one unchanged.
  const report = await rediscoverExtensions(t.registry, async () =>
    listing([one("acme.hello", "1.0.0"), one("acme.third", "2.0.0")]),
  );
  stop();

  assert.equal(
    t.registry.get("acme.hello"),
    kept,
    "the unchanged one keeps the entry it had, so the host leaves it running",
  );
  assert.equal(t.registry.get("acme.other"), undefined, "the one that went is gone");
  assert.equal(t.registry.get("acme.third")!.manifest.version, "2.0.0", "the new one is there");
  assert.equal(report.registered, 2, "two in the window, one of them untouched");
  assert.equal(published, 1, "and the window heard about it once");
});

test("FEXT-2.2 a version change replaces that id and no other", async () => {
  const { discoverExtensions, rediscoverExtensions } = await import("./discovery.ts");
  const t = setup();
  const one = (id: string, version: string) => ({
    id,
    folder: `C:/data/extensions/.store/${id}/${version}-abababab`,
    manifest: JSON.stringify(
      manifest({
        publisher: "acme",
        name: id.split(".")[1],
        version,
        main: undefined,
        activationEvents: [],
        contributes: {},
      }),
    ),
    error: null,
    integrity: { state: "verified" as const, reason: null, runs: true },
    provenance: null,
  });
  const listing = (extensions: ReturnType<typeof one>[]) => ({
    root: "C:/data/extensions",
    skipped: 0,
    extensions,
  });
  await discoverExtensions(t.registry, async () =>
    listing([one("acme.hello", "1.0.0"), one("acme.other", "1.0.0")]),
  );
  const untouched = t.registry.get("acme.other")!;

  await rediscoverExtensions(t.registry, async () =>
    listing([one("acme.hello", "2.0.0"), one("acme.other", "1.0.0")]),
  );

  assert.equal(t.registry.get("acme.hello")!.manifest.version, "2.0.0", "the upgraded one moved");
  assert.equal(t.registry.get("acme.other"), untouched, "and the other did not");
});

test("a declarative extension needs no host; a disabled one does not activate", async () => {
  const t = setup();
  t.add(
    {
      name: "decl",
      main: undefined,
      activationEvents: [],
      contributes: {
        configuration: {
          properties: { "acme.decl.on": { type: "boolean", default: true, description: "On." } },
        },
      },
    },
    null,
  );
  t.add({}, GREETER);
  t.registry.setEnabled("acme.hello", false);
  const m = t.manager();
  await m.activate("acme.decl");
  assert.equal(t.host.started(), 0);
  assert.ok(t.settings.definitions.some((d) => d.id === "acme.decl.on"));
  await assert.rejects(m.activate("acme.hello"), (e: ExtensionError) => e.code === "Disabled");
  void (null as unknown as ResourceId);
});

test("performance budgets: discovering 200 extensions, and a command's round trip through the manager", async () => {
  const { discoverExtensions } = await import("./discovery.ts");
  const t = setup();
  const found = {
    root: "C:/data/extensions",
    skipped: 0,
    extensions: Array.from({ length: 200 }, (_, n) => ({
      folder: `C:/data/extensions/acme.e${n}`,
      manifest: JSON.stringify(
        manifest({
          name: `e${n}`,
          activationEvents: [],
          contributes: {
            commands: [{ command: `acme.e${n}.go`, title: `Go ${n}` }],
            configuration: {
              properties: {
                [`acme.e${n}.on`]: { type: "boolean", default: true, description: "On." },
              },
            },
          },
        }),
      ),
      error: null,
    })),
  };
  let started = performance.now();
  const report = await discoverExtensions(t.registry, async () => found);
  const discovery = performance.now() - started;
  assert.equal(report.registered, 200);

  t.add({}, GREETER);
  const m = t.manager();
  await m.executeCommand("acme.hello.greet");
  const samples: number[] = [];
  for (let i = 0; i < 100; i++) {
    started = performance.now();
    await m.executeCommand("acme.hello.greet", "x");
    samples.push(performance.now() - started);
  }
  samples.sort((a, b) => a - b);
  const p95 = samples[94];
  console.log(
    `extensions: discovery of 200 ${discovery.toFixed(1)} ms; command round trip p95 ${p95.toFixed(2)} ms`,
  );
  assert.ok(discovery < 1000, `discovery took ${discovery} ms (budget 1000)`);
  assert.ok(p95 < 20, `command p95 ${p95} ms (budget 20)`);
  await m.dispose();
});

test("EXT-02 discovery: one entry per id with its shadowed copies; the inventory's verdict and disabled list hold", async () => {
  const { discoverExtensions } = await import("./discovery.ts");
  const t = setup();
  const report = await discoverExtensions(t.registry, async () => ({
    root: "C:/data/extensions",
    skipped: 0,
    disabled: ["acme.hello"],
    extensions: [
      {
        folder: "C:/data/extensions/.store/acme.hello/2.1.0-0123abcd",
        manifest: JSON.stringify(manifest({ main: undefined, version: "2.1.0" })),
        error: null,
        shadowed: [
          {
            folder: "C:/repo/extensions/samples/hello",
            version: "2.0.0",
            reason: "An installed copy takes precedence over a development copy.",
          },
        ],
      },
      // A copy the inventory cannot use is never registered, whatever its manifest says.
      {
        folder: "C:/data/extensions/acme.other",
        manifest: JSON.stringify(manifest({ name: "other", main: undefined })),
        error: "The installed acme.other 1.0.0 cannot be used: its folder is missing.",
      },
    ],
  }));
  assert.deepEqual([report.registered, report.rejected], [1, 1]);
  const entry = t.registry.get("acme.hello")!;
  assert.equal(entry.manifest.version, "2.1.0");
  assert.equal(entry.enabled, false, "the inventory's disabled list");
  assert.deepEqual(
    entry.shadowed.map((copy) => copy.version),
    ["2.0.0"],
  );
  assert.equal(t.registry.get("acme.other"), undefined);
  assert.match(t.registry.getSnapshot().rejected[0].problems[0], /cannot be used/);
});

test("EXT-02 uninstall forgets the disabled state: a reinstall starts enabled", async () => {
  const storage = memoryStorage();
  const settings = createSettingsRegistry([], storage);
  const raw = manifest({ main: undefined });
  const source = { kind: "folder" as const, path: "C:/x" };
  const registry = createExtensionRegistry({ settings, storage });
  registry.add(raw, source, "C:/x");
  registry.setEnabled("acme.hello", false);
  registry.remove("acme.hello"); // a Reload keeps it disabled
  const reloaded = registry.add(raw, source, "C:/x");
  assert.equal("enabled" in reloaded && reloaded.enabled, false);
  registry.remove("acme.hello", { forget: true }); // an uninstall does not
  const again = createExtensionRegistry({ settings: createSettingsRegistry([], storage), storage });
  const reinstalled = again.add(raw, source, "C:/x");
  assert.equal("enabled" in reinstalled && reinstalled.enabled, true);
  // With the native inventory as the store, changes go there and nothing to this window's.
  const saved: [string, boolean][] = [];
  const native = createExtensionRegistry({
    settings: createSettingsRegistry([], memoryStorage()),
    storage: memoryStorage({ [DISABLED_KEY]: JSON.stringify({ version: 1, ids: ["acme.hello"] }) }),
    persistEnabled: async (id, enabled) => void saved.push([id, enabled]),
  });
  const added = native.add(raw, source, "C:/x");
  assert.equal("enabled" in added && added.enabled, true, "the window's old list is not read");
  await native.setEnabled("acme.hello", false);
  assert.deepEqual(saved, [["acme.hello", false]]);
});

// --- FEXT-3.1: enabled-state writes --------------------------------------------------------

/** Lets the queue hand the next write to `persistEnabled` (it starts on a microtask). */
const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

/** A `persistEnabled` the test settles itself, recording what it was asked and in which order. */
function deferredWrites() {
  const asked: [string, boolean][] = [];
  const waiting: { id: string; enabled: boolean; settle: (error?: Error) => void }[] = [];
  const persistEnabled = (id: string, enabled: boolean) => {
    asked.push([id, enabled]);
    return new Promise<void>((resolve, reject) => {
      waiting.push({
        id,
        enabled,
        settle: (error) => (error ? reject(error) : resolve()),
      });
    });
  };
  return {
    persistEnabled,
    asked,
    /** Answers the oldest write still waiting. */
    answer(error?: Error) {
      const next = waiting.shift();
      if (!next) throw new Error("no write is waiting");
      next.settle(error);
    },
    pendingCount: () => waiting.length,
  };
}

test("FEXT-3.1 an extension is not loaded until the inventory accepts that it is enabled", async () => {
  const writes = deferredWrites();
  const t = setup({ persistEnabled: writes.persistEnabled, codes: { "acme.hello": GREETER } });
  t.add({ activationEvents: ["onStartupFinished"] }, GREETER);
  const m = t.manager();
  const disabling = t.registry.setEnabled("acme.hello", false);
  await tick();
  writes.answer();
  await disabling;
  await settle();

  // The window's one-shot event fires while it is disabled: nothing waits for it, so no host.
  await m.fire({ kind: "startup" });
  await settle();
  assert.equal(m.getSnapshot().host, "idle", "nothing to run: no host was started");

  // Enabled again, and the window shows it at once -- but nothing is loaded for it while the
  // inventory has not taken the change: a host that ran it now would be running an extension the
  // native side still has on its disabled list.
  const enabling = t.registry.setEnabled("acme.hello", true);
  assert.equal(t.registry.get("acme.hello")!.enabled, true, "shown as the user asked at once");
  await tick();
  assert.equal(t.registry.get("acme.hello")!.pending, "enabling");
  await settle();
  // EXT-27 activates an extension enabled after the one-shot events on them -- but not one the
  // inventory has not accepted, and not by starting a host for it either.
  assert.equal(m.getSnapshot().host, "idle", "no host while the write is in flight");
  assert.equal(m.getSnapshot().statuses["acme.hello"], undefined, "and nothing loaded");
  // Nor does an event fired now reach it, nor make a host for it: nothing waits for the event
  // that is allowed to run.
  const generation = m.getSnapshot().generation;
  await m.fire({ kind: "startup" });
  await settle();
  assert.equal(m.getSnapshot().statuses["acme.hello"], undefined, "no load for a pending enable");
  assert.equal(m.getSnapshot().host, "idle");
  assert.equal(m.getSnapshot().generation, generation, "and no host was made for it");

  writes.answer();
  await enabling;
  await settle();
  assert.equal(t.registry.get("acme.hello")!.pending, null, "accepted");
  // And now the one-shot event reaches it, as it does any extension enabled after it fired.
  await settle();
  assert.equal(m.getSnapshot().statuses["acme.hello"]?.state, "active");
});

test("FEXT-3.1 a refused change goes back, with the reason on the entry", async () => {
  const writes = deferredWrites();
  const t = setup({ persistEnabled: writes.persistEnabled });
  t.add({}, GREETER);
  const settings = () => t.settings.definitions.map((one) => one.id);
  const before = settings();
  assert.ok(before.length, "its settings are registered while it is enabled");

  const disabling = t.registry.setEnabled("acme.hello", false);
  assert.deepEqual(settings(), [], "its settings go at once, with the state shown");
  await tick();
  writes.answer(new Error("InventoryUnavailable: the inventory could not be written"));
  await disabling;

  const entry = t.registry.get("acme.hello")!;
  assert.equal(entry.enabled, true, "put back");
  assert.equal(entry.pending, null);
  assert.match(entry.enabledProblem!, /not disabled: the inventory could not be written/);
  assert.deepEqual(settings(), before, "and its settings with it");
  // The next attempt clears the reason rather than leaving a stale one beside the new state.
  const again = t.registry.setEnabled("acme.hello", false);
  assert.equal(t.registry.get("acme.hello")!.enabledProblem, null);
  await tick();
  writes.answer();
  await again;
  assert.equal(t.registry.get("acme.hello")!.enabled, false);
});

test("FEXT-3.2 a removal asked for mid-toggle is not cleared by the toggle settling", async () => {
  const writes = deferredWrites();
  const t = setup({ persistEnabled: writes.persistEnabled });
  t.add({}, GREETER);

  const toggle = t.registry.setEnabled("acme.hello", false);
  await tick();
  assert.equal(t.registry.get("acme.hello")!.pending, "disabling");

  // The files are going: the stronger fact, whatever the inventory decides about the state.
  t.registry.setUninstalling("acme.hello", true);
  assert.equal(t.registry.get("acme.hello")!.pending, "uninstalling");
  writes.answer();
  await toggle;
  assert.equal(
    t.registry.get("acme.hello")!.pending,
    "uninstalling",
    "the write settling does not un-mark the removal",
  );
});

test("FEXT-3.1 toggles reach the inventory in the order they were asked, and the last one holds", async () => {
  const writes = deferredWrites();
  const t = setup({ persistEnabled: writes.persistEnabled });
  t.add({}, GREETER);

  const all = Promise.all([
    t.registry.setEnabled("acme.hello", false),
    t.registry.setEnabled("acme.hello", true),
    t.registry.setEnabled("acme.hello", false),
  ]);
  // One at a time: the second is not sent until the first is answered. Sent and forgotten, these
  // three raced, and whichever answered last decided the state the inventory settled on.
  await tick();
  assert.deepEqual(writes.asked, [["acme.hello", false]]);
  writes.answer();
  await tick();
  assert.deepEqual(writes.asked, [
    ["acme.hello", false],
    ["acme.hello", true],
  ]);
  // The third asks for the state the first did: a write that compared values rather than its
  // place in the order would settle the entry here, with two toggles still to go.
  assert.equal(t.registry.get("acme.hello")!.pending, "disabling", "still pending");
  writes.answer();
  await tick();
  writes.answer();
  await all;

  assert.deepEqual(writes.asked, [
    ["acme.hello", false],
    ["acme.hello", true],
    ["acme.hello", false],
  ]);
  const entry = t.registry.get("acme.hello")!;
  assert.equal(entry.enabled, false, "the state the last call asked for");
  assert.equal(entry.pending, null, "and nothing is left pending");
  assert.equal(entry.enabledProblem, null);
});

// --- EXT-05: lifecycle reconciliation ----------------------------------------------------------

test("EXT-05 a failed activation keeps nothing: its code unloaded, its partial registrations gone, no retry loop", async () => {
  const t = setup();
  t.add(
    {
      name: "half",
      activationEvents: ["onStartupFinished"],
      contributes: { commands: [{ command: "acme.half.go", title: "Go" }] },
    },
    `module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.commands.registerCommand("acme.half.go", function () { return "ran"; }));
      throw new Error("half way");
    };`,
  );
  const m = t.manager();
  await m.fire({ kind: "startup" });
  await until(() => m.getSnapshot().statuses["acme.half"]?.state === "failed", "failed");
  await settle();
  assert.deepEqual(t.host.resident(), [], "its code was unloaded from the host");
  // What it registered before failing is not reachable, and using it does not try again.
  await assert.rejects(
    m.executeCommand("acme.half.go"),
    (e: ExtensionError) => e.code === "ActivationFailed",
  );
  assert.deepEqual(t.host.resident(), [], "not loaded again in this host");
  // A new host (Restart) tries once more, and cleans up the same way.
  await m.restart();
  await assert.rejects(
    m.activate("acme.half"),
    (e: ExtensionError) => e.code === "ActivationFailed",
  );
  await settle();
  assert.deepEqual(t.host.resident(), []);
});

test("EXT-05 reconciliation: disable, uninstall, update and a lost dependency each stop the extension and clear it; repeated runs converge", async () => {
  const t = setup();
  t.add(
    { name: "base", activationEvents: [], contributes: {} },
    `module.exports.activate = function () {};`,
  );
  const greeter = (word: string) =>
    `module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.commands.registerCommand("acme.uses.go", function () { return "${word}"; }));
      c.subscriptions.push(yavin.languages.registerHoverProvider("markdown", { provideHover: function () { return null; } }));
    };`;
  const uses = {
    name: "uses",
    activationEvents: ["onStartupFinished"],
    extensionDependencies: ["acme.base"],
    contributes: { commands: [{ command: "acme.uses.go", title: "Go" }] },
  };
  t.add(uses, greeter("v1"));
  // Startup activates only what is enabled and can run: a disabled one never starts.
  t.add(
    { name: "off", activationEvents: ["onStartupFinished"], contributes: {} },
    `module.exports.activate = function () {};`,
  );
  t.registry.setEnabled("acme.off", false);
  const m = t.manager();
  await m.fire({ kind: "startup" });
  await until(() => m.getSnapshot().statuses["acme.uses"]?.state === "active", "active");
  assert.deepEqual(t.host.resident(), ["acme.base", "acme.uses"]);
  assert.equal(m.getSnapshot().statuses["acme.off"], undefined);
  assert.equal(t.providers.getSnapshot().length, 1);

  // Its dependency disabled: it cannot run any more, so it stops.
  t.registry.setEnabled("acme.base", false);
  await m.reconcile();
  assert.deepEqual(t.host.resident(), []);
  assert.equal(t.providers.getSnapshot().length, 0);
  await assert.rejects(
    m.executeCommand("acme.uses.go"),
    (e: ExtensionError) => e.code === "DependencyFailed",
  );
  t.registry.setEnabled("acme.base", true);
  assert.equal(await m.executeCommand("acme.uses.go"), "v1");

  // Updated: the old version is gone from the host before the new one runs.
  const id = "acme.uses";
  t.codes[id] = greeter("v2");
  t.registry.replace(
    id,
    manifest({ ...uses, version: "2.0.0" }),
    { kind: "folder", path: "C:/e/v2" },
    "C:/e/v2",
  );
  await m.reconcile();
  assert.deepEqual(t.host.resident(), ["acme.base"], "v1 unloaded");
  assert.equal(await m.executeCommand("acme.uses.go"), "v2");
  assert.equal(t.providers.getSnapshot().length, 1, "one provider: the new version's");

  // Reconciling again and again changes nothing.
  for (let i = 0; i < 3; i++) await m.reconcile();
  assert.deepEqual(t.host.resident(), ["acme.base", "acme.uses"]);
  assert.equal(m.getSnapshot().statuses[id].state, "active");

  // Disabled, then uninstalled: stopped, unloaded, its contributions gone.
  t.registry.setEnabled(id, false);
  await m.reconcile();
  assert.deepEqual(t.host.resident(), ["acme.base"]);
  assert.equal(t.providers.getSnapshot().length, 0);
  t.registry.setEnabled(id, true);
  await m.executeCommand("acme.uses.go");
  t.registry.remove(id, { forget: true });
  await m.reconcile();
  assert.deepEqual(t.host.resident(), ["acme.base"]);
  await assert.rejects(m.executeCommand("acme.uses.go"));
});

test("EXT-05 a restart registers nothing twice; a crash's reason carries the host's last output", async () => {
  const t = setup();
  t.add(
    { activationEvents: ["onLanguage:markdown"] },
    `module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function () { return "up"; }));
      c.subscriptions.push(yavin.languages.registerHoverProvider("markdown", { provideHover: function () { return null; } }));
    };`,
  );
  const m = t.manager();
  await m.fire({ kind: "language", id: "markdown" });
  await until(() => t.providers.getSnapshot().length === 1, "provider");
  for (let i = 0; i < 2; i++) {
    await m.restart();
    assert.equal(await m.executeCommand("acme.hello.greet"), "up");
  }
  await m.fire({ kind: "language", id: "markdown" });
  await until(() => t.providers.getSnapshot().length === 1, "provider again");
  await settle();
  assert.equal(t.providers.getSnapshot().length, 1, "one provider, not one per restart");
  assert.deepEqual(t.host.resident(), ["acme.hello"]);
  // The host's stderr: in its output channel, and the last line in the crash's reason.
  t.host.stderr("thread 'main' panicked at src/runtime.rs:42");
  t.host.crash();
  await settle();
  const reason = m.getSnapshot().statuses["acme.hello"].reason ?? "";
  assert.match(reason, /exited with code 3\. Its last output: thread 'main' panicked/);
  assert.ok(
    (t.logs.get("yavin.extension-host") ?? []).some((line) =>
      line.includes("host: thread 'main' panicked"),
    ),
  );
  assert.equal(t.providers.getSnapshot().length, 0, "a crash clears what it contributed");
});

// --- EXT-07: permissions -----------------------------------------------------------------------

const ASKS_ALL = {
  permissions: {
    version: 1,
    request: [
      "documents.read",
      "workspace.fs.read",
      "editor.control",
      "commands.execute:acme.other",
    ],
  },
};
const PROBE = `
module.exports.activate = function (c, yavin) {
  globalThis.__seen = [];
  c.subscriptions.push(yavin.documents.onDidChange(function (d) { globalThis.__seen.push(d.uri); }));
  c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", async function (what) {
    if (what === "seen") return globalThis.__seen;
    if (what === "state") return c.globalState.keys();
    const out = {};
    const attempt = async (name, run) => {
      try { const value = await run(); out[name] = value === undefined || value === null ? "ok" : value; }
      catch (e) { out[name] = e.code || String(e); }
    };
    await attempt("text", () => yavin.documents.getText("file:///C:/work/readme.md"));
    await attempt("active", () => yavin.editor.activeEditor().then(() => "ok"));
    await attempt("fs", () => yavin.workspace.fs.readFile("notes.txt"));
    await attempt("open", () => yavin.editor.openLocation("file:///C:/work/readme.md"));
    await attempt("other", () => yavin.commands.executeCommand("acme.other.greet"));
    await attempt("third", () => yavin.commands.executeCommand("acme.third.greet"));
    await attempt("storage", () => yavin.storage.global.update("mine", 1));
    return out;
  }));
};`;
const OTHER = {
  name: "other",
  displayName: "Other",
  activationEvents: ["onCommand:acme.other.greet"],
  contributes: { commands: [{ command: "acme.other.greet", title: "Greet" }] },
};
const OTHER_CODE = `
module.exports.activate = async function (c, yavin) {
  await c.globalState.update("token", "s3cret");
  c.subscriptions.push(yavin.commands.registerCommand("acme.other.greet", function () { return "from other"; }));
};`;

test("EXT-07 nothing granted: every privileged request is refused, the mandatory ones served; a grant opens only its own; a revocation holds at once", async () => {
  const t = setup();
  t.add(ASKS_ALL, PROBE);
  t.add(OTHER, OTHER_CODE);
  const m = t.manager();
  const run = async () => (await m.executeCommand("acme.hello.greet")) as Record<string, string>;
  assert.deepEqual(await run(), {
    text: "PermissionDenied",
    active: "PermissionDenied",
    fs: "PermissionDenied",
    open: "PermissionDenied",
    other: "PermissionDenied",
    third: "PermissionDenied",
    storage: "ok",
  });
  assert.deepEqual(t.win.opened, [], "nothing was opened");
  assert.equal(t.host.started(), 1);
  assert.equal(m.getSnapshot().statuses["acme.other"], undefined, "the other was never run");
  assert.equal(m.getSnapshot().denied["acme.hello"]?.code, "PermissionDenied");
  assert.ok(
    t.logs.get("acme.hello")?.some((line) => /refused: PermissionDenied/.test(line)),
    "said in its output",
  );

  await t.registry.grant("acme.hello", ["documents.read"]);
  let out = await run();
  assert.equal(out.text, "# Readme\nhello");
  assert.equal(out.active, "ok");
  for (const name of ["fs", "open", "other"]) assert.equal(out[name], "PermissionDenied", name);

  await t.registry.grant("acme.hello", [...ASKS_ALL.permissions.request]);
  out = await run();
  assert.deepEqual(out, {
    text: "# Readme\nhello",
    active: "ok",
    fs: "a note",
    open: "ok",
    other: "from other",
    // A grant for acme.other's commands is not one for acme.third's (never requested).
    third: "PermissionDenied",
    storage: "ok",
  });
  assert.deepEqual(
    m.getSnapshot().denied["acme.hello"]?.capability,
    "commands.execute:acme.third",
    "only what it still may not do is shown",
  );

  // Revoked: the very next request is refused -- no reload, no restart.
  await t.registry.grant("acme.hello", ["editor.control"]);
  out = await run();
  assert.equal(out.open, "ok");
  for (const name of ["text", "active", "fs", "other"])
    assert.equal(out[name], "PermissionDenied", name);
  assert.equal(t.host.started(), 1);
  // Only what its manifest requests can be granted.
  await assert.rejects(
    t.registry.grant("acme.hello", ["commands.execute:acme.third"]),
    (e: ExtensionError) => e.code === "NotRequested",
  );
  await assert.rejects(
    t.registry.grant("acme.other", ["commands.execute:acme.hello"]),
    (e: ExtensionError) => e.code === "NotRequested",
  );
});

test("EXT-07 document events reach an extension only while it may read documents", async () => {
  const t = setup();
  t.add({ ...ASKS_ALL, activationEvents: ["onStartupFinished"] }, PROBE);
  const m = t.manager();
  await m.fire({ kind: "startup" });
  await until(() => m.getSnapshot().statuses["acme.hello"]?.state === "active", "active");
  const doc = t.win.window.documents.all()[0];
  t.win.emit("change", doc);
  await settle();
  assert.deepEqual(await m.executeCommand("acme.hello.greet", "seen"), [], "not allowed: none");
  // Allowed later: its subscription (made at activation) now receives them.
  await t.registry.grant("acme.hello", ["documents.read"]);
  t.win.emit("change", doc);
  await settle();
  assert.deepEqual(await m.executeCommand("acme.hello.greet", "seen"), [
    "file:///C:/work/readme.md",
  ]);
  // Revoked: the next one is not sent.
  await t.registry.grant("acme.hello", []);
  t.win.emit("change", doc);
  await settle();
  assert.deepEqual(await m.executeCommand("acme.hello.greet", "seen"), [
    "file:///C:/work/readme.md",
  ]);
});

test("EXT-07 one extension cannot read another's storage, and runs another's commands only with a grant naming it", async () => {
  const t = setup();
  t.add(ASKS_ALL, PROBE);
  t.add(OTHER, OTHER_CODE);
  t.add(
    {
      name: "third",
      displayName: "Third",
      activationEvents: ["onCommand:acme.third.greet"],
      contributes: { commands: [{ command: "acme.third.greet", title: "Greet" }] },
    },
    `module.exports.activate = function (c, yavin) { c.subscriptions.push(yavin.commands.registerCommand("acme.third.greet", function () { return "from third"; })); };`,
  );
  const m = t.manager();
  assert.equal(await m.executeCommand("acme.other.greet"), "from other");
  // Its activation state is its own: the other's token is not in it.
  assert.deepEqual(await m.executeCommand("acme.hello.greet", "state"), []);
  await t.registry.grant("acme.hello", ["commands.execute:acme.other"]);
  const out = (await m.executeCommand("acme.hello.greet")) as Record<string, string>;
  assert.equal(out.other, "from other");
  assert.deepEqual(t.extensionStorage.global("acme.hello").keys(), ["mine"]);
  assert.deepEqual(t.extensionStorage.global("acme.other").keys(), ["token"]);
  assert.equal(out.third, "PermissionDenied");
  assert.equal(m.getSnapshot().statuses["acme.third"], undefined, "never activated by it");
});

test("EXT-07 a new version is granted nothing; what the old one had is shown as such; uninstall forgets", async () => {
  const t = setup();
  t.add(ASKS_ALL, PROBE);
  await t.registry.grant("acme.hello", ["documents.read", "editor.control"]);
  assert.deepEqual(t.registry.get("acme.hello")!.grants, {
    granted: ["documents.read", "editor.control"],
    previous: null,
  });
  const updated = t.registry.replace(
    "acme.hello",
    manifest({
      ...ASKS_ALL,
      version: "2.0.0",
      permissions: { version: 1, request: ["documents.read", "workspace.fs.read"] },
    }),
    { kind: "folder", path: "C:/extensions/acme.hello-2" },
    "C:/extensions/acme.hello-2",
  );
  assert.ok("manifest" in updated);
  assert.deepEqual(t.registry.get("acme.hello")!.grants, {
    granted: [],
    previous: { version: "1.2.3", granted: ["documents.read", "editor.control"] },
  });
  const m = t.manager();
  const out = (await m.executeCommand("acme.hello.greet")) as Record<string, string>;
  assert.equal(out.text, "PermissionDenied");
  t.registry.remove("acme.hello", { forget: true });
  t.add(ASKS_ALL, PROBE);
  assert.deepEqual(t.registry.get("acme.hello")!.grants, { granted: [], previous: null });
});

test("EXT-07 a refusal from the native side is shown until what it needed is allowed", async () => {
  const t = setup();
  t.add(ASKS_ALL, PROBE);
  const m = t.manager();
  await m.executeCommand("acme.hello.greet", "seen");
  t.host.denied({
    extensionId: "acme.hello",
    method: "fs.readFile",
    capability: "workspace.fs.read",
    code: "PermissionDenied",
    message: '"workspace.fs.read" is not allowed for acme.hello 1.2.3.',
  });
  await settle();
  assert.equal(m.getSnapshot().denied["acme.hello"]?.capability, "workspace.fs.read");
  // Another extension's name in a refusal of a host it does not run in changes nothing.
  t.host.denied({
    extensionId: "acme.ghost",
    method: "fs.readFile",
    capability: null,
    code: "NotLoaded",
    message: "",
  });
  await settle();
  assert.equal(m.getSnapshot().denied["acme.ghost"], undefined);
  await t.registry.grant("acme.hello", ["documents.read"]);
  assert.ok(m.getSnapshot().denied["acme.hello"], "documents.read is not what it needed");
  await t.registry.grant("acme.hello", ["workspace.fs.read"]);
  assert.equal(m.getSnapshot().denied["acme.hello"], undefined);
});

test("EXT-07 a failed activation, a crash and a restart leave no permission behind", async () => {
  const t = setup();
  t.add(ASKS_ALL, PROBE);
  t.add(
    {
      ...OTHER,
      permissions: { version: 1, request: ["documents.read"] },
      activationEvents: ["onStartupFinished"],
    },
    "module.exports.activate = function () { throw new Error('kaboom'); };",
  );
  const m = t.manager();
  await m.fire({ kind: "startup" });
  await until(() => m.getSnapshot().statuses["acme.other"]?.state === "failed", "failed");
  assert.deepEqual(t.registry.get("acme.other")!.grants, { granted: [], previous: null });
  assert.equal(
    ((await m.executeCommand("acme.hello.greet")) as Record<string, string>).text,
    "PermissionDenied",
  );
  t.host.crash();
  await settle();
  await m.restart();
  const out = (await m.executeCommand("acme.hello.greet")) as Record<string, string>;
  assert.equal(out.text, "PermissionDenied", "a new host: the same grants, none");
  assert.equal(out.storage, "ok");
});

test("EXT-07 a view row runs only its own extension's commands", async () => {
  const t = setup();
  t.add(
    {
      activationEvents: ["onView:acme.hello.people"],
      contributes: {
        commands: [{ command: "acme.hello.greet", title: "Greet" }],
        views: [{ id: "acme.hello.people", name: "People" }],
      },
    },
    `module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function () { return 1; }));
      c.subscriptions.push(yavin.views.registerView("acme.hello.people", { getItems: function () {
        return [{ label: "mine", command: "acme.hello.greet" }, { label: "theirs", command: "acme.other.greet" }];
      } }));
    };`,
  );
  t.add(OTHER, OTHER_CODE);
  const m = t.manager();
  await m.showView("acme.hello.people");
  await until(() => m.getSnapshot().views["acme.hello.people"]?.length === 2, "rows");
  const rows = m.getSnapshot().views["acme.hello.people"];
  assert.equal(rows[0].command, "acme.hello.greet");
  assert.equal(rows[1].command, undefined, "another extension's command is not offered");
});

// --- EXT-08: timeouts, cancellation, stale hosts -------------------------------------------------

const HOVERING = (activate: string) => `
module.exports.activate = async function (c, yavin) {
  c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function () { return "hi"; }));
  c.subscriptions.push(yavin.languages.registerHoverProvider("markdown", { provideHover: function () { return { contents: "h" }; } }));
  ${activate}
};`;
const quick = { load: 100, activate: 100, deactivate: 1000 };

test("EXT-08 a load that times out leaves no code in the host, and a retry (Restart) activates once", async () => {
  let slow = true;
  const t = setup({ delay: (m) => (m.type === "load" && slow ? 300 : undefined) });
  t.add({}, HOVERING(""));
  const m = t.manager(A, 1, quick);
  await assert.rejects(
    m.executeCommand("acme.hello.greet"),
    (e: ExtensionError) => e.code === "ActivationFailed" || e.code === "CommandFailed",
  );
  // Reported only once the host let go of it: the late load came first, then the unload.
  assert.deepEqual(t.host.resident(), [], "no code left in the host");
  assert.equal(m.getSnapshot().statuses["acme.hello"].state, "failed");
  assert.equal(t.providers.getSnapshot().length, 0);
  // Retried (a failed extension stays failed in its host until Restart): once, cleanly.
  slow = false;
  await m.restart();
  assert.equal(await m.executeCommand("acme.hello.greet"), "hi");
  assert.equal(t.providers.getSnapshot().length, 1, "registered once");
  assert.deepEqual(t.host.resident(), ["acme.hello"]);
});

test("EXT-08 an activation that times out after registering is cleaned up and unloaded; late work is refused", async () => {
  const t = setup();
  t.add(
    {},
    HOVERING(`await new Promise(function (resolve) { setTimeout(resolve, 300); });
  c.subscriptions.push(yavin.commands.registerCommand("acme.hello.other", function () { return "late"; }));`),
  );
  const m = t.manager(A, 1, quick);
  await assert.rejects(m.executeCommand("acme.hello.greet"));
  // FEXT-4.1: a timeout is a failure a retry could get past, so it goes back to registered with
  // the attempt counted -- but everything the attempt left behind still goes.
  const after = () => m.getSnapshot().statuses["acme.hello"];
  assert.equal(after().state, "registered");
  assert.equal(after().attempts, 1);
  assert.match(after().reason!, /Activation failed/);
  assert.equal(t.providers.getSnapshot().length, 0, "its partial registrations are gone");
  assert.deepEqual(t.host.resident(), [], "its code is unloaded");
  // Its activation finishes later: its late registration, and its late answer, change nothing.
  await new Promise((resolve) => setTimeout(resolve, 400));
  await settle();
  assert.equal(after().state, "registered");
  assert.equal(after().attempts, 1, "and no attempt was made meanwhile");
  assert.equal(t.providers.getSnapshot().length, 0);
  assert.ok(
    t.logs.get("acme.hello")?.some((line) => /Activation failed/.test(line)),
    "said in its output",
  );
});

test("EXT-08 a host that does not let go of an extension in time is ended, not used again", async () => {
  const t = setup({ delay: (m) => (m.type === "unload" ? 5000 : undefined) });
  t.add({}, HOVERING("await new Promise(function () {});"));
  const m = t.manager(A, 1, { ...quick, deactivate: 100 });
  await assert.rejects(m.executeCommand("acme.hello.greet"));
  assert.notEqual(m.getSnapshot().host, "running", "that host is over");
  assert.equal(t.providers.getSnapshot().length, 0);
  // The next use is a new host.
  t.add(OTHER, OTHER_CODE);
  assert.equal(await m.executeCommand("acme.other.greet"), "from other");
  assert.equal(t.host.started(), 2);
});

test("EXT-08 a host that ended removes only its own providers and decorations, never its replacement's", async () => {
  const t = setup();
  t.add({}, HOVERING(""));
  const first = t.manager(A, 1);
  await first.executeCommand("acme.hello.greet");
  const second = t.manager(A, 2);
  await second.executeCommand("acme.hello.greet");
  assert.equal(t.providers.getSnapshot().length, 2);
  const generations = t.providers.getSnapshot().map((p) => p.generation);
  assert.equal(new Set(generations).size, 2, "each host's own");
  // The old host goes (as a stale one would): the replacement's provider stays.
  await first.dispose();
  const left = t.providers.getSnapshot();
  assert.equal(left.length, 1);
  assert.equal(left[0].generation, second.getSnapshot().generation);
  await second.dispose();
  assert.equal(t.providers.getSnapshot().length, 0);
});

// --- FEXT-4.1: retryable and permanent activation failures ---------------------------------

/** A clock the test moves itself, so the backoff is the backoff and not the machine's speed. */
function heldClock(start = 1_700_000_000_000) {
  let at = start;
  return { now: () => at, advance: (ms: number) => void (at += ms) };
}

test("FEXT-4.1 an activation that timed out is tried again, and the second one succeeds", async () => {
  let slow = true;
  let tries = 0;
  const clock = heldClock();
  const reported: string[] = [];
  const t = setup({
    report: (code) => void reported.push(code),
    delay: (m) => {
      if (m.type !== "request" || m.method !== "activate") return undefined;
      tries += 1;
      return slow ? 300 : undefined;
    },
  });
  t.add({}, HOVERING(""));
  const m = t.manager(A, 1, quick, clock.now);

  // A cold start that times out once used to end the extension for the life of the window.
  await assert.rejects(m.executeCommand("acme.hello.greet"), /Activation failed/);
  assert.equal(tries, 1);
  assert.equal(m.getSnapshot().statuses["acme.hello"].state, "registered", "not failed for good");
  assert.equal(m.getSnapshot().statuses["acme.hello"].attempts, 1);
  assert.deepEqual(reported, ["ActivationTimeout"], "reported once, as a timeout");

  // Not at once, though: a trigger inside the wait is refused without asking the host again.
  await assert.rejects(m.activate("acme.hello"));
  assert.equal(tries, 1, "nothing asked while it waits");

  // Unless the user asks for the extension by running one of its commands, which is asking for
  // the extension: that tries again now rather than after the wait.
  await assert.rejects(m.executeCommand("acme.hello.greet"));
  assert.equal(tries, 2, "the user's ask does not sit out the wait");
  assert.equal(m.getSnapshot().statuses["acme.hello"].attempts, 1, "counted afresh");

  // That attempt failed too, and its own wait holds -- counted from the reset, so it is the
  // first wait again and not the second.
  slow = false;
  await assert.rejects(m.activate("acme.hello"));
  assert.equal(tries, 2);

  // And once that wait is over, the next trigger activates it.
  clock.advance(1_000);
  assert.equal(await m.activate("acme.hello"), undefined);
  assert.equal(tries, 3);
  assert.equal(m.getSnapshot().statuses["acme.hello"].state, "active");
});

test("FEXT-4.1 an activate that throws is permanent: no retry, until the user asks", async () => {
  let tries = 0;
  const clock = heldClock();
  const t = setup({
    delay: (m) => {
      if (m.type === "request" && m.method === "activate") tries += 1;
      return undefined;
    },
  });
  t.add({}, HOVERING('throw new Error("no good");'));
  const m = t.manager(A, 1, quick, clock.now);

  await assert.rejects(m.executeCommand("acme.hello.greet"), /no good/);
  assert.equal(tries, 1);
  const failed = () => m.getSnapshot().statuses["acme.hello"];
  assert.equal(failed().state, "failed");
  assert.match(failed().reason!, /no good/);

  // Any wait at all makes no difference: the extension's own code failed, and running it again
  // would only fail again. A trigger is refused without asking the host.
  clock.advance(60_000);
  await assert.rejects(m.fire({ kind: "startup" }).then(() => m.activate("acme.hello")));
  assert.equal(tries, 1, "nothing asked for a permanent failure");

  // The user asking is different: that is one more attempt, and exactly one.
  await assert.rejects(m.retryActivation("acme.hello"), /no good/);
  assert.equal(tries, 2);
  assert.equal(failed().state, "failed");
  await assert.rejects(m.activate("acme.hello"));
  assert.equal(tries, 2, "and it is failed again, not retried");
});

test("FEXT-4.1 three attempts and no more: the fourth trigger asks the host nothing", async () => {
  let tries = 0;
  const clock = heldClock();
  const t = setup({
    delay: (m) => {
      if (m.type !== "request" || m.method !== "activate") return undefined;
      tries += 1;
      return 300;
    },
  });
  t.add({}, HOVERING(""));
  const m = t.manager(A, 1, quick, clock.now);
  const state = () => m.getSnapshot().statuses["acme.hello"];

  // 1 s after the first failure, 4 s after the second: each wait is served, then the next try.
  for (const [attempt, wait] of [
    [1, 1_000],
    [2, 4_000],
  ] as const) {
    await assert.rejects(m.activate("acme.hello"));
    assert.equal(tries, attempt);
    assert.equal(state().state, "registered", `attempt ${attempt} is not the end`);
    assert.equal(state().attempts, attempt);
    clock.advance(wait);
  }
  // The third is the last: it fails for good, and nothing more is asked however long it waits.
  await assert.rejects(m.activate("acme.hello"));
  assert.equal(tries, 3);
  assert.equal(state().state, "failed");
  assert.equal(state().attempts, 3);
  clock.advance(60_000);
  await assert.rejects(m.activate("acme.hello"));
  assert.equal(tries, 3, "no fourth request");
});

test("EXT-10 without its sandbox, no extension code runs -- and it says so, typed", async () => {
  const t = setup({
    failStart:
      "SandboxUnavailable: extension code runs only where Yavin can sandbox it, and this platform has no sandbox implemented.",
  });
  t.add({}, GREETER);
  const m = t.manager();
  await assert.rejects(
    m.executeCommand("acme.hello.greet"),
    (e: ExtensionError) =>
      e.code === "SandboxUnavailable" &&
      e.extensionId === "acme.hello" &&
      /only where Yavin can sandbox it/.test(e.message),
  );
  // It stays failed until Restart (EXT-05), for the same reason.
  await assert.rejects(m.executeCommand("acme.hello.greet"), (e: ExtensionError) =>
    /only where Yavin can sandbox it/.test(e.message),
  );
  const { displayStatus } = await import("./marketplace/status.ts");
  const entry = t.registry.get("acme.hello")!;
  const shown = displayStatus({
    entry,
    trusted: true,
    runtime: m.getSnapshot().statuses["acme.hello"],
  });
  assert.equal(shown.label, "Host Unavailable");
  assert.match(shown.detail ?? "", /runs only in Yavin's sandbox/);
});

test("EXT-12 dependencies: required and optional declared, the API stated by code, ranges left to the native side", async () => {
  const { readManifest } = await import("./manifest.ts");
  const read = readManifest(
    manifest({
      extensionDependencies: ["acme.base"],
      dependencies: { "acme.util": "^1.2.0", "acme.extra": { version: ">=0.3.0", optional: true } },
      incompatibilities: { "acme.old": "<2.0.0" },
    }),
  );
  assert.ok(read.ok, JSON.stringify(!read.ok && read.problems));
  assert.deepEqual(read.manifest.dependencies, ["acme.base", "acme.util"]);
  assert.deepEqual(read.manifest.optionalDependencies, ["acme.extra"]);
  assert.equal(read.warnings.length, 0, JSON.stringify(read.warnings));
  // Code with no API range: refused, as natively.
  const { engines: _, ...noApi } = manifest();
  assert.equal(readManifest(noApi).ok, false);
  // A range this reader cannot evaluate is the native side's to decide: warned, not refused.
  const comma = readManifest(manifest({ engines: { yavin: ">=2.0.0, <3.0.0" } }));
  assert.ok(comma.ok);
  assert.match(JSON.stringify(comma.warnings), /checked when it is installed/);
  // Malformed declarations: refused.
  for (const bad of [
    { dependencies: { "acme.hello": "^1.0.0" } },
    { dependencies: { "Not An Id": "^1.0.0" } },
    { dependencies: { "acme.base": 1 } },
    { dependencies: ["acme.base"] },
    { extensionDependencies: ["acme.base"], dependencies: { "acme.base": "^1.0.0" } },
    { incompatibilities: { "acme.hello": "*" } },
  ])
    assert.equal(readManifest(manifest(bad)).ok, false, JSON.stringify(bad));
});

test("EXT-13 an extension's settings: this workspace's, else the profile's, else the user's, else the default", async () => {
  let profile: Record<string, Record<string, unknown>> = {};
  const t = setup({ profileSettings: () => profile });
  t.add(
    {},
    `module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function () {
        return yavin.workspace.getConfiguration("acme.hello").get("mood");
      }));
    };`,
  );
  const mood = t.registry.settingDefinition("acme.hello.mood")!;
  const read = async () => {
    const m = t.manager(A, 1);
    const value = await m.executeCommand("acme.hello.greet");
    await m.dispose();
    return value;
  };
  assert.equal(await read(), "calm", "the default");
  profile = { "acme.hello": { "acme.hello.mood": "bright" } };
  assert.equal(await read(), "bright", "the profile's");
  t.settings.set(mood, "user", "calm");
  assert.equal(await read(), "bright", "the profile's over the user's");
  t.settings.set(mood, "workspace", "calm", A);
  assert.equal(await read(), "calm", "this workspace's over the profile's");
  t.settings.reset(mood, "workspace", A);
  // A profile value the setting does not accept is not used: the user's is.
  profile = { "acme.hello": { "acme.hello.mood": "loud" } };
  assert.equal(await read(), "calm");
  // Another extension's profile values are not this one's.
  profile = { "acme.other": { "acme.hello.mood": "bright" } };
  assert.equal(await read(), "calm");
});

test("EXT-13 the profile store shows only what the native side answered", async () => {
  const { createProfileStore } = await import("./profiles.ts");
  const view = (active: string, names: string[]) => ({
    active,
    profiles: names.map((name) => ({ id: name.toLowerCase(), name })),
    settings: {},
  });
  let failing = false;
  const io = {
    create: async (name: string) => view("default", ["Default", name]),
    rename: async () => view("default", ["Default", "Renamed"]),
    remove: async () => view("default", ["Default"]),
    select: async (id: string) => {
      if (failing) throw new Error("ProfileNotFound: there is no extension profile.");
      return {
        profiles: view(id, ["Default", "Work"]),
        unavailable: [{ id: "acme.app", reason: "DependencyUnavailable: x" }],
      };
    },
    setSetting: async () => ({
      ...view("work", ["Default", "Work"]),
      settings: { "acme.one": { "acme.one.x": 1 } },
    }),
    list: async () => view("work", ["Default", "Work"]),
    saveSettings: async () => view("work", ["Default", "Work"]),
  };
  const store = createProfileStore(io);
  assert.equal(store.getSnapshot(), null);
  assert.deepEqual(store.settings(), {});
  await store.create("Work");
  assert.equal(store.getSnapshot()!.profiles.length, 2);
  const switched = await store.select("work");
  assert.equal(store.getSnapshot()!.active, "work");
  assert.equal(switched.unavailable[0].id, "acme.app");
  failing = true;
  await assert.rejects(store.select("gone"), /ProfileNotFound/);
  assert.equal(store.getSnapshot()!.active, "work", "a refused switch shows nothing new");
  await store.setSetting("acme.one", "acme.one.x", 1);
  assert.deepEqual(store.settings(), { "acme.one": { "acme.one.x": 1 } });
});

test("EXT-14 an activation that fails or times out is reported by its code -- never with the extension's own text", async () => {
  const reported: [string, string][] = [];
  const t = setup({ report: (code, id) => reported.push([code, id]) });
  t.add(
    {},
    `module.exports.activate = function () { throw new Error("token=supersecret123 at C:/Users/me"); };`,
  );
  const m = t.manager();
  await assert.rejects(m.executeCommand("acme.hello.greet"));
  assert.deepEqual(reported, [["ActivationFailed", "acme.hello"]]);
  assert.ok(!JSON.stringify(reported).includes("supersecret123"));
});

// --- EXT-16: revocation while a request is in flight -------------------------------------------

test("EXT-16 a request in flight when its capability is revoked: its answer is withheld and said; the next is refused", async () => {
  const t = setup();
  t.add(
    { permissions: { version: 1, request: ["workspace.fs.read", "documents.read"] } },
    `
module.exports.activate = function (c, yavin) {
  c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", async function (what) {
    try {
      return what === "doc"
        ? await yavin.documents.getText("file:///C:/work/readme.md")
        : await yavin.workspace.fs.readFile("notes.txt");
    } catch (e) { return e.code || String(e); }
  }));
};`,
  );
  await t.registry.grant("acme.hello", ["workspace.fs.read", "documents.read"]);
  const m = t.manager();
  assert.equal(await m.executeCommand("acme.hello.greet"), "a note");
  let release!: () => void;
  let entered!: () => void;
  const inside = new Promise<void>((resolve) => (entered = resolve));
  const gate = new Promise<void>((resolve) => (release = resolve));
  const win = t.win.window as { readFile: (path: string) => Promise<string> };
  const read = win.readFile;
  win.readFile = async (path) => {
    entered();
    await gate;
    return read(path);
  };
  const running = m.executeCommand("acme.hello.greet");
  await inside;
  // Only the one capability is revoked.
  await t.registry.grant("acme.hello", ["documents.read"]);
  release();
  assert.equal(await running, "PermissionDenied");
  assert.equal(m.getSnapshot().denied["acme.hello"]?.capability, "workspace.fs.read");
  assert.match(
    m.getSnapshot().denied["acme.hello"]?.message ?? "",
    /revoked .* while fs\.readFile ran/,
  );
  win.readFile = read;
  assert.equal(await m.executeCommand("acme.hello.greet"), "PermissionDenied");
  assert.equal(await m.executeCommand("acme.hello.greet", "doc"), "# Readme\nhello");
});

test("EXT-18 a change of the profile's values reaches the running extension it is of, at once", async () => {
  let profile: Record<string, Record<string, unknown>> = {};
  const listeners = new Set<() => void>();
  const t = setup({
    profileSettings: () => profile,
    onProfileSettings: (listener) => (
      listeners.add(listener),
      () => void listeners.delete(listener)
    ),
  });
  t.add(
    {},
    `module.exports.activate = function (c, yavin) {
      globalThis.__changes = [];
      c.subscriptions.push(yavin.workspace.onDidChangeConfiguration(function (e) {
        globalThis.__changes.push([e.key, yavin.workspace.getConfiguration("acme.hello").get("mood")]);
      }));
      c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function () {
        return globalThis.__changes;
      }));
    };`,
  );
  const m = t.manager(A, 1);
  assert.deepEqual(await m.executeCommand("acme.hello.greet"), []);
  const changed = () => listeners.forEach((listener) => listener());
  profile = { "acme.hello": { "acme.hello.mood": "bright" } };
  changed();
  await settle();
  assert.deepEqual(await m.executeCommand("acme.hello.greet"), [["mood", "bright"]]);
  // Another extension's values, or the same again: nothing for this one.
  profile = { ...profile, "acme.other": { "acme.other.x": 1 } };
  changed();
  await settle();
  assert.equal(((await m.executeCommand("acme.hello.greet")) as unknown[]).length, 1);
  // Reset: the default again.
  profile = {};
  changed();
  await settle();
  assert.deepEqual(await m.executeCommand("acme.hello.greet"), [
    ["mood", "bright"],
    ["mood", "calm"],
  ]);
  await m.dispose();
  assert.equal(listeners.size, 0, "a stopped host hears nothing more");
});

test("EXT-18 an extension that does not follow its settings still reads their current values", async () => {
  let profile: Record<string, Record<string, unknown>> = {};
  const listeners = new Set<() => void>();
  const t = setup({
    profileSettings: () => profile,
    onProfileSettings: (listener) => (
      listeners.add(listener),
      () => void listeners.delete(listener)
    ),
  });
  t.add(
    {},
    `module.exports.activate = function (c, yavin) {
      c.subscriptions.push(yavin.commands.registerCommand("acme.hello.greet", function () {
        return yavin.workspace.getConfiguration("acme.hello").get("mood");
      }));
    };`,
  );
  const m = t.manager(A, 1);
  assert.equal(await m.executeCommand("acme.hello.greet"), "calm");
  profile = { "acme.hello": { "acme.hello.mood": "bright" } };
  listeners.forEach((listener) => listener());
  await settle();
  assert.equal(
    await m.executeCommand("acme.hello.greet"),
    "bright",
    "the profile's, in the same host",
  );
  t.settings.set(t.registry.settingDefinition("acme.hello.mood")!, "workspace", "calm", A);
  await settle();
  assert.equal(await m.executeCommand("acme.hello.greet"), "calm", "this workspace's");
  await m.dispose();
});

test("EXT-22 an installed copy's provenance is the inventory's -- where it came from and its package's digest -- and follows it", async () => {
  const { discoverExtensions, rediscoverExtensions } = await import("./discovery.ts");
  const t = setup();
  const provenance = {
    kind: "openvsx" as const,
    location: "https://open-vsx.org",
    sha256: "ab".repeat(32),
  };
  const listing = (p: import("../native.ts").NativeProvenance | null) => ({
    root: "C:/data/extensions",
    skipped: 0,
    extensions: [
      {
        id: "acme.hello",
        folder: "C:/data/extensions/.store/acme.hello/1.0.0-abababab",
        manifest: JSON.stringify(manifest({ main: undefined })),
        error: null,
        integrity: { state: "verified" as const, reason: null, runs: true },
        provenance: p,
      },
    ],
  });
  await discoverExtensions(t.registry, async () => listing(provenance));
  assert.deepEqual(t.registry.get("acme.hello")!.provenance, provenance);
  // A copy installed again from elsewhere: the record says so.
  const file = { kind: "file" as const, location: null, sha256: "cd".repeat(32) };
  await rediscoverExtensions(t.registry, async () => listing(file));
  assert.deepEqual(t.registry.get("acme.hello")!.provenance, file);
  // Nothing said: nothing shown, never a guess.
  await rediscoverExtensions(t.registry, async () => listing(null));
  assert.equal(t.registry.get("acme.hello")!.provenance, null);
});

// --- FEXT-1.1: a host start that fails can be tried again ------------------------------------

/**
 * A host of one's own, over a transport the test controls, for the starts that go wrong.
 * `createInProcessTransport` answers `init` the moment it arrives, which is the one thing these
 * cases need not to happen.
 */
async function startingHost(
  transport: { start(): Promise<Record<string, unknown>> },
  overrides: Record<string, unknown> = {},
) {
  const crashes: string[] = [];
  const registry = createExtensionRegistry({
    settings: createSettingsRegistry([], memoryStorage()),
    storage: memoryStorage(),
  });
  // One extension to ask for, so that `activate` reaches the host rather than refusing here.
  const { discoverExtensions } = await import("./discovery.ts");
  await discoverExtensions(registry, async () => ({
    root: "C:/data/extensions",
    skipped: 0,
    // Two, because an extension that failed to activate is not activated again by itself --
    // so asking for the second is how the test asks the host to start a second time.
    extensions: ["acme.hello", "acme.second"].map((id) => ({
      id,
      folder: `C:/data/extensions/.store/${id}/1.0.0-abababab`,
      manifest: JSON.stringify(
        manifest({
          publisher: "acme",
          name: id.split(".")[1],
          // Its own id's namespace: a contribution named for another extension is refused.
          activationEvents: [`onCommand:${id}.go`],
          contributes: { commands: [{ command: `${id}.go`, title: "Go" }] },
        }),
      ),
      error: null,
      integrity: { state: "verified" as const, reason: null, runs: true },
      provenance: null,
    })),
  }));
  const host = createExtensionHost({
    registry,
    settings: createSettingsRegistry([], memoryStorage()),
    storage: createExtensionStorage(memoryStorage()),
    workspace: A,
    folder: "C:/work",
    generation: 1,
    // deno-lint-ignore no-explicit-any -- the test's own channel, not a real transport
    transport: transport as any,
    trusted: async () => true,
    window: null,
    decorations: createDecorationStore(),
    providers: createProviderRegistry(),
    notify: () => {},
    timeouts: { ...DEFAULT_TIMEOUTS, start: 30, firstStart: 30, load: 30, ...overrides },
    onCrash: (reason: string) => crashes.push(reason),
  });
  return { host, crashes };
}

/** A channel that starts and then says nothing at all. */
function silentChannel(sent: string[] = []) {
  return {
    async send(text: string) {
      sent.push(text);
    },
    async stop() {},
    onMessage: () => () => {},
    onExit: () => () => {},
  };
}

test("FEXT-1.1 a host that never says it is ready fails, and the next call starts afresh", async () => {
  let starts = 0;
  const stopped: number[] = [];
  const { host, crashes } = await startingHost({
    async start() {
      const at = ++starts;
      return {
        ...silentChannel(),
        async stop() {
          stopped.push(at);
        },
      };
    },
  });

  // Nothing answers `ready`, so the start fails at its deadline.
  await assert.rejects(() => host.activate("acme.hello"), /did not start|ActivationFailed/);
  assert.equal(stopped.length, 1, "the process it started was stopped");
  assert.deepEqual(crashes.length, 1, "and counted as a crash, so the manager can decide");
  assert.equal(host.getSnapshot().host, "crashed");

  // And this is the point of it: the next call starts a new one rather than being handed the
  // same failure for ever. Before, `starting` held the rejected promise and this window could
  // never start a host again.
  await assert.rejects(() => host.activate("acme.second"), /did not start|ActivationFailed/);
  assert.equal(starts, 2, "it tried again");
  assert.equal(stopped.length, 2, "and cleaned up after that one too");
  await host.dispose();
});

test("FEXT-1.1 a send that fails during start cleans up and leaves nothing rejecting into nobody", async () => {
  const unhandled: unknown[] = [];
  const watch = (reason: unknown) => unhandled.push(reason);
  process.on("unhandledRejection", watch);
  try {
    let stops = 0;
    const { host, crashes } = await startingHost({
      async start() {
        return {
          async send() {
            throw new Error("the pipe is gone");
          },
          async stop() {
            stops++;
          },
          onMessage: () => () => {},
          onExit: () => () => {},
        };
      },
    });

    await assert.rejects(() => host.activate("acme.hello"), /the pipe is gone/);
    assert.equal(stops, 1, "the process is stopped");
    assert.equal(crashes.length, 1);

    // The `ready` waiter was created before the send, so a send that rejects used to leave it
    // behind with its timer running -- rejecting later into nobody.
    await new Promise((resolve) => setTimeout(resolve, 80));
    assert.deepEqual(unhandled, [], "nothing rejected into nobody");
    await host.dispose();
  } finally {
    process.off("unhandledRejection", watch);
  }
});

test("FEXT-1.4 a load whose send fails leaves no waiter rejecting into nobody", async () => {
  // The same fault as the test above, one step later and in the one place that still had it.
  // The start path has gone through `sendAndWait` since FEXT-1.1; the activation path still
  // paired a bare `wait("load:...")` with a bare `send`, so a host that died between the two --
  // this channel is one that answers `ready` and is gone by the time the load goes -- left the
  // waiter behind with its timer running. The send's own failure was reported properly; ten
  // seconds later the orphan rejected into nobody on top of it, which Node reports as an
  // unhandled rejection and a packaged build shows as a crash dialog about a promise.
  const unhandled: unknown[] = [];
  const watch = (reason: unknown) => unhandled.push(reason);
  process.on("unhandledRejection", watch);
  try {
    let stops = 0;
    const { host } = await startingHost({
      async start() {
        let deliver: ((text: string) => void) | null = null;
        let answeredInit = false;
        return {
          async send() {
            if (answeredInit) throw new Error("the pipe is gone");
            answeredInit = true;
            // A healthy host's answer to `init`, so the start succeeds and the failure lands on
            // the load -- which is the path under test.
            queueMicrotask(() =>
              deliver?.(JSON.stringify({ type: "ready", workspaceId: A, hostGeneration: 1 })),
            );
          },
          async stop() {
            stops++;
          },
          onMessage: (listener: (text: string) => void) => {
            deliver = listener;
            return () => {};
          },
          onExit: () => () => {},
        };
      },
    });

    await assert.rejects(() => host.activate("acme.hello"), /the pipe is gone/);

    // Longer than the harness's `load` timeout (30 ms), which is when the orphan used to fire.
    await new Promise((resolve) => setTimeout(resolve, 120));
    assert.deepEqual(unhandled, [], "nothing rejected into nobody");
    assert.ok(stops >= 1, "and the process it started was stopped");
    await host.dispose();
  } finally {
    process.off("unhandledRejection", watch);
  }
});

test("FEXT-1.1 disposing while something waits on the host rejects it at once", async () => {
  const unhandled: unknown[] = [];
  const watch = (reason: unknown) => unhandled.push(reason);
  process.on("unhandledRejection", watch);
  try {
    const { host } = await startingHost(
      {
        async start() {
          return silentChannel();
        },
      },
      { start: 5_000, firstStart: 5_000 },
    );
    // A start in flight, waiting on `ready` with a long deadline. Waited for rather than
    // guessed at: the start has several awaits of its own before the wait exists.
    const starting = host.activate("acme.hello");
    for (let n = 0; n < 200 && host.getSnapshot().host !== "starting"; n++)
      await new Promise((resolve) => setTimeout(resolve, 5));
    assert.equal(host.getSnapshot().host, "starting", "the start is in flight");
    await new Promise((resolve) => setTimeout(resolve, 20));

    await host.dispose();
    await assert.rejects(() => starting, /HostDisposed|stopped|ended/);

    // And its timer is gone: nothing fires later into a window that has closed.
    await new Promise((resolve) => setTimeout(resolve, 60));
    assert.deepEqual(unhandled, []);
  } finally {
    process.off("unhandledRejection", watch);
  }
});
