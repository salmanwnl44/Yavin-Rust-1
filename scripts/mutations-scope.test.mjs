// Which security mutations a pull request runs (REL-5).
//
// The full run is 206 mutations at one test build each -- about four hours, which is why it was
// tagged-only, and why a change that cost a protection its test went unnoticed until release day.
// A branch can only break the protections whose files it touches, so a pull request runs that
// subset, selected from its own diff.
//
// What has to hold is the selection: too narrow and a branch's protections go unchecked, which is
// the bug this replaces; too wide and the job is the four-hour one again.

import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { mutationsTouching } from "./security-mutations.mjs";

const read = (relative) => readFileSync(fileURLToPath(new URL(relative, import.meta.url)), "utf8");
const all = JSON.parse(read("./security-mutations.json")).mutations;
const ci = read("../.github/workflows/ci.yml");

test("a changed file selects every mutation that edits it, and no others", () => {
  // `openvsx.rs` is the registry install path; EXT-09 M1 is "install ignores the verdict".
  const chosen = mutationsTouching(["src-tauri/src/openvsx.rs"], all);
  assert.ok(chosen.length > 0, "a protected file selects its mutations");
  assert.ok(
    chosen.some((m) => m.id === "EXT-09 M1"),
    `EXT-09 M1 covers openvsx.rs; selected ${chosen.map((m) => m.id).join(", ")}`,
  );
  for (const m of chosen) {
    assert.ok(
      m.edits.some((e) => e.file === "src/openvsx.rs"),
      `${m.id} was selected but edits none of the changed files`,
    );
  }
});

test("a mutation with several files is selected by any one of them", () => {
  // Otherwise a branch could change one file of a multi-file protection and go unchecked.
  const multi = all.find((m) => new Set(m.edits.map((e) => e.file)).size > 1);
  if (!multi) return; // None today; the assertion below is what would matter if one appeared.
  for (const edit of multi.edits) {
    const chosen = mutationsTouching([`src-tauri/${edit.file}`], all);
    assert.ok(
      chosen.some((m) => m.id === multi.id),
      `${multi.id} should be selected by a change to ${edit.file} alone`,
    );
  }
});

test("a change to nothing protected selects nothing", () => {
  // The common case -- a docs or workflow change -- and it must not run a four-hour job.
  assert.deepEqual(mutationsTouching(["README.md", ".github/workflows/ci.yml"], all), []);
});

test("the paths compared are the ones git reports, from the repository root", () => {
  // A mutation's `file` is relative to `src-tauri`; `git diff --name-only` is relative to the
  // repository root. Comparing the two unprefixed silently selects nothing, which looks exactly
  // like a branch that touched nothing protected.
  assert.deepEqual(
    mutationsTouching(["src/openvsx.rs"], all),
    [],
    "a src-tauri-relative path is not what git reports and must not match",
  );
  assert.ok(mutationsTouching(["src-tauri/src/openvsx.rs"], all).length > 0);
});

test("every mutation's pattern still matches its file exactly once", () => {
  // The drift check, and the reason it is here rather than only in the runner.
  //
  // The runner reports DRIFTED and that is correct, but it costs a test build per mutation to
  // find out -- four hours for the full set -- and until #683 the full set only ran on a tag. Two
  // mutations had been pointing at code that moved: `EXT-19 M5`, whose pattern came to match
  // twice when a second key-id check appeared, and `EXT-33 H04`, whose inline match guard was
  // refactored into `still_the_chosen_code` and whose pattern then matched nothing at all. A
  // pattern that matches nothing proves nothing, and the suite stayed green throughout.
  //
  // Reading the file is enough to know this, so it is known in under a second, on every run.
  const drifted = [];
  for (const m of all) {
    for (const edit of m.edits) {
      const source = read(`../src-tauri/${edit.file}`);
      const found = source.split(edit.from).length - 1;
      if (found !== 1) drifted.push(`${m.id}: ${edit.file} matches ${found} times, not once`);
    }
  }
  assert.deepEqual(
    drifted,
    [],
    `a mutation that does not match exactly once proves nothing about the protection it names, ` +
      `and the runner only finds out after building its tests:\n  ${drifted.join("\n  ")}`,
  );
});

test("every conformance mutation's pattern still matches its file exactly once", () => {
  // The same check for the other set, which had none -- and that is how it was found out. The
  // reasoning above applies here word for word, but it was written about `security-mutations.json`
  // and only ever run against it, so `conformance-mutations.json` kept the hazard its comment
  // describes. `EXT-31 V07`'s pattern stopped matching when EXT-6.2 removed the `.yavin-none`
  // sentinel it selected on, and nothing said so until the runner reported DRIFTED in CI -- which
  // is exactly the slow, expensive way this test exists to replace.
  //
  // Their paths differ: a security mutation's file is relative to `src-tauri/`, a conformance
  // mutation's to the repository root.
  const conformance = JSON.parse(read("./conformance-mutations.json")).mutations;
  const drifted = [];
  for (const m of conformance) {
    for (const edit of m.edits) {
      const source = read(`../${edit.file}`);
      const found = source.split(edit.from).length - 1;
      if (found !== 1) drifted.push(`${m.id}: ${edit.file} matches ${found} times, not once`);
    }
  }
  assert.deepEqual(
    drifted,
    [],
    `a mutation that does not match exactly once proves nothing about the behaviour it names:\n  ${drifted.join("\n  ")}`,
  );
});

test("every mutation names a file that exists", () => {
  // A mutation whose file was moved selects on nothing and proves nothing. The runner itself
  // catches a pattern that stopped matching; this catches a path that stopped existing.
  for (const m of all) {
    for (const edit of m.edits) {
      assert.doesNotThrow(
        () => read(`../src-tauri/${edit.file}`),
        `${m.id} edits ${edit.file}, which is not in the tree`,
      );
    }
  }
});

test("importing the runner does not run it", () => {
  // It did. `node --test` on this file began patching `src-tauri` and had to be killed, which
  // left a mutation in the working tree -- the failure mode the runner's own `finally` exists to
  // prevent, reached by a route that never entered the `try`. The guard is what stops it.
  const source = read("./security-mutations.mjs");
  assert.match(source, /function isTheCommand\(\)/);
  assert.match(source, /pathToFileURL\(process\.argv\[1\]\)\.href/);
  assert.match(source, /if \(isTheCommand\(\)\) await main\(\);/);
  // And the work is inside `main`, not at the top level where an import reaches it.
  const top = source.slice(0, source.indexOf("async function main()"));
  assert.ok(!top.includes('spawnSync("cargo"'), "nothing runs cargo at module scope");
  assert.ok(!/^const results = \[\];/m.test(top), "the run loop is not at module scope");
});

test("the pull-request job runs the scoped set and the gate requires it", () => {
  assert.match(
    ci,
    /--since origin\/\$\{\{ github\.base_ref \}\}/,
    "the job scopes to the branch's own diff",
  );
  // `fetch-depth: 0`, because the selection needs the merge base and a shallow clone has none.
  const job = ci.slice(ci.indexOf("mutations-changed:"), ci.indexOf("\n  mutations:"));
  assert.match(job, /fetch-depth: 0/, "a shallow clone has no merge base to diff against");
  assert.match(job, /if: github\.event_name == 'pull_request'/);
  // And it is required, or a failure is only a red mark nobody has to act on.
  assert.match(ci, /pr \? \["mutations-changed"\] : \[\]/);
});
