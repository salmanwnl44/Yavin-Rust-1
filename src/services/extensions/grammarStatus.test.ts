import assert from "node:assert/strict";
import test from "node:test";

import { createGrammarStatus, type StruckOutGrammar } from "./grammarStatus.ts";

const struck = (scopeName: string, extensionId = "acme.lang"): StruckOutGrammar => ({
  scopeName,
  extensionId,
  detail: `The grammar ${scopeName} took too long.`,
});

test("FEXT-5.2 a struck-out grammar is reported where the Extensions view can show it", () => {
  const status = createGrammarStatus();
  let announced = 0;
  const stop = status.subscribe(() => void announced++);

  assert.deepEqual(status.getSnapshot(), []);
  status.record(struck("source.slow"));
  status.record(struck("source.other", "acme.other"));
  assert.equal(announced, 2);
  assert.deepEqual(
    status.getSnapshot().map((one) => one.scopeName),
    ["source.slow", "source.other"],
  );
  // Filed under the extension that contributed it, so each view shows only its own.
  assert.deepEqual(
    status.forExtension("acme.lang").map((one) => one.scopeName),
    ["source.slow"],
  );
  assert.deepEqual(
    status.forExtension("acme.other").map((one) => one.scopeName),
    ["source.other"],
  );
  assert.deepEqual(status.forExtension("acme.nothing"), []);
  stop();
});

test("FEXT-5.2 a retry clears the report and asks the editor to try the grammar again", () => {
  const status = createGrammarStatus();
  const retried: string[] = [];
  status.record(struck("source.slow"));

  // No editor yet: a view must not offer a button that would do nothing.
  assert.equal(status.canRetry(), false);

  const unprovide = status.provide((scopeName) => void retried.push(scopeName));
  assert.equal(status.canRetry(), true);

  let announced = 0;
  const stop = status.subscribe(() => void announced++);
  status.retry("source.slow");
  assert.deepEqual(retried, ["source.slow"]);
  assert.deepEqual(status.getSnapshot(), [], "the problem the user acted on is gone");
  assert.equal(announced, 1);

  // An editor closing takes the retry with it; what was reported stays reported.
  status.record(struck("source.slow"));
  unprovide();
  assert.equal(status.canRetry(), false);
  status.retry("source.slow");
  assert.deepEqual(retried, ["source.slow"], "no editor, nothing to ask");
  assert.deepEqual(status.getSnapshot(), [], "but the user still acted on it");
  stop();
});

test("FEXT-5.2 the newest account of a grammar replaces the last, and absent grammars are forgotten", () => {
  const status = createGrammarStatus();
  status.record(struck("source.slow"));
  status.record({ ...struck("source.slow"), detail: "and again, on a bigger file" });
  assert.equal(status.getSnapshot().length, 1, "one grammar, one problem");
  assert.equal(status.getSnapshot()[0]!.detail, "and again, on a bigger file");

  status.record(struck("source.gone"));
  let announced = 0;
  const stop = status.subscribe(() => void announced++);
  // What the store still contributes after an update, a disable or an uninstall.
  status.keepOnly(["source.slow"]);
  assert.deepEqual(
    status.getSnapshot().map((one) => one.scopeName),
    ["source.slow"],
  );
  assert.equal(announced, 1);
  // Nothing changed: no announcement, so a window that re-publishes the same grammars does not
  // make every view re-render.
  status.keepOnly(["source.slow"]);
  assert.equal(announced, 1);
  stop();
});

test("one listener's failure does not stop the others", () => {
  const status = createGrammarStatus();
  const seen: string[] = [];
  status.subscribe(() => {
    throw new Error("no");
  });
  status.subscribe(() => void seen.push("second"));
  status.record(struck("source.slow"));
  assert.deepEqual(seen, ["second"]);
});
