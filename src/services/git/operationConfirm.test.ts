import assert from "node:assert/strict";
import test from "node:test";
import { abortQuestion, abortRequest, skipQuestion, skipRequest } from "./operationConfirm.ts";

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

test("ED-4.3 Abort asks through the app's dialog, which opens on Cancel", () => {
  let aborted = 0;
  const request = abortRequest("Merge", 1, () => void aborted++);
  assert.equal(request.title, "Abort merge");
  assert.equal(request.message, abortQuestion("Merge", 1));
  assert.equal(request.confirmLabel, "Abort Merge");
  // Resolved conflicts are thrown away with nothing kept aside, so a reflexive Enter on the
  // platform's confirm used to abandon them: focus belongs on Cancel.
  assert.equal(request.danger, true);
  assert.equal(aborted, 0, "asking must not already have aborted");
  request.submit?.("");
  assert.equal(aborted, 1);
});

test("ED-4.3 Skip asks through the app's dialog, which names the act in its button", () => {
  let skipped = 0;
  const request = skipRequest("Rebase", () => void skipped++);
  assert.equal(request.title, "Skip this commit");
  assert.equal(request.message, skipQuestion("Rebase"));
  assert.equal(request.confirmLabel, "Skip Commit");
  assert.equal(request.danger, true);
  assert.equal(skipped, 0);
  request.submit?.("");
  assert.equal(skipped, 1);
});
