/**
 * Parser for Cargo's **ordinary human test output** (LANG-9.2) — the results every toolchain
 * prints, and so the ones nearly every user and this repository's own CI actually get.
 *
 * Its sibling {@link ./cargoJson.ts} reads libtest's JSON events, which need
 * `-Z unstable-options` and so a nightly toolchain. The native side probes the toolchain the
 * workspace really has and says which strategy it used, so a run is never parsed by the wrong
 * one (`test_runner.rs`, `adapters.ts`).
 *
 * ## What it is handed
 *
 * libtest writes its results to **standard output** while Cargo writes its own `Running …` /
 * `Doc-tests …` target headers, its progress and its compiler errors to **standard error**, so
 * the native side returns the two joined, standard output first (`fixtures/README.md`). A header
 * therefore never sits above the suite it announces. Cargo runs test binaries one at a time and
 * neither stream reorders itself, so the _k_-th header belongs to the _k_-th `running N tests`
 * suite, and that is how the two are paired here; a run with no headers at all still parses, it
 * just names no targets.
 *
 * ## What is kept apart from what
 *
 * A compiler error is a {@link TestReport.diagnostics} entry and sets `compiled = false`, never a
 * failed test case — exactly as in the JSON parser. Cargo's own run-status lines (`error: test
 * failed, to rerun pass …`, `error: 1 target failed:`) begin with `error: ` while the build
 * succeeded, so they are recognised and skipped: reading them as build errors would report every
 * failing test run as a project that does not compile.
 *
 * Everything inside a `---- <name> stdout ----` block is the test's own output and is never read
 * as a result line, so a test that prints a libtest transcript (this IDE's own suite does) adds
 * no phantom cases. The one shape that can still mislead is a test whose captured output
 * contains libtest's closing `failures:` list verbatim; that truncates the failure's message, and
 * cannot change any test's state.
 *
 * Grouping, case ids and panic locations come from the same helpers the JSON parser uses, so the
 * Test Explorer's tree does not move when a toolchain changes.
 */
import { locationFromOutput, partsOf } from "./cargoJson.ts";
import { aggregateStatus, caseId } from "./model.ts";
import type { TestCase, TestDiagnostic, TestFile, TestReport, TestStatus } from "./model.ts";

/** `running 4 tests` / `running 1 test`: the start of one target's results. */
const SUITE_START = /^\s*running (\d+) tests?\s*$/;
/** `test math::tests::adds ... ok`. The name is taken up to the **last** ` ... `. */
const CASE = /^test (.+) \.\.\. (.+)$/;
/** `test result: FAILED. 1 passed; 1 failed; …`: the end of a target's results. */
const SUITE_END = /^test result: /;
/** `---- math::tests::divides stdout ----`: the start of a failure's captured output. */
const CAPTURE_START = /^---- (.+) (?:stdout|stderr) ----$/;
/** Any capture header, for finding where the one before it ends. */
const ANY_CAPTURE = /^---- .+ ----$/;
/** `     Running unittests src\lib.rs (target\debug\deps\alpha-84.exe)`. */
const TARGET_HEADER = /^\s*Running (?:unittests )?(.+?) \(.+\)\s*$/;
/** `   Doc-tests alpha`. */
const DOC_HEADER = /^\s*Doc-tests (\S+)\s*$/;
/** `    Finished `test` profile […]`: the build got as far as running something. */
const FINISHED = /^\s*Finished [`'"]?\w/;
/** `error[E0308]: mismatched types` / `warning: unused variable: `x``. */
const DIAGNOSTIC_START = /^(error|warning)(\[[A-Za-z0-9_]+\])?: (.+)$/;
/** ` --> beta\src\lib.rs:2:18` inside a rustc diagnostic. */
const DIAGNOSTIC_AT = /^\s*-->\s*(.+?):(\d+):(\d+)\s*$/;
/** A doc-test names its own source and line: `alpha/src/lib.rs - sub (line 12)`. */
const DOC_CASE = /^(.*\.rs) - (.+) \(line (\d+)\)$/;
/** CSI escape sequences, in case something forced colour on (`CARGO_TERM_COLOR=always`). */
const ANSI = /\u001b\[[0-9;?]*[ -/]*[@-~]/g;

/**
 * Cargo's own progress and run-status messages, which share the `error: ` / `warning: ` prefix
 * with rustc's diagnostics but say nothing about compilation. `could not compile` is the one
 * that does, and it is the signal the build failed.
 */
const CARGO_STATUS = [
  /^error: (?:test|doctest|bench|benchmark)s? failed, to rerun pass /,
  /^error: \d+ targets? failed:/,
  /^error: test run failed/,
  /^warning: build failed, waiting for other jobs/,
  /^warning: \d+ warnings? emitted$/,
  /^error: \d+ errors? emitted$/,
];
/** What Cargo and rustc say when the build itself did not get through. */
const BUILD_FAILED = [/^error: could not compile /, /^error: aborting due to /];

/** One target's results, as the text gives them. */
interface RawSuite {
  readonly cases: Array<{ name: string; status: TestStatus }>;
  /** Failure name -> the captured output below it. */
  readonly captures: Map<string, string>;
}

/** Which target Cargo announced: a test binary, or a crate's doc-tests. */
type Target = { kind: "target"; label: string } | { kind: "doc"; label: string };

/** Windows libtest and Cargo print backslashes; everything else here speaks forward slashes. */
const forward = (path: string): string => path.replace(/\\/g, "/");

/** libtest's verdict word -> our status. A `bench:` line is a measurement, not a test. */
function statusOf(verdict: string): TestStatus | null {
  if (verdict.startsWith("ok")) return "passed";
  if (verdict.startsWith("FAILED")) return "failed";
  // `ignored` or `ignored, needs a network`: the reason is not a failure message.
  if (verdict.startsWith("ignored")) return "skipped";
  return null;
}

/** Whether the lines from `from` are libtest's closing list of failed names. */
function isFailureList(lines: readonly string[], from: number): boolean {
  for (let i = from; i < lines.length; i++) {
    const line = lines[i]!;
    if (line.trim() === "") continue;
    return /^\s{4}\S/.test(line);
  }
  return false;
}

/**
 * Where the captured block that starts at `from` ends: at the next capture header, or at
 * libtest's closing `failures:` list. A `test result:` line is only the end when neither of
 * those is there at all, so a transcript a test printed itself does not cut the block short.
 */
function captureEnd(lines: readonly string[], from: number): number {
  let fallback = -1;
  for (let i = from; i < lines.length; i++) {
    const line = lines[i]!;
    if (ANY_CAPTURE.test(line)) return i;
    if (line.trim() === "failures:" && isFailureList(lines, i + 1)) return i;
    if (fallback < 0 && SUITE_END.test(line)) fallback = i;
  }
  return fallback >= 0 ? fallback : lines.length;
}

/** The rustc diagnostic beginning at `from`: its block is every line up to the next blank one. */
function diagnosticAt(lines: readonly string[], from: number): { end: number; it: TestDiagnostic } {
  let end = from + 1;
  while (end < lines.length && lines[end]!.trim() !== "" && !DIAGNOSTIC_START.test(lines[end]!)) {
    end++;
  }
  const block = lines.slice(from, end);
  const at = block.map((line) => DIAGNOSTIC_AT.exec(line)).find((m) => m !== null);
  return {
    end,
    it: {
      message: block.join("\n").trimEnd(),
      file: at ? forward(at[1]!) : undefined,
      line: at ? Number(at[2]) : undefined,
      column: at ? Number(at[3]) : undefined,
    },
  };
}

export function parseCargoText(output: string, totalDurationMs?: number): TestReport {
  const lines = output.replace(ANSI, "").split(/\r?\n/);
  const suites: RawSuite[] = [];
  const targets: Target[] = [];
  const diagnostics: TestDiagnostic[] = [];
  let suite: RawSuite | null = null;
  let buildFailed = false;
  let sawFinished = false;

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i]!;

    // A failure's captured output: opaque, however much of libtest's own shape it contains.
    const capture = CAPTURE_START.exec(line);
    if (capture) {
      const end = captureEnd(lines, i + 1);
      const text = lines
        .slice(i + 1, end)
        .join("\n")
        .trim();
      (suite ?? suites[suites.length - 1])?.captures.set(forward(capture[1]!), text);
      i = end - 1;
      continue;
    }

    if (SUITE_START.test(line)) {
      suite = { cases: [], captures: new Map() };
      suites.push(suite);
      continue;
    }
    if (SUITE_END.test(line)) {
      suite = null;
      continue;
    }

    const result = CASE.exec(line);
    if (result) {
      const status = statusOf(result[2]!);
      if (status === null) continue; // a `bench:` measurement
      if (!suite) {
        // Output that lost its `running N tests` header: still a result, in a suite of its own.
        suite = { cases: [], captures: new Map() };
        suites.push(suite);
      }
      suite.cases.push({ name: forward(result[1]!), status });
      continue;
    }

    const target = TARGET_HEADER.exec(line);
    if (target) {
      targets.push({ kind: "target", label: forward(target[1]!) });
      continue;
    }
    const doc = DOC_HEADER.exec(line);
    if (doc) {
      targets.push({ kind: "doc", label: `doc-tests ${doc[1]!}` });
      continue;
    }
    if (FINISHED.test(line)) {
      sawFinished = true;
      continue;
    }

    if (BUILD_FAILED.some((pattern) => pattern.test(line))) {
      buildFailed = true;
      continue;
    }
    if (CARGO_STATUS.some((pattern) => pattern.test(line))) continue;
    if (DIAGNOSTIC_START.test(line)) {
      const { end, it } = diagnosticAt(lines, i);
      diagnostics.push(it);
      if (line.startsWith("error")) buildFailed = true;
      i = end - 1;
    }
  }

  // Cargo announces its targets in the order it runs them, and runs them one at a time, so the
  // k-th suite is the k-th target even though the headers arrive on the other stream.
  const byFile = new Map<string, TestCase[]>();
  const order: string[] = [];
  let passed = 0;
  let failed = 0;
  let skipped = 0;

  suites.forEach((raw, index) => {
    const target = targets[index];
    for (const { name, status } of raw.cases) {
      if (status === "passed") passed++;
      else if (status === "failed") failed++;
      else skipped++;
      const { group, testCase } = buildCase(name, status, raw.captures.get(name), target);
      if (!byFile.has(group)) {
        byFile.set(group, []);
        order.push(group);
      }
      byFile.get(group)!.push(testCase);
    }
  });

  const files: TestFile[] = order.map((file) => {
    const cases = byFile.get(file)!;
    return {
      id: file,
      kind: "file",
      file,
      label: file,
      cases,
      status: aggregateStatus(cases.map((c) => c.status)),
    };
  });

  return {
    files,
    summary: {
      passed,
      failed,
      skipped,
      total: passed + failed + skipped,
      durationMs: totalDurationMs,
    },
    diagnostics: diagnostics.length ? diagnostics : undefined,
    compiled: buildFailed ? false : sawFinished || suites.length > 0 ? true : undefined,
  };
}

/**
 * One case and the group it belongs in. A doc-test names its own source file and line
 * (`src/lib.rs - sub (line 12)`), which is a better home than any module, so it is grouped by
 * that file; anything else is grouped the way the JSON parser groups it, by its top module,
 * because that group name travels back as the `--filter` of a "run this file" and has to stay
 * something Cargo can match.
 *
 * `project` records which target Cargo ran the case in, the one thing the headers on the other
 * stream tell us that the test names do not.
 */
function buildCase(
  name: string,
  status: TestStatus,
  captured: string | undefined,
  target: Target | undefined,
): { group: string; testCase: TestCase } {
  const message = status === "failed" ? (captured ?? "test failed") : undefined;
  const doc = DOC_CASE.exec(name);
  const project = target?.label;
  if (doc) {
    const file = doc[1]!;
    return {
      group: file,
      testCase: {
        id: caseId(file, name),
        kind: "case",
        label: `${doc[2]!} (line ${doc[3]!})`,
        ancestors: [],
        // The doc-test's own line, not the panic's: a failing example reports the panic inside
        // the function it documents, which is not where the example is.
        location: { file, line: Number(doc[3]) },
        status,
        message,
        project,
      },
    };
  }
  const { file, ancestors, label } = partsOf(name);
  const at = locationFromOutput(captured);
  return {
    group: file,
    testCase: {
      id: caseId(file, name),
      kind: "case",
      label,
      ancestors,
      location: { file: at.file ?? file, line: at.line, column: at.column },
      status,
      message,
      project,
    },
  };
}
