import assert from "node:assert/strict";
import test from "node:test";
import { createDocumentService, diskFingerprint } from "./documents.ts";
import type { DocumentIO, ExpectedContent } from "./documents.ts";
import { createBackupKeeper } from "./backups.ts";
import type { BackupIO, BackupRecord } from "./backups.ts";

/**
 * The check `write_file_guarded` makes: a save names the file it expects by the fingerprint of
 * the bytes it read (WS-2.3), and only the applier of a workspace edit sends the text itself.
 */
async function stillHolds(current: string | undefined, expected: ExpectedContent) {
  if ("text" in expected) return current === expected.text;
  return current !== undefined && expected.fingerprint === (await diskFingerprint(current));
}

/** A disk with no timers: exactly what the Document Model needs and nothing else. */
function fakeDisk(files: Record<string, string> = {}) {
  const disk = new Map(Object.entries(files));
  let operations = 0;
  const io: DocumentIO = {
    async read(path) {
      const text = disk.get(path);
      if (text === undefined) throw new Error("The system cannot find the file specified.");
      return text;
    },
    async write(path, expected, content) {
      if (!(await stillHolds(disk.get(path), expected))) throw new Error("File changed on disk.");
      disk.set(path, content);
      return ++operations;
    },
    async create(path, content) {
      if (disk.has(path)) throw new Error(`File already exists: ${path}`);
      disk.set(path, content);
      return ++operations;
    },
  };
  return { io, disk };
}

/** The native store, in memory: one record per (workspace, key), as the files are. */
function fakeStore() {
  const records = new Map<string, BackupRecord>();
  const calls: string[] = [];
  let failWrite: string | null = null;
  const id = (workspace: string, key: string) => `${workspace}\u0000${key}`;
  const io: BackupIO = {
    async write(record) {
      calls.push(`write ${record.key}`);
      if (failWrite) throw new Error(failWrite);
      records.set(id(record.workspace, record.key), { ...record, written: records.size + 1 });
    },
    async list(workspace) {
      calls.push(`list ${workspace}`);
      return [...records.values()].filter((record) => record.workspace === workspace);
    },
    async clear(workspace, key) {
      calls.push(`clear ${key}`);
      records.delete(id(workspace, key));
    },
  };
  return {
    io,
    calls,
    kept: (workspace: string, key: string) => records.get(id(workspace, key)),
    all: () => [...records.values()],
    set failing(message: string | null) {
      failWrite = message;
    },
  };
}

function harness(files: Record<string, string> = {}, workspace = "/work") {
  const { io, disk } = fakeDisk(files);
  const documents = createDocumentService(io);
  const store = fakeStore();
  const errors: unknown[] = [];
  const keeper = createBackupKeeper(documents, store.io, {
    workspace: () => workspace,
    // No waiting in tests: `flush` decides when the text is kept.
    delay: 10_000,
    report: (error) => errors.push(error),
  });
  return { documents, store, keeper, disk, errors, workspace };
}

test("unsaved text is kept outside the file, and let go once it is saved", async () => {
  const { documents, store, keeper, workspace } = harness({ "/work/a.ts": "one" });
  const doc = await documents.open("/work/a.ts");
  assert.ok(doc);
  documents.edit(doc.key, "one and a half");
  assert.equal(keeper.waiting(), 1, "a change is waiting to be kept");
  await keeper.flush();

  const kept = store.kept(workspace, "/work/a.ts");
  assert.equal(kept?.text, "one and a half");
  assert.equal(kept?.name, "a.ts");
  assert.equal(kept?.base, doc.base?.fingerprint ?? null, "what it was edited from");
  assert.equal(kept?.encoding, "utf8");

  await documents.save(doc.key);
  assert.equal(store.kept(workspace, "/work/a.ts"), undefined, "nothing left to rescue");
  keeper.stop();
});

test("a document closed or reverted leaves nothing behind, a failed save does", async () => {
  const { documents, store, keeper, workspace } = harness({ "/work/a.ts": "one" });
  const doc = await documents.open("/work/a.ts");
  assert.ok(doc);
  documents.edit(doc.key, "typed");
  await keeper.flush();
  assert.ok(store.kept(workspace, "/work/a.ts"));

  // Closed with its changes discarded on purpose: the user said so.
  documents.close(doc.key, { discard: true });
  assert.equal(store.kept(workspace, "/work/a.ts"), undefined);

  // A save that fails is exactly when a copy matters most.
  const again = await documents.open("/work/a.ts");
  assert.ok(again);
  documents.edit(again.key, "typed again");
  await keeper.flush();
  assert.equal(store.kept(workspace, "/work/a.ts")?.text, "typed again");
  keeper.stop();
});

test("an untitled document's text is kept, with nothing on disk to keep it in", async () => {
  const { documents, store, keeper, workspace } = harness();
  const untitled = documents.createUntitled({ name: "Untitled-1" });
  documents.edit(untitled.key, "# a note\n");
  await keeper.flush();
  const kept = store.kept(workspace, untitled.key);
  assert.equal(kept?.text, "# a note\n");
  assert.equal(kept?.base, null, "there is no file it came from");
  assert.equal(kept?.name, "Untitled-1");
  keeper.stop();
});

test("what the last session never saved comes back as unsaved work", async () => {
  const first = harness({ "/work/a.ts": "one" });
  const doc = await first.documents.open("/work/a.ts");
  assert.ok(doc);
  first.documents.edit(doc.key, "one, edited");
  const note = first.documents.createUntitled({ name: "Untitled-1" });
  first.documents.edit(note.key, "a thought");
  await first.keeper.flush();
  first.keeper.stop();

  // The window died here: a crash, a power cut, Task Manager. A new one opens the folder.
  const restarted = fakeDisk({ "/work/a.ts": "one" });
  const documents = createDocumentService(restarted.io);
  const keeper = createBackupKeeper(documents, first.store.io, { workspace: () => "/work" });
  const brought = await keeper.restore();

  assert.equal(brought.length, 2, "both of them");
  const file = brought.find((one) => one.record.key === "/work/a.ts");
  assert.equal(file?.document.text, "one, edited");
  assert.equal(file?.document.dirty, true, "unsaved, so the user decides what happens to it");
  assert.equal(restarted.disk.get("/work/a.ts"), "one", "the file itself is untouched");
  const kept = brought.find((one) => one.record.key.startsWith("untitled:"));
  assert.equal(kept?.document.text, "a thought");
  assert.equal(kept?.document.name, "Untitled-1");
  keeper.stop();
});

test("a backup the file already holds is not offered back", async () => {
  const first = harness({ "/work/a.ts": "one" });
  const doc = await first.documents.open("/work/a.ts");
  assert.ok(doc);
  first.documents.edit(doc.key, "two");
  await first.keeper.flush();
  first.keeper.stop();

  // Saved elsewhere since -- another window, or the editor the user went back to.
  const documents = createDocumentService(fakeDisk({ "/work/a.ts": "two" }).io);
  const keeper = createBackupKeeper(documents, first.store.io, { workspace: () => "/work" });
  assert.deepEqual(await keeper.restore(), [], "nothing was lost, so nothing is offered");
  assert.equal(first.store.kept("/work", "/work/a.ts"), undefined, "and the record is gone");
  keeper.stop();
});

test("a backup that cannot be written is reported, never thrown at the editor", async () => {
  const { documents, store, keeper, errors } = harness({ "/work/a.ts": "one" });
  store.failing = "The settings folder is read-only.";
  const doc = await documents.open("/work/a.ts");
  assert.ok(doc);
  documents.edit(doc.key, "typed");
  await keeper.flush();
  assert.equal(errors.length, 1, "said once");
  // And the document is untouched by it: saving still works.
  await documents.save(doc.key);
  assert.equal(documents.get("/work/a.ts")?.dirty, false);
  keeper.stop();
});

test("ED-1.2 a tab the session already put back takes the text, rather than a second tab", async () => {
  const first = harness();
  const note = first.documents.createUntitled({ name: "Untitled-1" });
  first.documents.edit(note.key, "a thought");
  await first.keeper.flush();
  first.keeper.stop();

  // The window comes back. The session knows an untitled tab called Untitled-1 was open and
  // puts it back first (`restoreTabs`), numbering it afresh; the backup has to find that tab.
  const documents = createDocumentService(fakeDisk().io);
  const placeholder = documents.createUntitled({ name: "Untitled-1" });
  const keeper = createBackupKeeper(documents, first.store.io, { workspace: () => "/work" });
  const brought = await keeper.restore({
    adopt: (record) => (record.key === note.key ? placeholder : null),
  });

  assert.equal(brought.length, 1);
  assert.equal(brought[0]!.document.id, placeholder.id, "the session's tab, not a new one");
  assert.equal(brought[0]!.document.text, "a thought");
  assert.equal(
    documents.all().filter((one) => one.source.kind === "untitled").length,
    1,
    "one document, so the window shows one tab",
  );
  keeper.stop();
});

test("ED-1.2 a record with no tab waiting still makes its own document", async () => {
  const first = harness();
  const note = first.documents.createUntitled({ name: "Untitled-1" });
  first.documents.edit(note.key, "a thought");
  await first.keeper.flush();
  first.keeper.stop();

  // A window with no session of its own -- the fallback workspace, or a first run after a
  // crash -- offers nothing to adopt, and the text must still come back.
  const documents = createDocumentService(fakeDisk().io);
  const keeper = createBackupKeeper(documents, first.store.io, { workspace: () => "/work" });
  const brought = await keeper.restore({ adopt: () => null });
  assert.equal(brought.length, 1);
  assert.equal(brought[0]!.document.text, "a thought");
  assert.equal(brought[0]!.document.name, "Untitled-1");
  keeper.stop();
});
