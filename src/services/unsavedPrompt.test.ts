import assert from "node:assert/strict";
import test from "node:test";
import { unsavedAction, unsavedQuestion } from "./unsavedPrompt.ts";

test("ED-1 saving is on offer, whatever is about to throw the work away", () => {
  for (const context of ["close-editors", "close-window", "switch-workspace"] as const) {
    const question = unsavedQuestion(context, ["notes.md"]);
    assert.deepEqual(
      question.options.map((option) => option.value),
      ["save", "discard"],
      `${context} offers saving first`,
    );
    assert.match(question.title, /^Save notes\.md\?$/);
    assert.match(question.message, /not saved/);
  }
  // What is about to happen is named, so the question is never ambiguous.
  assert.match(unsavedQuestion("close-window", ["a.ts"]).message, /closing Yavin without saving/);
  assert.match(
    unsavedQuestion("switch-workspace", ["a.ts"]).message,
    /opening another folder without saving/,
  );
  assert.match(unsavedQuestion("close-editors", ["a.ts"]).message, /closing without saving/);
});

test("ED-1 the files are named while there are few of them, and counted after that", () => {
  const titles = (names: string[]) => unsavedQuestion("close-editors", names).title;
  assert.equal(titles(["a.ts"]), "Save a.ts?");
  assert.equal(titles(["a.ts", "b.ts"]), "Save a.ts and b.ts?");
  assert.equal(titles(["a.ts", "b.ts", "c.ts"]), "Save a.ts, b.ts and c.ts?");
  assert.equal(titles(["a.ts", "b.ts", "c.ts", "d.ts"]), "Save 4 files?");
  // One file is one choice; several are saved together.
  assert.equal(unsavedQuestion("close-editors", ["a.ts"]).options[0].label, "Save");
  assert.equal(unsavedQuestion("close-editors", ["a.ts", "b.ts"]).options[0].label, "Save All");
});

test("ED-1 an answer nobody chose is read as cancel", () => {
  assert.equal(unsavedAction("save"), "save");
  assert.equal(unsavedAction("discard"), "discard");
  for (const odd of ["", "Save", "cancel", "dismissed", "SAVE"])
    assert.equal(unsavedAction(odd), "cancel", odd);
});
