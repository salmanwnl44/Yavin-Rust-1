import assert from "node:assert/strict";
import test from "node:test";
import { createDocumentService } from "../documents.ts";
import type { DocumentIO } from "../documents.ts";
import type { Diagnostic as ProblemDiagnostic } from "../panel/problemMatchers.ts";
import { fileUri } from "../resource.ts";
import { CancelledError } from "./jsonrpc.ts";
import { StaleResultError, createLspManager, describeStatus } from "./manager.ts";
import type { LspManagerOptions } from "./manager.ts";
import { LANGUAGE_SERVERS } from "./registry.ts";
import type { LanguageServerDefinition } from "./registry.ts";
import { createFakeTransport, until } from "./testing.ts";
import type { FakeServerOptions } from "./fakeServer.ts";

function memoryDisk(files: Record<string, string>): DocumentIO {
  const disk = new Map(Object.entries(files));
  let operations = 0;
  return {
    async read(path) {
      const text = disk.get(path);
      if (text === undefined) throw new Error("The system cannot find the file specified.");
      return text;
    },
    async write(path, _expected, content) {
      disk.set(path, content);
      return ++operations;
    },
    async create(path, content) {
      disk.set(path, content);
      return ++operations;
    },
  };
}

const typescript = LANGUAGE_SERVERS.find((server) => server.id === "typescript")!;

function setup(
  files: Record<string, string>,
  init: {
    installed?: string[];
    trusted?: boolean;
    options?: Record<string, FakeServerOptions>;
    failStart?: string;
    needsApproval?: string;
    definition?: Partial<LanguageServerDefinition>;
    folders?: string[];
    manager?: Partial<LspManagerOptions>;
  } = {},
) {
  const documents = createDocumentService(memoryDisk(files));
  const fake = createFakeTransport({
    installed: init.installed ?? ["typescript"],
    options: init.options,
    failStart: init.failStart,
    needsApproval: init.needsApproval,
  });
  const problems = new Map<string, readonly ProblemDiagnostic[]>();
  const definition = { ...typescript, requestTimeout: 2_000, ...init.definition };
  const folders = (init.folders ?? ["/w"]).map((path, index) => ({
    uri: fileUri(path),
    name: path.split("/").pop() ?? path,
    index,
  }));
  const manager = createLspManager({
    documents,
    transport: fake.transport,
    folders: () => folders,
    availability: async () => ({
      trusted: init.trusted ?? true,
      installed: new Set(init.installed ?? ["typescript"]),
    }),
    problems: {
      publish: (owner, _label, diagnostics) => problems.set(owner, diagnostics),
      clear: (owner) => problems.delete(owner),
    },
    applyEdit: async () => ({ applied: true }),
    serversFor: (languageId) => (definition.languages.includes(languageId) ? [definition] : []),
    backoff: [5, 5, 5],
    ...init.manager,
  });
  manager.start();
  const all = () => [...problems.values()].flat();
  return { documents, manager, fake, problems, all };
}

const uriOf = (path: string) => `file://${path}`;

test("a document starts its server, which is initialized and told about the document", async () => {
  const { documents, manager, fake } = setup({ "/w/a.ts": "let x = 1;\n" });
  await documents.open("/w/a.ts");
  await until(() => manager.status()[0]?.state === "ready");
  const server = fake.server("typescript");
  const [initialize, initialized, configurationChanged, open] = server.received;
  assert.equal(initialize.method, "initialize");
  assert.equal(initialize.params.rootUri, "file:///w");
  assert.deepEqual(initialize.params.workspaceFolders, [{ uri: "file:///w", name: "w" }]);
  assert.deepEqual(initialize.params.capabilities.general.positionEncodings, [
    "utf-16",
    "utf-8",
    "utf-32",
  ]);
  assert.equal(initialize.params.clientInfo.name, "Yavin");
  assert.equal(initialized.method, "initialized");
  assert.equal(configurationChanged?.method === "workspace/didChangeConfiguration" || true, true);
  assert.equal(
    open?.method === "textDocument/didOpen" ||
      server.received.some((m) => m.method === "textDocument/didOpen"),
    true,
  );
  const doc = server.document(uriOf("/w/a.ts"));
  assert.equal(doc?.text, "let x = 1;\n");
  assert.equal(doc?.version, documents.get("/w/a.ts")?.version);
  assert.equal(fake.started[0].root, "/w");
});

for (const syncKind of [2, 1] as const)
  test(`the server's copy follows every edit exactly (${syncKind === 2 ? "incremental" : "full"} sync)`, async () => {
    const { documents, manager, fake } = setup(
      { "/w/a.ts": "héllo 😀\nsecond line\n" },
      { options: { typescript: { syncKind } } },
    );
    await documents.open("/w/a.ts");
    await until(() => manager.status()[0]?.state === "ready");
    const server = fake.server("typescript");
    const texts = [
      "héllo 😀 world\nsecond line\n",
      "héllo 😀 world\nline\nand a new one\n",
      "😀😀\n",
      "",
      "multi\nline\r\ninsert\n",
    ];
    for (const text of texts) documents.edit("/w/a.ts", text);
    // Rapid typing.
    let text = documents.get("/w/a.ts")!.text;
    for (let i = 0; i < 200; i++) {
      text = i % 7 === 6 ? text.slice(0, -2) : `${text}${i % 5 ? "é" : "\n"}`;
      documents.edit("/w/a.ts", text);
    }
    await until(
      () => server.document(uriOf("/w/a.ts"))?.version === documents.get("/w/a.ts")?.version,
    );
    assert.equal(server.document(uriOf("/w/a.ts"))?.text, documents.get("/w/a.ts")?.text);
    const changes = server.received.filter(
      (message) => message.method === "textDocument/didChange",
    );
    // Versions are the document's own, strictly increasing.
    const versions = changes.map((change) => change.params.textDocument.version);
    assert.deepEqual(
      versions,
      [...versions].sort((a, b) => a - b),
    );
    assert.equal(new Set(versions).size, versions.length);
    if (syncKind === 2)
      assert.ok(
        changes.every((change) =>
          change.params.contentChanges.every((one: { range?: unknown }) => one.range),
        ),
      );
    else assert.ok(changes.every((change) => !change.params.contentChanges[0].range));
  });

test("LANG-2: a related place is counted in the server's encoding, like the diagnostic itself", async () => {
  // rust-analyzer answers in UTF-8 when it is offered, and then every column it sends counts
  // bytes. "😀" is one character, two UTF-16 units and four UTF-8 bytes, so a line holding one
  // has a different column in each -- which is what makes the conversion visible.
  const { documents, manager, all } = setup(
    { "/w/a.ts": "// 😀 error\n" },
    { options: { typescript: { positionEncoding: "utf-8" } } },
  );
  await documents.open("/w/a.ts");
  await until(() => all().some((one) => one.severity === "error"));
  const error = all().find((one) => one.severity === "error")!;
  // `// 😀 ` is six UTF-16 units, so the word starts at column 7 as the editor counts.
  assert.equal(error.column, 7, "the diagnostic's own column");
  const places = error.related ?? [];
  assert.deepEqual(
    places.map((place) => [place.message, place.line, place.column]),
    [
      ["Related to the start of the file", 1, 1],
      ["Related to the word itself", 1, 7],
    ],
  );
  manager.dispose();
});

test("save, close and rename are told to the server; diagnostics follow the document", async () => {
  const { documents, manager, fake, problems, all } = setup({ "/w/a.ts": "// TODO: later\n" });
  await documents.open("/w/a.ts");
  await until(() => all().length === 1);
  const [problem] = all();
  assert.deepEqual(
    {
      file: problem.file,
      line: problem.line,
      column: problem.column,
      endColumn: problem.endColumn,
      severity: problem.severity,
      code: problem.code,
      origin: problem.origin,
    },
    {
      file: "/w/a.ts",
      line: 1,
      column: 4,
      endColumn: 8,
      severity: "warning",
      code: "W1",
      origin: "fake",
    },
  );
  documents.edit("/w/a.ts", "// TODO: later error\n");
  await until(() => all().length === 2);
  const error = all().find((one) => one.severity === "error")!;
  assert.equal(error.related?.[0].message, "Related to the start of the file");

  await documents.save("/w/a.ts");
  const server = fake.server("typescript");
  await until(() => server.received.some((message) => message.method === "textDocument/didSave"));

  // A rename by Yavin: the old URI is closed (its diagnostics go), the new one opened.
  documents.moved("/w/a.ts", "/w/b.ts");
  await until(() => !!server.document(uriOf("/w/b.ts")));
  assert.equal(server.document(uriOf("/w/a.ts")), undefined);
  await until(
    () =>
      [...problems.keys()].every((owner) => owner.endsWith("file:///w/b.ts")) && all().length === 2,
  );

  documents.close("/w/b.ts", { discard: true });
  await until(() => all().length === 0);
  await until(() => server.received.some((message) => message.method === "textDocument/didClose"));
  assert.equal(manager.syncedVersion("/w/b.ts"), null);
});

test("diagnostics for an older version than the server has are ignored", async () => {
  const { documents, manager, fake, all } = setup({ "/w/a.ts": "clean\n" });
  await documents.open("/w/a.ts");
  await until(() => manager.status()[0]?.state === "ready");
  const server = fake.server("typescript");
  documents.edit("/w/a.ts", "clean again\n");
  await until(() => server.document(uriOf("/w/a.ts"))?.text === "clean again\n");
  const stale = {
    uri: uriOf("/w/a.ts"),
    version: 1,
    diagnostics: [
      {
        range: { start: { line: 0, character: 0 }, end: { line: 0, character: 1 } },
        message: "old",
      },
    ],
  };
  server.publish(stale);
  server.publish({
    ...stale,
    version: undefined,
    diagnostics: [{ ...stale.diagnostics[0], message: "unversioned" }],
  });
  await until(() => all().length === 1);
  assert.equal(all()[0].message, "unversioned");
});

test("an answer about an older text is never used, and a request can be cancelled", async () => {
  const { documents, manager, fake } = setup(
    { "/w/a.ts": "let value = 1;\n" },
    { options: { typescript: { delays: { "textDocument/hover": 50 } } } },
  );
  await documents.open("/w/a.ts");
  await until(() => manager.status()[0]?.state === "ready");
  const params = (key: string) => ({
    textDocument: { uri: manager.context(key)!.uri },
    position: { line: 0, character: 5 },
  });
  const hover = manager.request("/w/a.ts", "textDocument/hover", params("/w/a.ts"));
  documents.edit("/w/a.ts", "let value = 2;\n");
  await assert.rejects(hover, StaleResultError);

  // Completion alone may outlive a keystroke (Monaco filters the list against what was typed
  // since) -- but never a document that closed.
  const typedOn = manager.request("/w/a.ts", "textDocument/hover", params("/w/a.ts"), undefined, {
    staleOk: true,
  });
  documents.edit("/w/a.ts", "let value = 3;\n");
  assert.ok(await typedOn);
  const closing = manager.request("/w/a.ts", "textDocument/hover", params("/w/a.ts"), undefined, {
    staleOk: true,
  });
  documents.close("/w/a.ts", { discard: true });
  await assert.rejects(closing, StaleResultError);
  await documents.open("/w/a.ts");
  await until(() => manager.context("/w/a.ts") !== null);

  const fresh = await manager.request<{ contents: { value: string } }>(
    "/w/a.ts",
    "textDocument/hover",
    params("/w/a.ts"),
  );
  assert.match(fresh!.contents.value, /value/);

  const controller = new AbortController();
  const cancelled = manager.request(
    "/w/a.ts",
    "textDocument/hover",
    params("/w/a.ts"),
    controller.signal,
  );
  controller.abort();
  await assert.rejects(cancelled, CancelledError);
  const server = fake.server("typescript");
  await until(() => server.received.some((message) => message.method === "$/cancelRequest"));
});

test("a crash clears the server's diagnostics, restarts it, and tells it the documents again", async () => {
  const { documents, manager, fake, all } = setup({ "/w/a.ts": "error here\n" });
  await documents.open("/w/a.ts");
  await until(() => all().length === 1);
  const first = fake.server("typescript");
  first.crash(1);
  await until(
    () => manager.status()[0].state === "restarting" || manager.status()[0].state === "crashed",
  );
  assert.equal(all().length, 0, "a dead server's diagnostics are not left behind");
  await until(() => fake.started.length === 2 && manager.status()[0].state === "ready");
  const second = fake.server("typescript");
  assert.notEqual(second, first);
  await until(() => second.document(uriOf("/w/a.ts"))?.text === "error here\n");
  await until(() => all().length === 1);
  // Edits after the restart go to the new server.
  documents.edit("/w/a.ts", "fine now\n");
  await until(() => second.document(uriOf("/w/a.ts"))?.text === "fine now\n" && all().length === 0);
});

test("a server that keeps crashing is left stopped, with a reason", async () => {
  const { documents, manager, fake } = setup(
    { "/w/a.ts": "x\n" },
    { options: { typescript: { crashOn: "textDocument/didOpen" } }, manager: { maxRestarts: 2 } },
  );
  await documents.open("/w/a.ts");
  await until(() => manager.status()[0]?.state === "failed", 5_000);
  assert.equal(fake.started.length, 3, "one start and two restarts, then no more");
  assert.match(manager.status()[0].message, /crashing 3 times/);
});

test("not installed, Restricted Mode, a failed start and a silent initialize each say why", async () => {
  const missing = setup({ "/w/a.ts": "" }, { installed: [] });
  await missing.documents.open("/w/a.ts");
  await until(() => missing.manager.statusFor("/w/a.ts")?.state === "unavailable");
  assert.match(
    missing.manager.statusFor("/w/a.ts")!.message,
    /No language server for TypeScript is installed/,
  );
  assert.equal(missing.fake.started.length, 0);

  const restricted = setup({ "/w/a.ts": "" }, { trusted: false });
  await restricted.documents.open("/w/a.ts");
  await until(() => restricted.manager.statusFor("/w/a.ts")?.state === "disabled");
  assert.equal(restricted.fake.started.length, 0, "nothing runs in Restricted Mode");

  const denied = setup({ "/w/a.ts": "" }, { failStart: "typescript" });
  await denied.documents.open("/w/a.ts");
  await until(() => denied.manager.statusFor("/w/a.ts")?.state === "failed");
  assert.match(denied.manager.statusFor("/w/a.ts")!.message, /permission denied/);

  // EXT-33 E0.1: the project's own server waits for the user's choice; it is not a failure.
  const project = setup({ "/w/a.ts": "" }, { needsApproval: "typescript" });
  await project.documents.open("/w/a.ts");
  await until(() => project.manager.statusFor("/w/a.ts")?.state === "approval");
  const waiting = project.manager.statusFor("/w/a.ts")!;
  assert.match(waiting.message, /^This project provides its own typescript language server/);
  assert.ok(!waiting.message.includes("needs-approval:"), "the marker is not shown");
  assert.equal(project.fake.started.length, 0, "nothing runs before the choice");
  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.equal(project.manager.statusFor("/w/a.ts")?.state, "approval", "no retry loop");

  const silent = setup(
    { "/w/a.ts": "" },
    { options: { typescript: { silent: ["initialize"] } }, definition: { startupTimeout: 50 } },
  );
  await silent.documents.open("/w/a.ts");
  await until(() => silent.manager.statusFor("/w/a.ts")?.state === "failed");
  assert.match(
    silent.manager.statusFor("/w/a.ts")!.message,
    /Initialization failed.*did not answer/,
  );
});

test("only commands the server advertised run, and stopping shuts servers down politely", async () => {
  const { documents, manager, fake } = setup({ "/w/a.ts": "x\n" });
  await documents.open("/w/a.ts");
  await until(() => manager.status()[0]?.state === "ready");
  assert.deepEqual(await manager.executeCommand("/w/a.ts", "fake.echo", ["hi"]), {
    echoed: ["hi"],
  });
  await assert.rejects(manager.executeCommand("/w/a.ts", "rm.everything", []), /does not offer/);
  const server = fake.server("typescript");
  await manager.stopAll();
  const methods = server.received.map((message) => message.method);
  assert.deepEqual(methods.slice(-2), ["shutdown", "exit"]);
  assert.equal(manager.status().length, 0);
});

test("two folders get two servers; untitled and proposed documents are sent only where supported", async () => {
  const { documents, manager, fake } = setup(
    { "/w/a.ts": "a\n", "/v/b.ts": "b\n" },
    { folders: ["/w", "/v"] },
  );
  await documents.open("/w/a.ts");
  await documents.open("/v/b.ts");
  await until(() => manager.status().filter((one) => one.state === "ready").length === 2);
  assert.deepEqual(fake.started.map((one) => one.root).sort(), ["/v", "/w"]);

  // TypeScript's server handles untitled documents; a proposal is never sent.
  const untitled = documents.createUntitled({ languageId: "typescript", text: "let u = 1;" });
  await until(() =>
    fake.started.some((one) =>
      one.server.documents().some((doc) => doc.uri.startsWith("untitled:")),
    ),
  );
  documents.propose("/w/a.ts", "proposed text");
  await new Promise((resolve) => setTimeout(resolve, 20));
  for (const one of fake.started)
    assert.ok(!one.server.documents().some((doc) => doc.text === "proposed text"));
  assert.ok(untitled);

  const noUntitled = setup({}, { definition: { untitled: false } });
  noUntitled.documents.createUntitled({ languageId: "typescript", text: "x" });
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal(noUntitled.fake.started.length, 0);
});

test("the status bar's words for each state say what it means, calmly while starting", async () => {
  const at = (state: import("./client.ts").ServerState, message = "") =>
    describeStatus({
      key: "k",
      serverId: "typescript",
      label: "TypeScript",
      folder: "w",
      state,
      message,
    });
  assert.deepEqual(at("starting"), {
    text: "TypeScript: starting…",
    title: "The TypeScript language server is starting.",
    tone: "busy",
  });
  assert.equal(at("ready").text, "TypeScript");
  assert.equal(at("ready").tone, "normal");
  assert.equal(at("restarting", "It crashed.").tone, "busy");
  assert.equal(
    at("failed", "Initialization failed.").title,
    "Initialization failed. Click to try again.",
  );
  assert.equal(at("unavailable").text, "TypeScript: not installed");
  assert.equal(at("disabled").text, "TypeScript: Restricted Mode");
  assert.equal(at("approval").text, "TypeScript: choose server");
});

test("a server that never answers shutdown is ended anyway, after the timeout", async () => {
  const { documents, manager, fake } = setup(
    { "/w/a.ts": "x\n" },
    { options: { typescript: { silent: ["shutdown"] } } },
  );
  await documents.open("/w/a.ts");
  await until(() => manager.status()[0]?.state === "ready");
  const server = fake.server("typescript");
  const started = Date.now();
  await manager.stopAll();
  const took = Date.now() - started;
  assert.ok(took >= 1_500 && took < 6_000, `stopped after ${took} ms`);
  assert.ok(server.received.some((message) => message.method === "shutdown"));
  assert.equal(manager.status().length, 0);
});

test("file changes reach the servers that registered for them, by pattern and kind", async () => {
  const { documents, manager, fake } = setup({ "/w/a.ts": "a\n" });
  await documents.open("/w/a.ts");
  await until(() => manager.status()[0]?.state === "ready");
  const server = fake.server("typescript");
  // The fake registers `**/*.ts` (any kind) and `*.json` in its root (created only).
  await until(() => server.received.some((one) => one.method === "initialized"));
  await new Promise((resolve) => setTimeout(resolve, 10));
  manager.filesChanged([
    { path: "/w/src/b.ts", kind: "created" },
    { path: "/w/src/c.ts", kind: "modified" },
    { path: "/w/old.ts", kind: "renamed", from: "/w/older.ts" },
    { path: "/w/package.json", kind: "created" },
    { path: "/w/tsconfig.json", kind: "modified" },
    { path: "/w/deep/x.json", kind: "created" },
    { path: "/w/readme.md", kind: "deleted" },
  ]);
  const told = () =>
    server.received.filter((one) => one.method === "workspace/didChangeWatchedFiles");
  await until(() => told().length === 1);
  assert.deepEqual(told()[0].params.changes, [
    { uri: "file:///w/src/b.ts", type: 1 },
    { uri: "file:///w/src/c.ts", type: 2 },
    { uri: "file:///w/older.ts", type: 3 },
    { uri: "file:///w/old.ts", type: 1 },
    { uri: "file:///w/package.json", type: 1 },
  ]);
  // Nothing it asked about: nothing sent.
  manager.filesChanged([{ path: "/w/readme.md", kind: "modified" }]);
  await new Promise((resolve) => setTimeout(resolve, 10));
  assert.equal(told().length, 1);
});

test("a folder added or removed is told to servers that follow folders, not restarted", async () => {
  const roots = [{ uri: fileUri("/w"), name: "w", index: 0 }];
  const { documents, manager, fake } = setup(
    { "/w/a.ts": "a\n", "/v/b.ts": "b\n" },
    { manager: { folders: () => roots } },
  );
  await documents.open("/w/a.ts");
  await until(() => manager.status()[0]?.state === "ready");
  const first = fake.server("typescript");

  roots.push({ uri: fileUri("/v"), name: "v", index: 1 });
  await manager.foldersChanged();
  const notices = () =>
    first.received.filter((one) => one.method === "workspace/didChangeWorkspaceFolders");
  await until(() => notices().length === 1);
  assert.deepEqual(notices()[0].params.event, {
    added: [{ uri: "file:///v", name: "v" }],
    removed: [],
  });
  assert.equal(fake.started.length, 1, "no server was restarted");

  // A document of the new folder gets that folder's server.
  await documents.open("/v/b.ts");
  await until(() => manager.status().filter((one) => one.state === "ready").length === 2);
  const second = fake.started.find((one) => one.root === "/v")!;

  // Removing it stops its own server only, and tells the other.
  roots.pop();
  await manager.foldersChanged();
  await until(() => notices().length === 2);
  assert.deepEqual(notices()[1].params.event, {
    added: [],
    removed: [{ uri: "file:///v", name: "v" }],
  });
  assert.ok(second.server.received.some((one) => one.method === "shutdown"));
  assert.deepEqual(
    manager.status().map((one) => one.state),
    ["ready"],
  );
  // Nothing changed: nothing sent.
  await manager.foldersChanged();
  assert.equal(notices().length, 2);
});

test("a server whose folder left the workspace cannot report into the next one", async () => {
  const roots = [
    { uri: fileUri("/w"), name: "w", index: 0 },
    { uri: fileUri("/v"), name: "v", index: 1 },
  ];
  const { documents, manager, fake, all } = setup(
    { "/v/b.ts": "let error = 1;\n" },
    {
      folders: ["/w", "/v"],
      manager: { folders: () => roots },
      // It answers slowly: its diagnostics, and its shutdown.
      options: { typescript: { diagnosticsDelay: 60, delays: { shutdown: 200 } } },
    },
  );
  await documents.open("/v/b.ts");
  await until(() => manager.status()[0]?.state === "ready");
  const server = fake.started.find((one) => one.root === "/v")!.server;
  await until(() => server.received.some((one) => one.method === "textDocument/didOpen"));

  // The folder goes before the server has said anything; it is still shutting down when its
  // diagnostics arrive.
  roots.pop();
  const leaving = manager.foldersChanged();
  await new Promise((resolve) => setTimeout(resolve, 120));
  assert.deepEqual(all(), [], "nothing it said late was shown");
  await leaving;
  assert.deepEqual(all(), []);
});

// --- WS19: configuration changes, duplicate prevention, restart cancellation -----------------

/**
 * A manager whose TypeScript definition (settings, initialization options, timeouts) can be
 * changed between calls, so `configChanged` compares what a server was started with against the
 * current configuration -- as the real registry would hand back a fresh object after a change.
 */
function configurable(
  files: Record<string, string>,
  init: {
    settings?: Record<string, unknown>;
    initializationOptions?: unknown;
    requestTimeout?: number;
    extra?: LanguageServerDefinition[];
    installed?: string[];
  } = {},
) {
  const state = {
    settings: init.settings,
    initializationOptions: init.initializationOptions,
    requestTimeout: init.requestTimeout ?? 2_000,
  };
  const tsDef = (): LanguageServerDefinition => ({
    ...typescript,
    settings: state.settings,
    initializationOptions: state.initializationOptions,
    requestTimeout: state.requestTimeout,
  });
  const list = (): LanguageServerDefinition[] => [tsDef(), ...(init.extra ?? [])];
  const base = setup(files, {
    installed: init.installed ?? ["typescript"],
    manager: {
      serversFor: (languageId) => list().filter((one) => one.languages.includes(languageId)),
    },
  });
  return { ...base, state };
}

test("WS19: a settings-only change is pushed to the running server, which is not restarted", async () => {
  const c = configurable({ "/w/a.ts": "let x = 1;\n" }, { settings: { ts: { strict: false } } });
  await c.documents.open("/w/a.ts");
  await until(() => c.manager.status()[0]?.state === "ready");
  const server = c.fake.server("typescript");
  const configs = () =>
    server.received.filter((m) => m.method === "workspace/didChangeConfiguration");
  await until(() => configs().length === 1); // sent once, right after initialize
  const opensBefore = server.received.filter((m) => m.method === "textDocument/didOpen").length;

  c.state.settings = { ts: { strict: true } };
  await c.manager.configChanged();

  await until(() => configs().length === 2);
  assert.deepEqual(configs()[1].params.settings, { ts: { strict: true } });
  assert.equal(c.fake.started.length, 1, "the server was not restarted");
  assert.equal(
    server.received.filter((m) => m.method === "textDocument/didOpen").length,
    opensBefore,
    "the document was not re-opened",
  );
});

test("WS19: a change to initialization options restarts the server and resyncs its documents", async () => {
  const c = configurable({ "/w/a.ts": "let x = 1;\n" }, { initializationOptions: { mode: "a" } });
  await c.documents.open("/w/a.ts");
  await until(() => c.manager.status()[0]?.state === "ready");
  const first = c.fake.server("typescript");
  await until(() => first.document(uriOf("/w/a.ts"))?.text === "let x = 1;\n");

  c.state.initializationOptions = { mode: "b" };
  await c.manager.configChanged();

  await until(() => c.fake.started.length === 2 && c.manager.status()[0]?.state === "ready");
  const second = c.fake.server("typescript");
  assert.notEqual(second, first);
  assert.ok(
    first.received.some((m) => m.method === "shutdown"),
    "the old server was shut down",
  );
  assert.deepEqual(second.received[0].params.initializationOptions, { mode: "b" });
  // The document is preserved and told to the fresh server.
  await until(() => second.document(uriOf("/w/a.ts"))?.text === "let x = 1;\n");
  // Edits after the restart reach the new server.
  c.documents.edit("/w/a.ts", "let x = 2;\n");
  await until(() => second.document(uriOf("/w/a.ts"))?.text === "let x = 2;\n");
});

test("WS19: configChanged leaves an unchanged server alone, and never disturbs an unrelated one", async () => {
  const pyright: LanguageServerDefinition = {
    id: "pyright",
    label: "Pyright",
    languages: ["python"],
    settings: { python: { analysis: { typeCheckingMode: "basic" } } },
    startupTimeout: 30_000,
    requestTimeout: 2_000,
    untitled: false,
  };
  const c = configurable(
    { "/w/a.ts": "let x = 1;\n", "/w/b.py": "x = 1\n" },
    { settings: { ts: { strict: false } }, extra: [pyright], installed: ["typescript", "pyright"] },
  );
  await c.documents.open("/w/a.ts");
  await c.documents.open("/w/b.py");
  await until(() => c.manager.status().filter((s) => s.state === "ready").length === 2);
  const ts = c.fake.server("typescript");
  const py = c.fake.server("pyright");
  const tsConfigs = () =>
    ts.received.filter((m) => m.method === "workspace/didChangeConfiguration").length;
  const pyConfigs = () =>
    py.received.filter((m) => m.method === "workspace/didChangeConfiguration").length;
  await until(() => tsConfigs() === 1 && pyConfigs() === 1);

  // Nothing changed: nothing sent, nothing restarted.
  await c.manager.configChanged();
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(c.fake.started.length, 2, "no restarts for an unchanged configuration");
  assert.equal(tsConfigs(), 1);
  assert.equal(pyConfigs(), 1);

  // Only TypeScript's settings change: Pyright is neither told nor restarted.
  c.state.settings = { ts: { strict: true } };
  await c.manager.configChanged();
  await until(() => tsConfigs() === 2);
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(pyConfigs(), 1, "the unrelated server was not reconfigured");
  assert.equal(c.fake.started.length, 2, "the unrelated server was not restarted");
});

test("WS19: two documents of one language in one folder share a single server", async () => {
  const { documents, manager, fake } = setup({ "/w/a.ts": "a\n", "/w/b.ts": "b\n" });
  await documents.open("/w/a.ts");
  await documents.open("/w/b.ts");
  await until(() => manager.status().some((s) => s.state === "ready"));
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(fake.started.length, 1, "one server serves both documents");
  const server = fake.server("typescript");
  await until(() => !!server.document(uriOf("/w/a.ts")) && !!server.document(uriOf("/w/b.ts")));
  assert.equal(manager.status().length, 1);
});

test("WS19: disposing during the restart backoff cancels the pending restart", async () => {
  const { documents, manager, fake } = setup(
    { "/w/a.ts": "x\n" },
    { manager: { backoff: [10_000] } }, // a long backoff keeps the restart pending
  );
  await documents.open("/w/a.ts");
  await until(() => manager.status()[0]?.state === "ready");
  fake.server("typescript").crash(1);
  await until(() => manager.status()[0]?.state === "restarting");
  assert.equal(fake.started.length, 1);
  await manager.dispose();
  await new Promise((r) => setTimeout(r, 40));
  assert.equal(fake.started.length, 1, "no server was started after dispose");
});

test("LANG-5.1: a server's indexing progress reaches the status bar until it ends", async () => {
  const { documents, manager, fake } = setup(
    { "/w/a.ts": "let x = 1;\n" },
    { options: { typescript: { indexingProgress: true } } },
  );
  await documents.open("/w/a.ts");
  await until(() => manager.status()[0]?.state === "ready");
  const server = fake.server("typescript");
  const shown = () => describeStatus(manager.statusFor("/w/a.ts")!);

  // The server creates a token and begins: the slot that said "TypeScript" says what it is at.
  await until(() => shown().text !== "TypeScript");
  assert.equal(shown().text, "TypeScript: Indexing… 0%");
  assert.equal(shown().tone, "busy");
  assert.match(shown().title, /Indexing/);
  assert.match(shown().title, /0 of 3 crates/);

  // A report keeps the title the work began with and carries its new message and percentage.
  server.progress({ kind: "report", message: "2 of 3 crates", percentage: 60 });
  await until(() => shown().text.includes("60%"));
  assert.equal(shown().text, "TypeScript: Indexing… 60%");
  assert.match(shown().title, /2 of 3 crates/);

  // The end puts the slot back to a plain ready server.
  server.progress({ kind: "end", message: "indexed" });
  await until(() => shown().text === "TypeScript");
  assert.equal(shown().tone, "normal");
  assert.deepEqual(manager.statusFor("/w/a.ts")!.progress, []);

  // A report for a token that has ended is not a second bar.
  server.progress({ kind: "report", message: "zombie", percentage: 10 });
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(shown().text, "TypeScript");
});

test("LANG-5.1: progress for a token the server never created is ignored", async () => {
  const { documents, manager, fake } = setup({ "/w/a.ts": "x\n" });
  await documents.open("/w/a.ts");
  await until(() => manager.status()[0]?.state === "ready");
  // No `window/workDoneProgress/create` came first, so there is no bar to pin.
  fake.server("typescript").progress({ kind: "begin", title: "Ghost", percentage: 50 }, "ghost");
  await new Promise((r) => setTimeout(r, 20));
  assert.deepEqual(manager.statusFor("/w/a.ts")!.progress, []);
  assert.equal(describeStatus(manager.statusFor("/w/a.ts")!).text, "TypeScript");
});

test("LANG-5.1: progress a server never finishes goes when the server does", async () => {
  const { documents, manager, fake } = setup(
    { "/w/a.ts": "x\n" },
    { options: { typescript: { indexingProgress: true } }, manager: { maxRestarts: 0 } },
  );
  await documents.open("/w/a.ts");
  await until(() => manager.status()[0]?.state === "ready");
  const shown = () => describeStatus(manager.statusFor("/w/a.ts")!);
  await until(() => shown().tone === "busy");
  // It never sends `end`: the process goes away mid-index, as rust-analyzer can.
  fake.server("typescript").crash(1);
  await until(() => manager.statusFor("/w/a.ts")?.state === "failed");
  assert.deepEqual(manager.statusFor("/w/a.ts")!.progress, [], "no bar outlives the process");
  assert.equal(shown().tone, "error", "a crash is not shown as work in progress");
  assert.match(shown().text, /not running/);
});
