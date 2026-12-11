import assert from "node:assert/strict";
import test from "node:test";
import type { TestContext } from "node:test";
import { createAutoSaver, AUTO_SAVE, AUTO_SAVE_DELAY, AUTO_SAVE_SETTING_LIST } from "./autosave.ts";
import { createDocumentService, diskFingerprint } from "./documents.ts";
import type { DocumentIO, ExpectedContent, TextDocument } from "./documents.ts";
import { createSettingsRegistry } from "./settings/settings.ts";
import type { SettingsRegistry } from "./settings/settings.ts";
import type { WorkspaceId } from "./terminalProtocol.ts";

const WORKSPACE = "file://c:/work" as WorkspaceId;

class MemoryStorage {
  readonly items = new Map<string, string>();
  getItem(key: string) {
    return this.items.get(key) ?? null;
  }
  setItem(key: string, value: string) {
    this.items.set(key, value);
  }
}

/**
 * The check `write_file_guarded` makes: a save names the file it expects by the fingerprint of
 * the bytes it read (WS-2.3), and only the applier of a workspace edit sends the text itself.
 */
async function stillHolds(current: string | undefined, expected: ExpectedContent) {
  if ("text" in expected) return current === expected.text;
  return current !== undefined && expected.fingerprint === (await diskFingerprint(current));
}

/**
 * A disk that counts its writes and can be made to hold one open, so that a save can be
 * caught in flight -- and one that can report a file as read-only.
 */
function fakeDisk(files: Record<string, string> = {}, readOnly: ReadonlySet<string> = new Set()) {
  const disk = new Map(Object.entries(files));
  const writes: string[] = [];
  let operations = 0;
  let gate: (() => void) | null = null;
  const io: DocumentIO = {
    async read(path) {
      const text = disk.get(path);
      if (text === undefined) throw new Error("The system cannot find the file specified.");
      return text;
    },
    async write(path, expected, content) {
      writes.push(path);
      if (gate) await new Promise<void>((resolve) => (gate = resolve));
      if (!(await stillHolds(disk.get(path), expected))) throw new Error("File changed on disk.");
      disk.set(path, content);
      return ++operations;
    },
    async create(path, content) {
      if (disk.has(path)) throw new Error(`File already exists: ${path}`);
      disk.set(path, content);
      return ++operations;
    },
    async readOnly(path) {
      return readOnly.has(path);
    },
  };
  return {
    io,
    disk,
    writes,
    /** The next write waits until `release` is called. */
    hold() {
      gate = () => {};
    },
    release() {
      const resume = gate;
      gate = null;
      resume?.();
    },
  };
}

/** Everything the autosaver is built on, with no real waiting anywhere. */
function harness(
  t: TestContext,
  options: {
    files?: Record<string, string>;
    readOnly?: ReadonlySet<string>;
    mode?: "off" | "afterDelay" | "onFocusChange";
    delay?: number;
  } = {},
) {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const fake = fakeDisk(options.files ?? {}, options.readOnly);
  const documents = createDocumentService(fake.io);
  const settings: SettingsRegistry = createSettingsRegistry(
    AUTO_SAVE_SETTING_LIST,
    new MemoryStorage(),
  );
  if (options.mode) settings.set(AUTO_SAVE, "user", options.mode);
  if (options.delay) settings.set(AUTO_SAVE_DELAY, "user", options.delay);
  const blur = new Set<(focused: boolean) => void>();
  const errors: unknown[] = [];
  const unlocked = new Set<string>();
  const saver = createAutoSaver(
    documents,
    settings,
    {
      onChange: (listener) => {
        blur.add(listener);
        return () => blur.delete(listener);
      },
    },
    {
      workspace: () => WORKSPACE,
      unlocked: (doc: TextDocument) => unlocked.has(doc.id),
      report: (error) => errors.push(error),
    },
  );
  t.after(() => saver.stop());
  return {
    ...fake,
    documents,
    settings,
    saver,
    errors,
    unlocked,
    /** The window gained or lost the user's focus. */
    focus: (focused: boolean) => {
      for (const listener of [...blur]) listener(focused);
    },
    /** Lets every promise already resolvable settle, without any clock moving. */
    settled: async () => {
      for (let turn = 0; turn < 4; turn++) await new Promise((resolve) => setImmediate(resolve));
    },
    /**
     * Settles until `done`, for work that waits on the platform rather than on a promise
     * already in hand: a save fingerprints what it read before it writes (WS-2.3), and that
     * digest comes back from Web Crypto in its own time. Bounded by the real clock, which no
     * test moves, so a condition that never comes about fails rather than hanging.
     */
    until: async (done: () => boolean) => {
      const deadline = Date.now() + 5000;
      while (!done() && Date.now() < deadline)
        await new Promise((resolve) => setImmediate(resolve));
    },
  };
}

test("a change reaches its file once the delay has passed, and not before", async (t) => {
  const h = harness(t, { files: { "/work/a.ts": "one" }, mode: "afterDelay", delay: 1000 });
  const doc = await h.documents.open("/work/a.ts");
  assert.ok(doc);
  h.documents.edit(doc.key, "one and a half");
  assert.equal(h.saver.waiting(), 1, "the change is waiting for its delay");

  t.mock.timers.tick(999);
  await h.settled();
  assert.deepEqual(h.writes, [], "nothing is written before the delay is up");

  t.mock.timers.tick(1);
  await h.until(() => h.documents.get("/work/a.ts")?.dirty === false);
  assert.deepEqual(h.writes, ["/work/a.ts"]);
  assert.equal(h.disk.get("/work/a.ts"), "one and a half");
  assert.equal(h.documents.get("/work/a.ts")?.dirty, false);
  assert.equal(h.saver.waiting(), 0);
});

test("typing again restarts the wait rather than queueing a second save", async (t) => {
  const h = harness(t, { files: { "/work/a.ts": "one" }, mode: "afterDelay", delay: 1000 });
  const doc = await h.documents.open("/work/a.ts");
  assert.ok(doc);
  h.documents.edit(doc.key, "typed");
  t.mock.timers.tick(900);
  h.documents.edit(doc.key, "typed more");
  assert.equal(h.saver.waiting(), 1, "one wait, restarted -- never two");

  t.mock.timers.tick(900);
  await h.settled();
  assert.deepEqual(h.writes, [], "the second change started the wait again");

  t.mock.timers.tick(100);
  await h.until(() => h.documents.get("/work/a.ts")?.dirty === false);
  assert.deepEqual(h.writes, ["/work/a.ts"], "one write, of the latest text");
  assert.equal(h.disk.get("/work/a.ts"), "typed more");
});

test("a save already on its way is the one that writes", async (t) => {
  const h = harness(t, { files: { "/work/a.ts": "one" }, mode: "afterDelay", delay: 1000 });
  const doc = await h.documents.open("/work/a.ts");
  assert.ok(doc);
  h.documents.edit(doc.key, "the user's own save");
  h.hold();
  const save = h.documents.save(doc.key);
  await h.until(() => h.writes.length > 0);
  assert.deepEqual(h.writes, ["/work/a.ts"], "the user's save is on its way");

  // Typed while it is in flight: the autosave that falls due must not write beside it.
  h.documents.edit(doc.key, "the user's own save, and more");
  t.mock.timers.tick(1000);
  await h.settled();
  assert.deepEqual(h.writes, ["/work/a.ts"], "still one write");

  h.release();
  await save;
  await h.settled();
  assert.deepEqual(h.writes, ["/work/a.ts"], "the autosave did not follow it with a second");
  assert.equal(h.saver.waiting(), 1, "what was typed during the save waits its own delay");
  t.mock.timers.tick(1000);
  await h.until(() => h.disk.get("/work/a.ts") === "the user's own save, and more");
  assert.equal(h.disk.get("/work/a.ts"), "the user's own save, and more");
});

test("a file changed on disk under the user is never written over by an autosave", async (t) => {
  const h = harness(t, { files: { "/work/a.ts": "one" }, mode: "afterDelay", delay: 1000 });
  const doc = await h.documents.open("/work/a.ts");
  assert.ok(doc);
  h.documents.edit(doc.key, "mine");
  h.disk.set("/work/a.ts", "theirs");
  await h.documents.applyResourceChanges([{ kind: "modified", path: "/work/a.ts" }]);
  assert.ok(h.documents.get("/work/a.ts")?.external, "the document knows the disk moved");

  t.mock.timers.tick(1000);
  await h.settled();
  assert.deepEqual(h.writes, [], "the conflict is the user's to resolve");
  assert.equal(h.disk.get("/work/a.ts"), "theirs");
  assert.deepEqual(h.errors, [], "and nothing is reported at them for it");
});

test("an untitled document is left alone: it has nowhere to save to", async (t) => {
  const h = harness(t, { mode: "afterDelay", delay: 1000 });
  const untitled = h.documents.createUntitled({ name: "Untitled-1" });
  h.documents.edit(untitled.key, "notes to self");
  t.mock.timers.tick(1000);
  await h.settled();
  assert.equal(h.saver.waiting(), 0);
  assert.deepEqual(h.writes, []);
  assert.deepEqual(h.errors, [], "and no Save As prompt is forced on them");
});

test("a read-only file is left alone until the user chooses to edit it anyway", async (t) => {
  const h = harness(t, {
    files: { "/work/a.ts": "one" },
    readOnly: new Set(["/work/a.ts"]),
    mode: "afterDelay",
    delay: 1000,
  });
  const doc = await h.documents.open("/work/a.ts");
  assert.ok(doc);
  assert.equal(doc.readOnly, true);
  h.documents.edit(doc.key, "edited anyway?");
  t.mock.timers.tick(1000);
  await h.settled();
  assert.deepEqual(h.writes, []);

  h.unlocked.add(doc.id);
  h.documents.edit(doc.key, "edited anyway.");
  t.mock.timers.tick(1000);
  await h.until(() => h.writes.length > 0);
  assert.deepEqual(h.writes, ["/work/a.ts"]);
});

test("switching autosave off stops what was waiting", async (t) => {
  const h = harness(t, { files: { "/work/a.ts": "one" }, mode: "afterDelay", delay: 1000 });
  const doc = await h.documents.open("/work/a.ts");
  assert.ok(doc);
  h.documents.edit(doc.key, "typed");
  assert.equal(h.saver.waiting(), 1);

  h.settings.set(AUTO_SAVE, "user", "off");
  assert.equal(h.saver.waiting(), 0, "the wait is dropped as soon as the setting is");
  t.mock.timers.tick(10_000);
  await h.settled();
  assert.deepEqual(h.writes, []);

  // And nothing typed afterwards starts a new one.
  h.documents.edit(doc.key, "typed more");
  assert.equal(h.saver.waiting(), 0);
  t.mock.timers.tick(10_000);
  await h.settled();
  assert.deepEqual(h.writes, []);
  assert.equal(h.documents.get("/work/a.ts")?.dirty, true);
});

test("with autosave off from the start, nothing is ever waiting", async (t) => {
  const h = harness(t, { files: { "/work/a.ts": "one" } });
  const doc = await h.documents.open("/work/a.ts");
  assert.ok(doc);
  h.documents.edit(doc.key, "typed");
  assert.equal(h.saver.waiting(), 0, "off is the default");
  t.mock.timers.tick(10_000);
  await h.settled();
  assert.deepEqual(h.writes, []);
});

test("on focus change, losing the window writes every changed file -- a timer never does", async (t) => {
  const h = harness(t, {
    files: { "/work/a.ts": "one", "/work/b.ts": "two" },
    mode: "onFocusChange",
    delay: 1000,
  });
  const a = await h.documents.open("/work/a.ts");
  const b = await h.documents.open("/work/b.ts");
  assert.ok(a && b);
  h.documents.edit(a.key, "one more");
  h.documents.edit(b.key, "two more");
  assert.equal(h.saver.waiting(), 0, "this mode sets no timers at all");
  t.mock.timers.tick(10_000);
  await h.settled();
  assert.deepEqual(h.writes, [], "and the clock alone writes nothing");

  // Focus moving back into the window is not a reason to save.
  h.focus(true);
  await h.settled();
  assert.deepEqual(h.writes, []);

  h.focus(false);
  // `until`, not `settled`: these writes fingerprint what they read first (WS-2.3), and that
  // digest comes back from Web Crypto in its own time rather than within a fixed number of
  // promise turns. Under the whole suite's load four turns is not enough, and the assertions
  // below then read an empty list of writes.
  //
  // Waiting on the bytes rather than on `writes`, because `writes` is recorded before the file
  // has them: waiting for the list to reach two left `disk` still holding the old text.
  await h.until(
    () => h.disk.get("/work/a.ts") === "one more" && h.disk.get("/work/b.ts") === "two more",
  );
  assert.deepEqual([...h.writes].sort(), ["/work/a.ts", "/work/b.ts"]);
  assert.equal(h.disk.get("/work/a.ts"), "one more");
  assert.equal(h.disk.get("/work/b.ts"), "two more");
});

test("a save that the disk refuses is reported, not retried on a loop", async (t) => {
  const h = harness(t, { files: { "/work/a.ts": "one" }, mode: "afterDelay", delay: 1000 });
  const doc = await h.documents.open("/work/a.ts");
  assert.ok(doc);
  h.documents.edit(doc.key, "mine");
  // The disk moves without the watcher saying so: the guarded write is refused.
  h.disk.set("/work/a.ts", "theirs");
  t.mock.timers.tick(1000);
  await h.until(() => h.errors.length > 0);
  assert.equal(h.writes.length, 1);
  assert.equal(h.errors.length, 1, "the user is told their work did not reach the file");
  t.mock.timers.tick(60_000);
  await h.settled();
  assert.equal(h.writes.length, 1, "and it is not tried again until they type");
});

test("the two settings have the defaults the plan asks for and refuse nonsense", () => {
  const registry = createSettingsRegistry(AUTO_SAVE_SETTING_LIST, new MemoryStorage());
  assert.equal(registry.get(AUTO_SAVE, null), "off");
  assert.equal(registry.get(AUTO_SAVE_DELAY, null), 1000);
  for (const mode of ["off", "afterDelay", "onFocusChange"] as const)
    assert.doesNotThrow(() => registry.set(AUTO_SAVE, "user", mode));
  assert.throws(() => registry.set(AUTO_SAVE, "user", "sometimes" as never), /not a valid/);
  assert.throws(() => registry.set(AUTO_SAVE_DELAY, "user", 0), /not a valid/);
  assert.throws(() => registry.set(AUTO_SAVE_DELAY, "user", 1.5), /not a valid/);
  // A folder may choose differently from the user's default.
  registry.set(AUTO_SAVE, "user", "off");
  registry.set(AUTO_SAVE, "workspace", "afterDelay", WORKSPACE);
  assert.equal(registry.get(AUTO_SAVE, WORKSPACE), "afterDelay");
  assert.equal(registry.get(AUTO_SAVE, null), "off");
});
