// Every unit test on disk is a unit test the suite runs (REL-5.7).
//
// `npm test`'s glob was `src/services/**/*.test.ts`. There is no test file outside
// `src/services` today, so it excluded nothing -- which is exactly what makes it a trap rather
// than a bug: a test written beside the code it covers, in `src/editor/` or `src/components/`,
// would be collected by no glob, run by nothing, and reported by nobody. `npm test` would say
// "1842 passed" with the new file untouched, and so would CI.
//
// The glob is now `src/**/*.test.ts`, which changes nothing about what runs today (1842 before,
// 1842 after). This test is what keeps it true: it walks `src/` for test files and checks each
// one against the globs the `test` script actually names, so a file the suite would silently
// skip fails the suite instead.
//
// Checking the globs against the filesystem rather than asserting their text, because the text
// can be right while matching nothing -- a `.test.tsx` file against a `*.test.ts` pattern, say,
// which is the case this would otherwise miss.

import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { join, matchesGlob } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));

/** Every path under `dir` that names itself a test, relative to the repository root. */
function testFiles(dir) {
  const found = [];
  for (const entry of readdirSync(join(root, dir), { withFileTypes: true })) {
    const path = `${dir}/${entry.name}`;
    if (entry.isDirectory()) found.push(...testFiles(path));
    else if (/\.test\.(ts|tsx|mts|cts|js|mjs)$/.test(entry.name)) found.push(path);
  }
  return found;
}

/** The glob arguments the `test` script passes to `node --test`. */
function globs() {
  const pkg = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
  return (pkg.scripts.test ?? "")
    .split(/\s+/)
    .filter((word) => word.includes("*"))
    .map((word) => word.replace(/^["']|["']$/g, ""));
}

test("the test script names globs at all", () => {
  const patterns = globs();
  assert.ok(patterns.length > 0, `no globs in the test script: ${patterns.join(" ")}`);
  // The shape that matters: one of them has to reach below `src/`'s first level, or a test in
  // `src/editor/` is outside the suite however many patterns there are.
  assert.ok(
    patterns.some((p) => p.startsWith("src/**/")),
    `no pattern reaches all of src/: ${patterns.join(" ")}`,
  );
});

test("every test file under src/ is matched by one of them", () => {
  const patterns = globs();
  const missed = testFiles("src").filter((file) => !patterns.some((p) => matchesGlob(file, p)));
  assert.deepEqual(
    missed,
    [],
    `test files the suite would not run: a test nothing runs is worse than no test, because the ` +
      `count goes up and the coverage does not. For a .test.ts file, widen the glob in ` +
      `package.json's \`test\` script. For a .test.tsx file, widening will not help: ` +
      `--experimental-strip-types removes type annotations and does not compile JSX, so such a ` +
      `test needs a runner this script does not have -- put the logic in a .test.ts beside it, ` +
      `or render it through Playwright in tests/ui instead.`,
  );
});

test("the scripts/ tests are collected too", () => {
  // The same trap one directory over: `scripts/*.test.mjs` is flat, deliberately, and every test
  // there is at the top level. If one is ever nested, this says so rather than letting it idle.
  const patterns = globs();
  const missed = testFiles("scripts").filter((file) => !patterns.some((p) => matchesGlob(file, p)));
  assert.deepEqual(missed, [], "script tests outside the glob");
});

test("the files it found are the ones it should have found", () => {
  // A walk that returns nothing would make the two tests above pass without checking anything.
  const found = testFiles("src");
  assert.ok(found.length > 100, `only ${found.length} test files under src/ -- the walk is wrong`);
  assert.ok(
    found.includes("src/services/workspaceSession.test.ts"),
    "a known test file is in the walk's results",
  );
});
