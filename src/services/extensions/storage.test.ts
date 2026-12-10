// IDE-07: an extension's own state -- what a refused write tells the extension, and what two
// windows writing the same records see of each other.
import assert from "node:assert/strict";
import test from "node:test";
import type { WorkspaceId } from "../terminalProtocol.ts";
import type { ExtensionError } from "./errors.ts";
import { createExtensionStorage, globalStorageKey, workspaceStorageKey } from "./storage.ts";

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
