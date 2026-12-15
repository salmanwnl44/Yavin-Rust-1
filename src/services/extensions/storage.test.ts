// IDE-07: an extension's own state -- what a refused write tells the extension, and what two
// windows writing the same records see of each other.
import assert from "node:assert/strict";
import test from "node:test";
import type { WorkspaceId } from "../terminalProtocol.ts";
import type { ExtensionError } from "./errors.ts";
import {
  createExtensionStorage,
  globalStorageKey,
  nativeStateBackend,
  workspaceStorageKey,
} from "./storage.ts";

const A = "file://c:/work" as WorkspaceId;

/** A `Storage`, optionally one that refuses to store anything (its quota is used up). */
function memoryStorage(options: { full?: boolean } = {}): Storage {
  const data = new Map<string, string>();
  return {
    get length() {
      return data.size;
    },
    clear: () => data.clear(),
    getItem: (key) => data.get(key) ?? null,
    key: (index) => [...data.keys()][index] ?? null,
    removeItem: (key) => void data.delete(key),
    setItem: (key, value) => {
      if (options.full) throw new DOMException("quota", "QuotaExceededError");
      data.set(key, String(value));
    },
  };
}

test("a write the browser refuses is told to the extension, not lost quietly", async () => {
  const storage = memoryStorage({ full: true });
  const store = createExtensionStorage(storage);
  const state = store.global("acme.hello");
  await assert.rejects(
    state.update("count", 3),
    (error: ExtensionError) =>
      error.code === "StorageLimit" && /could not be stored/.test(error.message),
  );
  // The value it could not store is not kept either: `get` says what a restart would say.
  assert.equal(state.get("count"), undefined);
  assert.deepEqual(state.keys(), []);
  assert.equal(storage.getItem(globalStorageKey("acme.hello")), null);
});

test("two windows over one storage see each other's state and never write over each other's keys", async () => {
  const storage = memoryStorage();
  const one = createExtensionStorage(storage);
  const two = createExtensionStorage(storage);
  // Both windows hold the record open before either writes.
  const here = one.workspace(A, "acme.hello");
  const there = two.workspace(A, "acme.hello");
  await here.update("count", 3);
  assert.equal(there.get("count"), 3, "the other window reads what this one stored");
  await there.update("open", ["x"]);
  assert.equal(here.get("open")?.toString(), "x");
  assert.deepEqual(JSON.parse(storage.getItem(workspaceStorageKey(A, "acme.hello"))!), {
    version: 1,
    values: { count: 3, open: ["x"] },
  });
  // A key one window removes is gone in the other, and the rest is left alone.
  await there.update("count", undefined);
  assert.deepEqual(here.keys(), ["open"]);
});

/**
 * The native store (FEXT-7.1) stands in for `localStorage` in Yavin. It merges under a lock, so
 * what it is handed is only the keys that changed and what it answers is the whole record --
 * which is what the window then holds. The merge itself is tested natively
 * (`extension_state.rs`); this is the window's half of the contract.
 */
function fakeBackend() {
  const records = new Map<string, Record<string, unknown>>();
  const asked: string[] = [];
  const nameOf = (scope: { kind: string; workspace?: string }, id: string) =>
    `${scope.kind}:${scope.workspace ?? ""}:${id}`;
  return {
    records,
    asked,
    backend: {
      async read(scope: never, id: string) {
        asked.push(`read ${nameOf(scope, id)}`);
        return { ...(records.get(nameOf(scope, id)) ?? {}) };
      },
      async update(scope: never, id: string, changes: Record<string, unknown>) {
        asked.push(`update ${nameOf(scope, id)} ${Object.keys(changes).join(",")}`);
        const record = { ...(records.get(nameOf(scope, id)) ?? {}) };
        for (const [key, value] of Object.entries(changes)) {
          // `undefined` removes, as the backend contract says. `nativeStateBackend` is what
          // turns that into the `null` the native command takes, since `undefined` does not
          // survive JSON -- tested below.
          if (value === undefined) delete record[key];
          else record[key] = value;
        }
        records.set(nameOf(scope, id), record);
        return { ...record };
      },
      async removeAll(id: string) {
        let gone = 0;
        for (const key of [...records.keys()])
          if (key.endsWith(`:${id}`) && records.delete(key)) gone += 1;
        return gone;
      },
    },
  };
}

test("FEXT-7.1 a native record is changed one key at a time and read back as it stands", async () => {
  const shared = fakeBackend();
  const one = createExtensionStorage(null, () => {}, shared.backend as never);
  const two = createExtensionStorage(null, () => {}, shared.backend as never);
  const here = one.workspace(A, "acme.hello");
  const there = two.workspace(A, "acme.hello");

  await here.update("count", 3);
  // Only the key that changed is sent -- the merge is the store's, not this window's, which is
  // the whole reason two windows no longer overwrite each other.
  assert.deepEqual(shared.asked, ["update workspace:file://c:/work:acme.hello count"]);
  assert.equal(here.get("count"), 3, "and the window holds what the store answered");

  // The other window has not looked yet, so it does not pretend to know.
  assert.deepEqual(there.keys(), []);
  await there.refresh();
  assert.equal(there.get("count"), 3);

  // A write from the second window keeps the first window's key without having read it.
  await there.update("open", ["x"]);
  assert.deepEqual(shared.records.get("workspace:file://c:/work:acme.hello"), {
    count: 3,
    open: ["x"],
  });
  await there.update("count", undefined);
  assert.deepEqual(there.keys(), ["open"], "a removal is a change like any other");
  assert.deepEqual(shared.records.get("workspace:file://c:/work:acme.hello"), { open: ["x"] });

  // A window that never read the record still ends up holding all of it: what it caches is
  // the record the store answered with, not the one key it asked to change. Without that, a
  // window would drop every key another window had stored.
  const late = createExtensionStorage(null, () => {}, shared.backend as never).workspace(
    A,
    "acme.hello",
  );
  assert.deepEqual(late.keys(), [], "it has not looked yet");
  await late.update("extra", true);
  assert.deepEqual(late.keys().sort(), ["extra", "open"]);

  // Scopes are their own records: a key stored globally is not in the workspace's record,
  // which is read again here so that the answer is the store's and not this window's cache.
  await one.global("acme.hello").update("only", "global");
  await here.refresh();
  assert.equal(here.get("only"), undefined);
  assert.equal(one.global("acme.hello").get("only"), "global");
  assert.deepEqual(
    [...shared.records.keys()],
    ["workspace:file://c:/work:acme.hello", "global::acme.hello"],
  );
});

test("FEXT-7.1 a native record the store refuses is told to the extension and not held", async () => {
  const shared = fakeBackend();
  const refusing = {
    ...shared.backend,
    update: async () => {
      throw new Error("Storing this would exceed 64 KiB for this extension.");
    },
  };
  const store = createExtensionStorage(null, () => {}, refusing as never);
  const memento = store.global("acme.hello");
  await assert.rejects(
    () => memento.update("big", "x"),
    (error: ExtensionError) => {
      assert.equal(error.code, "StorageLimit");
      assert.match(error.message, /64 KiB/);
      return true;
    },
  );
  assert.deepEqual(memento.keys(), [], "nothing is held that was not stored");
});

test("FEXT-7.1 a state read that fails leaves what the window has rather than emptying it", async () => {
  const shared = fakeBackend();
  const said: string[] = [];
  const store = createExtensionStorage(null, (_, message) => void said.push(message), {
    ...shared.backend,
    read: async () => {
      throw new Error("Another window is writing this extension's state; try again.");
    },
  } as never);
  const memento = store.global("acme.hello");
  await memento.update("kept", 1);
  await memento.refresh();
  assert.equal(memento.get("kept"), 1, "the last known record, not an empty one");
  assert.match(said[0] ?? "", /could not be read/);
});

test("FEXT-7.1 removing an extension's state goes to the store, in every scope", async () => {
  const shared = fakeBackend();
  const store = createExtensionStorage(null, () => {}, shared.backend as never);
  await store.global("acme.hello").update("k", 1);
  await store.workspace(A, "acme.hello").update("k", 1);
  await store.global("acme.other").update("k", 1);
  assert.equal(await store.removeAll("acme.hello"), 2);
  assert.deepEqual([...shared.records.keys()], ["global::acme.other"]);
});

test("FEXT-7.1 the native command is given null for a key to remove, not undefined", async () => {
  const sent: { command: string; args: Record<string, unknown> }[] = [];
  const backend = nativeStateBackend((async (command: string, args: Record<string, unknown>) => {
    sent.push({ command, args });
    return { version: 1, values: {} };
  }) as never);
  await backend.update({ kind: "workspace", workspace: A }, "acme.hello", {
    gone: undefined,
    kept: 2,
  });
  assert.equal(sent[0]?.command, "extension_state_update");
  assert.deepEqual(sent[0]?.args, {
    scope: "workspace",
    workspace: A,
    id: "acme.hello",
    // `undefined` would be dropped by JSON and read as "leave this key alone", which is the
    // opposite of what was asked.
    changes: { gone: null, kept: 2 },
  });
  await backend.read({ kind: "global" }, "acme.hello");
  assert.deepEqual(sent[1]?.args, { scope: "global", workspace: null, id: "acme.hello" });
});

test("with neither a store nor a browser, nothing is kept and nothing throws", async () => {
  // Neither happens in Yavin (native) nor in a browser (localStorage); a window with no way to
  // keep state at all stores nothing rather than failing an extension's write.
  const store = createExtensionStorage(null);
  const memento = store.global("acme.hello");
  await memento.update("k", 1);
  assert.equal(memento.get("k"), undefined, "there is nowhere for it to have gone");
  assert.equal(await store.removeAll("acme.hello"), 0);
  assert.equal(
    globalStorageKey("acme.hello"),
    "yavin.extensions.global:acme.hello",
    "and the keys are still the records' names",
  );
});
