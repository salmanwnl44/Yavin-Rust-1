import assert from "node:assert/strict";
import test from "node:test";
import { abortQuestion, skipQuestion } from "./operationConfirm.ts";

test("GIT-12 Abort says what is lost and how much is still in conflict", () => {
  assert.equal(
    abortQuestion("Rebase", 2),
    "Abort the rebase? Everything done in it so far is undone, including conflicts you have already resolved. 2 files are still in conflict.",
  );
  assert.match(abortQuestion("Merge", 1), /1 file is still in conflict\.$/);
  assert.match(abortQuestion("Cherry-pick", 0), /already resolved\.$/);
});

test("GIT-12 Skip says the commit is left out", () => {
  assert.equal(
    skipQuestion("Rebase"),
    "Skip this commit? The rebase continues without it: its changes are left out of the result.",
  );
});
