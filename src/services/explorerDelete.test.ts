import assert from "node:assert/strict";
import test from "node:test";
import { deleteEach, deleteProblem, outermost } from "./explorerDelete.ts";
import { isWithin } from "./workspace.ts";

const dir = (path: string) => ({ path, isDir: true });
const file = (path: string) => ({ path, isDir: false });

test("ED-4 a folder selected with things inside it is deleted once, as the folder", () => {
  const picked = [file("/w/src/a.ts"), dir("/w/src"), file("/w/src/deep/b.ts"), file("/w/c.ts")];
  assert.deepEqual(
    outermost(picked, isWithin).map((entry) => entry.path),
    ["/w/src", "/w/c.ts"],
  );
  // A name that only starts the same is not inside; the same entry twice is one.
  assert.deepEqual(
    outermost([dir("/w/src"), file("/w/src2/a.ts"), dir("/w/src")], isWithin).map((e) => e.path),
    ["/w/src", "/w/src2/a.ts"],
  );
  assert.deepEqual(outermost([], isWithin), []);
});

test("ED-4 one entry that cannot be deleted does not stop the others", async () => {
  const removed: string[] = [];
  const outcome = await deleteEach(
    [file("/w/a.ts"), file("/w/locked.ts"), dir("/w/d")],
    async (entry) => {
      if (entry.path === "/w/locked.ts") throw new Error("Access is denied.");
      removed.push(entry.path);
    },
  );
  assert.deepEqual(removed, ["/w/a.ts", "/w/d"]);
  assert.deepEqual(
    outcome.done.map((entry) => entry.path),
    ["/w/a.ts", "/w/d"],
  );
  assert.equal(
    deleteProblem(outcome),
    "Deleted 2 of 3 items. Not deleted -- locked.ts: Access is denied.",
  );
  assert.equal(deleteProblem(await deleteEach([file("/w/x")], async () => {})), null);
});
