import assert from "node:assert/strict";
import test from "node:test";
import { bulkStageSummary, bulkUnstageable, planBulkStage } from "./bulkStage.ts";

const MARKED = ["<<<<<<< HEAD", "ours", "=======", "theirs", ">>>>>>> feature", ""].join("\r\n");

test("GIT-2 a bulk stage never stages a conflicted file that still has markers", async () => {
  const files: Record<string, string> = {
    "src/plain.ts": "x\n",
    "src/resolved.ts": "ours\n",
    "src/marked.ts": MARKED,
  };
  const plan = await planBulkStage(
    [
      { path: "src/plain.ts" },
      { path: "src/resolved.ts", conflict: "UU" },
      { path: "src/marked.ts", conflict: "UU" },
      { path: "src/deleted.ts", conflict: "DU" },
    ],
    async (path) => {
      const text = files[path];
      if (text === undefined) throw new Error("not found");
      return text;
    },
  );
  assert.deepEqual(plan.stage, ["src/plain.ts"]);
  // A conflicted file that cannot be read is left to the index-verifying path.
  assert.deepEqual(plan.resolve, ["src/resolved.ts", "src/deleted.ts"]);
  assert.deepEqual(plan.refused, ["src/marked.ts"]);
  const summary = bulkStageSummary(plan);
  assert.match(summary, /^Staged 3 files\./);
  assert.match(summary, /src\/marked\.ts/);
});

test("GIT-2 a bulk stage with nothing refused says only what it staged", async () => {
  const plan = await planBulkStage([{ path: "a" }], async () => "");
  assert.equal(bulkStageSummary(plan), "Staged 1 file.");
});

test("GIT-2 a bulk unstage leaves conflicted files alone: unstaging one drops its conflict state", () => {
  const entries = [{ path: "a" }, { path: "b", conflict: "UU" }, { path: "c", conflict: "" }];
  assert.deepEqual(
    bulkUnstageable(entries).map((entry) => entry.path),
    ["a", "c"],
  );
});
