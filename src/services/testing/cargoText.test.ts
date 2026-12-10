import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { parseCargoText } from "./cargoText.ts";
import type { TestCase, TestReport } from "./model.ts";

/**
 * Every assertion here runs against bytes a real `cargo test` printed on the stable toolchain
 * this repository pins — see `fixtures/README.md` for the crates and the commands. Nothing is
 * authored, because a human-output parser is only worth anything against output a human did not
 * write.
 */
const fixture = (name: string): string =>
  readFileSync(new URL(`./fixtures/${name}`, import.meta.url), "utf8");

const cases = (report: TestReport): TestCase[] => report.files.flatMap((f) => [...f.cases]);
const named = (report: TestReport, label: string): TestCase =>
  cases(report).find((c) => c.label === label) ??
  assert.fail(`no case labelled ${label} in ${cases(report).map((c) => c.label)}`);

test("a passing run is every target's cases, with no diagnostics", () => {
  const report = parseCargoText(fixture("cargo-pass.txt"), 250);
  assert.equal(report.compiled, true, "the build succeeded");
  assert.deepEqual(report.summary, {
    passed: 1,
    failed: 0,
    skipped: 0,
    total: 1,
    durationMs: 250,
  });
  assert.equal(report.diagnostics, undefined, "nothing failed to build");
  const works = named(report, "works");
  assert.equal(works.status, "passed");
  assert.deepEqual(works.ancestors, ["suite"]);
  assert.equal(works.id, "suite\u0000suite::works", "the same id the JSON parser would give");
  assert.equal(works.durationMs, undefined, "stable libtest reports no per-test time");
});

test("a failure keeps its captured output, its panic message and its location", () => {
  const report = parseCargoText(fixture("cargo-failing.txt"));
  assert.deepEqual(report.summary, {
    passed: 1,
    failed: 1,
    skipped: 0,
    total: 2,
    durationMs: undefined,
  });
  const divides = named(report, "divides");
  assert.equal(divides.status, "failed");
  assert.equal(divides.location.file, "alpha/src/lib.rs", "backslashes are normalised");
  assert.equal(divides.location.line, 30);
  assert.equal(divides.location.column, 13);
  assert.match(divides.message ?? "", /about to divide/, "what the test printed is kept");
  assert.match(divides.message ?? "", /arithmetic is broken/, "and so is the panic message");
  assert.doesNotMatch(
    divides.message ?? "",
    /^failures:$/m,
    "libtest's trailing list of failed names is not part of the message",
  );
  // The pass in the same suite is unaffected, and the file groups by top module.
  assert.equal(named(report, "adds").status, "passed");
  assert.deepEqual(
    report.files.map((f) => f.file),
    ["math"],
  );
  assert.equal(report.files[0]!.status, "failed", "a file with a failure is failed");
});

test("an ignored test is skipped, with or without a reason", () => {
  const report = parseCargoText(fixture("cargo-ignored.txt"));
  assert.deepEqual(report.summary, {
    passed: 1,
    failed: 1,
    skipped: 2,
    total: 4,
    durationMs: undefined,
  });
  assert.equal(named(report, "slow").status, "skipped");
  const networked = named(report, "networked");
  assert.equal(networked.status, "skipped");
  assert.equal(networked.message, undefined, "an ignore reason is not a failure message");
});

test("a doc-test is grouped under the source file its name names", () => {
  const report = parseCargoText(fixture("cargo-doctests.txt"));
  assert.deepEqual(report.summary, {
    passed: 1,
    failed: 1,
    skipped: 0,
    total: 2,
    durationMs: undefined,
  });
  assert.deepEqual(
    report.files.map((f) => f.file),
    ["alpha/src/lib.rs"],
    "both doc-tests belong to the file they document, not to a module",
  );
  const sub = named(report, "sub (line 12)");
  assert.equal(sub.status, "failed");
  assert.deepEqual(sub.ancestors, [], "a doc-test has no module ancestry");
  assert.equal(sub.location.file, "alpha/src/lib.rs");
  assert.equal(sub.location.line, 12, "the line in its own name, not the panic's");
  assert.match(sub.message ?? "", /left: 3/);
  assert.equal(named(report, "add (line 3)").status, "passed");
});

test("a build failure is diagnostics and compiled=false, never a failed test", () => {
  const report = parseCargoText(fixture("cargo-build-error.txt"));
  assert.equal(report.compiled, false);
  assert.deepEqual(report.summary, {
    passed: 0,
    failed: 0,
    skipped: 0,
    total: 0,
    durationMs: undefined,
  });
  assert.equal(report.files.length, 0, "no tests ran");
  const diagnostics = report.diagnostics ?? [];
  assert.equal(diagnostics.length, 2, `two rustc errors: ${JSON.stringify(diagnostics)}`);
  assert.match(diagnostics[0]!.message, /^error\[E0308\]: mismatched types/);
  assert.match(diagnostics[0]!.message, /expected `i32`, found `&str`/, "the whole block is kept");
  assert.equal(diagnostics[0]!.file, "beta/src/lib.rs");
  assert.equal(diagnostics[0]!.line, 2);
  assert.equal(diagnostics[0]!.column, 18);
  assert.match(diagnostics[1]!.message, /E0425/);
  assert.equal(diagnostics[1]!.line, 3);
});

test("cargo's own run-status errors are not compiler diagnostics", () => {
  // `error: test failed, to rerun pass …` and `error: 1 target failed:` are Cargo reporting a
  // failed test, and the fixture's build succeeded: reading them as build errors would turn
  // every failing run into "the project does not compile".
  const report = parseCargoText(fixture("cargo-failing.txt"));
  assert.equal(report.compiled, true);
  assert.equal(report.diagnostics, undefined);
  assert.equal(report.summary.failed, 1, "the failure is a test failure");
});

test("a whole-workspace run keeps every target's cases apart", () => {
  const report = parseCargoText(fixture("cargo-multi-crate.txt"));
  assert.equal(report.compiled, true);
  // alpha's lib (1 pass, 1 fail, 2 ignored), alpha's tests/cli.rs (1 pass), beta's lib (1 pass),
  // alpha's doc-tests (1 pass, 1 fail), beta's doc-tests (none).
  assert.deepEqual(report.summary, {
    passed: 4,
    failed: 2,
    skipped: 2,
    total: 8,
    durationMs: undefined,
  });
  assert.deepEqual(
    report.files.map((f) => f.file).sort(),
    ["alpha/src/lib.rs", "math", "runs_from_the_outside", "suite", "tests"],
    "doc-tests by file, unit tests by top module, as the JSON parser groups them",
  );
  assert.equal(named(report, "divides").status, "failed");
  assert.equal(named(report, "sub (line 12)").status, "failed", "the doc-test failure too");
  assert.equal(named(report, "runs_from_the_outside").status, "passed");
  assert.equal(named(report, "works").status, "passed", "beta's own test, in its own group");
  // Cargo's target headers are on the other stream, below every suite they announce, so each is
  // paired to its suite by position. Getting that wrong would label the integration test and the
  // doc-tests as having run in the lib.
  assert.equal(named(report, "divides").project, "src/lib.rs");
  assert.equal(named(report, "runs_from_the_outside").project, "tests/cli.rs");
  assert.equal(named(report, "sub (line 12)").project, "doc-tests alpha");
});

test("empty output is an empty report, not an error", () => {
  const report = parseCargoText("");
  assert.deepEqual(report.summary, {
    passed: 0,
    failed: 0,
    skipped: 0,
    total: 0,
    durationMs: undefined,
  });
  assert.equal(report.files.length, 0);
  assert.equal(report.compiled, undefined, "nothing says whether it built");
  assert.equal(report.diagnostics, undefined);
});

test("a test that prints libtest's own shapes does not become extra cases", () => {
  // The IDE's own suite prints failing-test transcripts. Everything inside a captured
  // `---- … stdout ----` block is the test's output, never a result line of its own.
  const output = [
    "",
    "running 1 test",
    "test printer ... FAILED",
    "",
    "failures:",
    "",
    "---- printer stdout ----",
    "running 3 tests",
    "test imaginary::one ... ok",
    "test imaginary::two ... FAILED",
    "test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 9.99s",
    "error[E0001]: a transcript, not a build error",
    "",
    "failures:",
    "    printer",
    "",
    "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s",
    "",
    "     Running unittests src/lib.rs (target/debug/deps/thing-1.exe)",
  ].join("\n");
  const report = parseCargoText(output);
  assert.equal(report.summary.total, 1, "one real case");
  assert.equal(report.summary.failed, 1);
  assert.equal(report.compiled, true, "the transcript's error[E0001] is not a build failure");
  assert.equal(report.diagnostics, undefined);
  assert.match(named(report, "printer").message ?? "", /imaginary::two/);
});

test("colour sequences in the output do not hide the results", () => {
  const output = [
    "",
    "running 1 test",
    "\u001b[32mtest\u001b[0m suite::works ... \u001b[32mok\u001b[0m",
    "",
    "test result: \u001b[32mok\u001b[0m. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s",
  ].join("\n");
  const report = parseCargoText(output);
  assert.equal(report.summary.passed, 1);
  assert.equal(named(report, "works").status, "passed");
});
