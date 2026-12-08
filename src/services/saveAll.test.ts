import assert from "node:assert/strict";
import test from "node:test";
import { saveAllProblem, saveEach } from "./saveAll.ts";

test("ED-6 Save All saves every document; one that fails does not stop the rest", async () => {
  const saved: string[] = [];
  const item = (name: string, fails?: string) => ({
    name,
    save: async () => {
      if (fails) throw new Error(fails);
      saved.push(name);
    },
  });
  const outcome = await saveEach([
    item("a.ts"),
    item("b.ts", "It changed on disk."),
    item("c.ts"),
    item("Untitled-1", "Save As was cancelled."),
    item("d.ts"),
  ]);
  assert.deepEqual(saved, ["a.ts", "c.ts", "d.ts"]);
  assert.equal(outcome.saved, 3);
  assert.deepEqual(outcome.failures, [
    { name: "b.ts", reason: "It changed on disk." },
    { name: "Untitled-1", reason: "Save As was cancelled." },
  ]);
  assert.equal(
    saveAllProblem(outcome),
    "Saved 3 of 5 files. Not saved -- b.ts: It changed on disk. Untitled-1: Save As was cancelled.",
  );
});

test("ED-6 a Save All that saved everything has nothing to report", async () => {
  const outcome = await saveEach([{ name: "a.ts", save: async () => {} }]);
  assert.deepEqual(outcome, { saved: 1, failures: [] });
  assert.equal(saveAllProblem(outcome), null);
  assert.equal(saveAllProblem(await saveEach([])), null);
});

test("ED-6 a failure that is not an Error is still said", async () => {
  const outcome = await saveEach([
    {
      name: "a.ts",
      save: () => Promise.reject("locked"),
    },
  ]);
  assert.deepEqual(outcome.failures, [{ name: "a.ts", reason: "locked" }]);
});
