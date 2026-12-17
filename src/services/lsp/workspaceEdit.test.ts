import assert from "node:assert/strict";
import test from "node:test";
import { createDocumentService } from "../documents.ts";
import type { DocumentIO } from "../documents.ts";
import { fileUri } from "../resource.ts";
import { applyWorkspaceEdit } from "./workspaceEdit.ts";
import type { WorkspaceEditHost } from "./workspaceEdit.ts";

const at = (line: number, character: number) => ({ line, character });
const edit = (line: number, from: number, to: number, newText: string) => ({
  range: { start: at(line, from), end: at(line, to) },
  newText,
});

function setup(files: Record<string, string>, readOnly: string[] = []) {
  const disk = new Map(Object.entries(files));
  const writes: string[] = [];
  const io: DocumentIO = {
    async read(path) {
      const text = disk.get(path);
      if (text === undefined) throw new Error(`No file ${path}`);
      return text;
    },
    async write(path, _expected, content) {
      writes.push(path);
      disk.set(path, content);
    },
    async create(path, content) {
      writes.push(path);
      disk.set(path, content);
    },
  };
  const documents = createDocumentService(io);
  const operations: string[] = [];
  const revealed: string[] = [];
  const host: WorkspaceEditHost = {
    documents,
    canEdit: (doc) => !readOnly.includes(doc.path ?? ""),
    open: async (path) => (await documents.open(path))!,
    reveal: (docs) => revealed.push(...docs.map((doc) => doc.key)),
    createFile: async (path) => {
      operations.push(`create ${path}`);
      disk.set(path, "");
    },
    renameFile: async (from, to) => {
      operations.push(`rename ${from} ${to}`);
      disk.set(to, disk.get(from) ?? "");
      disk.delete(from);
      documents.moved(from, to);
    },
    deleteFile: async (path) => {
      operations.push(`delete ${path}`);
      disk.delete(path);
    },
  };
  return { documents, host, disk, writes, operations, revealed };
}

test("edits to several files land in their documents, unsaved, and nothing is written", async () => {
  const { documents, host, writes, revealed } = setup({
    "/w/a.ts": "const old = 1;\nold + old;\n",
    "/w/b.ts": "import { old } from './a';\n",
  });
  const a = (await documents.open("/w/a.ts"))!;
  documents.edit("/w/a.ts", "const old = 1;\nold + old;\n// dirty already\n");
  const result = await applyWorkspaceEdit(
    {
      documentChanges: [
        {
          textDocument: { uri: "file:///w/a.ts", version: documents.get("/w/a.ts")!.version },
          edits: [edit(0, 6, 9, "renamed"), edit(1, 0, 3, "renamed"), edit(1, 6, 9, "renamed")],
        },
        // Not open yet: opened for the edit, and left open (it is now unsaved).
        {
          textDocument: { uri: "file:///w/b.ts", version: null },
          edits: [edit(0, 9, 12, "renamed")],
        },
      ],
    },
    host,
  );
  assert.deepEqual(result, { applied: true, changed: ["/w/a.ts", "/w/b.ts"] });
  assert.equal(
    documents.get("/w/a.ts")!.text,
    "const renamed = 1;\nrenamed + renamed;\n// dirty already\n",
  );
  assert.equal(documents.get("/w/b.ts")!.text, "import { renamed } from './a';\n");
  assert.ok(documents.get("/w/b.ts")!.dirty);
  assert.deepEqual(writes, [], "nothing written: saving is the user's");
  assert.deepEqual(revealed, ["/w/a.ts", "/w/b.ts"]);
  assert.ok(a);
});

test("a stale version, a read-only file or overlapping edits refuse the whole edit", async () => {
  const { documents, host } = setup({ "/w/a.ts": "one\n", "/w/locked.ts": "two\n" });
  await documents.open("/w/a.ts");
  const version = documents.get("/w/a.ts")!.version;
  documents.edit("/w/a.ts", "one!\n");
  const stale = await applyWorkspaceEdit(
    {
      documentChanges: [
        { textDocument: { uri: "file:///w/a.ts", version }, edits: [edit(0, 0, 3, "ONE")] },
      ],
    },
    host,
  );
  assert.equal(stale.applied, false);
  assert.match(stale.failureReason!, /changed since the edit was made/);

  const readOnly = setup({ "/w/a.ts": "one\n", "/w/locked.ts": "two\n" }, ["/w/locked.ts"]);
  const refused = await applyWorkspaceEdit(
    {
      changes: {
        "file:///w/a.ts": [edit(0, 0, 3, "ONE")],
        "file:///w/locked.ts": [edit(0, 0, 3, "TWO")],
      },
    },
    readOnly.host,
  );
  assert.equal(refused.applied, false);
  assert.match(refused.failureReason!, /locked\.ts is read-only/);
  // Nothing was changed, not even the file that could have been.
  assert.equal(readOnly.documents.get("/w/a.ts"), undefined);

  const overlapping = await applyWorkspaceEdit(
    { changes: { "file:///w/a.ts": [edit(0, 0, 3, "x"), edit(0, 1, 4, "y")] } },
    host,
  );
  assert.equal(overlapping.applied, false);
  assert.match(overlapping.failureReason!, /overlap/);
  assert.equal(documents.get("/w/a.ts")!.text, "one!\n");
});

test("create, rename and delete go through the host's file operations, in order", async () => {
  const { documents, host, operations, disk } = setup({
    "/w/old.ts": "content\n",
    "/w/gone.ts": "bye\n",
  });
  const result = await applyWorkspaceEdit(
    {
      documentChanges: [
        { kind: "create", uri: "file:///w/new.ts" },
        {
          textDocument: { uri: "file:///w/new.ts", version: null },
          edits: [edit(0, 0, 0, "fresh\n")],
        },
        { kind: "rename", oldUri: "file:///w/old.ts", newUri: "file:///w/moved.ts" },
        { kind: "delete", uri: "file:///w/gone.ts" },
      ],
    },
    host,
  );
  assert.equal(result.applied, true, result.failureReason);
  assert.deepEqual(operations, [
    "create /w/new.ts",
    "rename /w/old.ts /w/moved.ts",
    "delete /w/gone.ts",
  ]);
  assert.equal(documents.get("/w/new.ts")?.text, "fresh\n");
  assert.equal(disk.has("/w/gone.ts"), false);

  // A document with unsaved changes is not deleted from under them.
  await documents.open("/w/moved.ts");
  documents.edit("/w/moved.ts", "edited\n");
  const refused = await applyWorkspaceEdit(
    { documentChanges: [{ kind: "delete", uri: "file:///w/moved.ts" }] },
    host,
  );
  assert.match(refused.failureReason!, /unsaved changes/);
});

test("an edit that reaches outside the given workspace scope is refused whole (WS18)", async () => {
  const { documents, host, writes } = setup({ "/w/a.ts": "const old = 1;\n" });
  // A server rooted at /w returns an edit to its own file and to a file outside the workspace.
  const refused = await applyWorkspaceEdit(
    {
      documentChanges: [
        {
          textDocument: { uri: "file:///w/a.ts", version: null },
          edits: [edit(0, 6, 9, "renamed")],
        },
        {
          textDocument: { uri: "file:///outside/secret.ts", version: null },
          edits: [edit(0, 0, 0, "x")],
        },
      ],
    },
    host,
    "utf-16",
    { within: [fileUri("/w")] },
  );
  assert.equal(refused.applied, false);
  assert.match(refused.failureReason!, /outside the workspace/);
  // Nothing changed, not even the in-scope file: the whole edit is refused.
  assert.equal(documents.get("/w/a.ts"), undefined);
  assert.deepEqual(writes, []);

  // The same edit without the out-of-scope change applies normally under the same scope.
  const applied = await applyWorkspaceEdit(
    {
      documentChanges: [
        {
          textDocument: { uri: "file:///w/a.ts", version: null },
          edits: [edit(0, 6, 9, "renamed")],
        },
      ],
    },
    host,
    "utf-16",
    { within: [fileUri("/w")] },
  );
  assert.equal(applied.applied, true, applied.failureReason);
  assert.equal(documents.get("/w/a.ts")!.text, "const renamed = 1;\n");
});

test("a file operation failing part-way stops there and says what was done", async () => {
  const { documents, host } = setup({ "/w/a.ts": "a\n" });
  host.deleteFile = async () => {
    throw new Error("Access is denied.");
  };
  const result = await applyWorkspaceEdit(
    {
      documentChanges: [
        { textDocument: { uri: "file:///w/a.ts", version: null }, edits: [edit(0, 0, 1, "A")] },
        { kind: "delete", uri: "file:///w/other.ts" },
      ],
    },
    host,
  );
  assert.equal(result.applied, false);
  assert.match(
    result.failureReason!,
    /Stopped part-way \(1 file\(s\) already edited\): Access is denied/,
  );
  assert.equal(documents.get("/w/a.ts")!.text, "A\n");
});

test("a text edit to a file this edit renamed into lands in the moved document", async () => {
  const { documents, host, operations } = setup({ "/w/a.ts": "const old = 1;\n" });
  await documents.open("/w/a.ts");
  // The order the server gave: the file moves first, and the text edit addresses where it
  // moved to. The open document goes with the file, so that is what the edit belongs to.
  const result = await applyWorkspaceEdit(
    {
      documentChanges: [
        { kind: "rename", oldUri: "file:///w/a.ts", newUri: "file:///w/b.ts" },
        {
          textDocument: { uri: "file:///w/b.ts", version: null },
          edits: [edit(0, 6, 9, "renamed")],
        },
      ],
    },
    host,
  );
  assert.equal(result.applied, true, result.failureReason);
  assert.deepEqual(operations, ["rename /w/a.ts /w/b.ts"]);
  assert.equal(documents.get("/w/a.ts"), undefined);
  assert.equal(documents.get("/w/b.ts")!.text, "const renamed = 1;\n");
  assert.deepEqual(result.changed, ["/w/b.ts"]);
});

test("the same rename and edit reaches the file at its new path when it was not open", async () => {
  const { documents, host, disk } = setup({ "/w/a.ts": "const old = 1;\n" });
  const result = await applyWorkspaceEdit(
    {
      documentChanges: [
        { kind: "rename", oldUri: "file:///w/a.ts", newUri: "file:///w/b.ts" },
        {
          textDocument: { uri: "file:///w/b.ts", version: null },
          edits: [edit(0, 6, 9, "renamed")],
        },
      ],
    },
    host,
  );
  assert.equal(result.applied, true, result.failureReason);
  assert.equal(documents.get("/w/b.ts")!.text, "const renamed = 1;\n");
  assert.ok(documents.get("/w/b.ts")!.dirty, "the edit is unsaved, like any other");
  assert.equal(disk.get("/w/b.ts"), "const old = 1;\n", "nothing is written: saving is the user's");
});

test("text typed while the edit is being prepared is not overwritten", async () => {
  const { documents, host } = setup({ "/w/a.ts": "const old = 1;\n", "/w/b.ts": "old;\n" });
  await documents.open("/w/a.ts");
  const open = host.open;
  host.open = async (path) => {
    // The user types in the first file while the second is being opened for the edit.
    documents.edit("/w/a.ts", "const old = 1;\n// typed while opening\n");
    return open(path);
  };
  const result = await applyWorkspaceEdit(
    {
      changes: {
        "file:///w/a.ts": [edit(0, 6, 9, "renamed")],
        "file:///w/b.ts": [edit(0, 0, 3, "renamed")],
      },
    },
    host,
  );
  assert.equal(result.applied, false);
  assert.match(result.failureReason!, /changed/);
  assert.deepEqual(result.changed, []);
  assert.equal(documents.get("/w/a.ts")!.text, "const old = 1;\n// typed while opening\n");
  const b = documents.get("/w/b.ts");
  assert.equal(b ? b.text : "old;\n", "old;\n", "the other file was left alone too");
});

test("a change that cannot be resolved refuses the edit and says which change it was", async () => {
  const { documents, host } = setup({ "/w/a.ts": "one\n" });
  const result = await applyWorkspaceEdit(
    {
      documentChanges: [
        { textDocument: { uri: "file:///w/a.ts", version: null }, edits: [edit(0, 0, 3, "ONE")] },
        { textDocument: { uri: "untitled:ghost", version: null }, edits: [edit(0, 0, 0, "x")] },
      ],
    },
    host,
  );
  assert.equal(result.applied, false);
  assert.equal(result.failedChange, 1);
  assert.equal(documents.get("/w/a.ts"), undefined, "the edit that could have applied did not");
});

test("ED-15.1 a rename across two files applies as ranges, one version each", async () => {
  const { documents, host } = setup({
    "/w/a.ts": "const old = 1;\nold + old;\n",
    "/w/b.ts": "import { old } from './a';\n",
  });
  const a = (await documents.open("/w/a.ts"))!;
  const b = (await documents.open("/w/b.ts"))!;
  const versions = { a: a.version, b: b.version };

  // What a rename-symbol answer looks like: one operation per file, several edits in each.
  const events: { id: string; version: number; ranges: number | null }[] = [];
  documents.subscribe((event) => {
    if (event.type === "changed")
      events.push({ id: event.id, version: event.version, ranges: event.ranges?.length ?? null });
  });

  const result = await applyWorkspaceEdit(
    {
      documentChanges: [
        {
          textDocument: { uri: "file:///w/a.ts", version: a.version },
          edits: [edit(0, 6, 9, "renamed"), edit(1, 0, 3, "renamed"), edit(1, 6, 9, "renamed")],
        },
        {
          textDocument: { uri: "file:///w/b.ts", version: b.version },
          edits: [edit(0, 9, 12, "renamed")],
        },
      ],
    },
    host,
  );

  assert.equal(result.applied, true, result.failureReason);
  assert.equal(a.text, "const renamed = 1;\nrenamed + renamed;\n");
  assert.equal(b.text, "import { renamed } from './a';\n");

  // Each document moved exactly one version, and each change carried its ranges rather than a
  // whole text -- which is what lets the editor leave untouched lines alone. A server watching
  // versions still sees one step per document, as it did before.
  assert.equal(a.version, versions.a + 1);
  assert.equal(b.version, versions.b + 1);
  assert.deepEqual(
    events.map((event) => event.ranges),
    [3, 1],
    "three ranges for the file with three edits, one for the other",
  );
});

test("ED-15.1 two operations on one document still apply, as a whole text", async () => {
  const { documents, host } = setup({ "/w/a.ts": "alpha beta gamma\n" });
  const doc = (await documents.open("/w/a.ts"))!;
  const before = doc.version;
  const ranges: (number | null)[] = [];
  documents.subscribe((event) => {
    if (event.type === "changed") ranges.push(event.ranges?.length ?? null);
  });

  // The second operation's offsets are against the result of the first, not against the text
  // the first was measured on, so the planner declines to express this as ranges. It must still
  // produce the right text, in one version, which is the part that matters.
  const result = await applyWorkspaceEdit(
    {
      documentChanges: [
        {
          textDocument: { uri: "file:///w/a.ts", version: doc.version },
          edits: [edit(0, 0, 5, "ALPHA")],
        },
        {
          textDocument: { uri: "file:///w/a.ts", version: doc.version },
          edits: [edit(0, 11, 16, "GAMMA")],
        },
      ],
    },
    host,
  );

  assert.equal(result.applied, true, result.failureReason);
  assert.equal(doc.text, "ALPHA beta GAMMA\n");
  assert.equal(doc.version, before + 1, "still one version for the whole edit");
  assert.deepEqual(ranges, [null], "and applied as a whole text, not as ranges");
});
