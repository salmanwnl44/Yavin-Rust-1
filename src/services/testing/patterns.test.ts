import { test } from "node:test";
import assert from "node:assert/strict";
import { exactly, literally } from "./patterns.ts";

test("a test's name becomes a pattern that matches exactly itself", () => {
  // Prose names that are also regular expressions: unescaped, none of these match their own test.
  for (const name of [
    "adds (1+1)",
    "a[0] is empty",
    "costs $1",
    "a.b.c",
    "either|or",
    "ends?",
    "back\\slash",
    "{braced}",
    "^anchored$",
  ]) {
    assert.match(name, new RegExp(exactly(name)), `${name} should match its own pattern`);
    assert.match(name, new RegExp(literally(name)));
  }
});

test("an exact pattern matches one name and not the names around it", () => {
  const pattern = new RegExp(exactly("adds two numbers"));
  assert.match("adds two numbers", pattern);
  assert.doesNotMatch("adds two numbers slowly", pattern);
  assert.doesNotMatch("quickly adds two numbers", pattern);
  // A different name that the unescaped text would have matched.
  assert.doesNotMatch("adds (1+1)", new RegExp(exactly("adds (1+1) ")));
});

test("a name is matched as text, never as a pattern of its own", () => {
  // `.` and `.*` would match other tests if they were read as a pattern.
  assert.doesNotMatch("adds Xone", new RegExp(exactly("adds .one")));
  assert.doesNotMatch("adds anything here", new RegExp(exactly("adds .*")));
  assert.match("adds .*", new RegExp(exactly("adds .*")));
});
