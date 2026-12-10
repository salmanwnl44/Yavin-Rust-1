import assert from "node:assert/strict";
import { literally } from "./patterns.ts";
import test from "node:test";
import {
  jestAdapter,
  vitestAdapter,
  cargoAdapter,
  playwrightAdapter,
  pytestAdapter,
  selectAdapter,
  BUILTIN_ADAPTERS,
} from "./adapters.ts";

test("adapters detect their workspaces by marker file names", () => {
  assert.ok(vitestAdapter.detect(["vitest.config.ts"]));
  assert.ok(vitestAdapter.detect(["vite.config.js"]));
  assert.ok(!vitestAdapter.detect(["package.json", "tsconfig.json"]));
  assert.ok(jestAdapter.detect(["jest.config.js"]));
  assert.ok(jestAdapter.detect(["jest.config.json"]));
  assert.ok(!jestAdapter.detect(["vitest.config.ts"]));
  assert.ok(cargoAdapter.detect(["Cargo.toml", "src"]));
  assert.ok(!cargoAdapter.detect(["package.json"]));
  assert.ok(playwrightAdapter.detect(["playwright.config.ts"]));
  assert.ok(playwrightAdapter.detect(["playwright.config.js"]));
  assert.ok(!playwrightAdapter.detect(["vitest.config.ts"]));
  assert.ok(pytestAdapter.detect(["pytest.ini"]));
  assert.ok(pytestAdapter.detect(["conftest.py"]));
  assert.ok(pytestAdapter.detect(["pyproject.toml"]));
  assert.ok(!pytestAdapter.detect(["package.json"]));
});

test("pytest reconstructs the full node id for a case and sends a file for a file run", () => {
  assert.deepEqual(pytestAdapter.command({ kind: "all" }), { program: "pytest", args: [] });
  assert.deepEqual(pytestAdapter.command({ kind: "file", file: "tests/test_a.py" }), {
    program: "pytest",
    args: ["--file", "tests/test_a.py"],
  });
  // The tree stores the node-id tail as the full name; the adapter rebuilds the whole node id.
  assert.deepEqual(
    pytestAdapter.command({
      kind: "case",
      file: "tests/test_a.py",
      fullName: "TestClass::test_method[1-2]",
    }),
    { program: "pytest", args: ["--node", "tests/test_a.py::TestClass::test_method[1-2]"] },
  );
});

test("playwright builds a minimal selector encoding, splitting the project out of a case", () => {
  assert.deepEqual(playwrightAdapter.command({ kind: "all" }), { program: "playwright", args: [] });
  assert.deepEqual(playwrightAdapter.command({ kind: "file", file: "e2e/a.spec.ts" }), {
    program: "playwright",
    args: ["--file", "e2e/a.spec.ts"],
  });
  // A case whose full name carries a [project] suffix -> grep the title, filter the project.
  assert.deepEqual(
    playwrightAdapter.command({
      kind: "case",
      file: "e2e/a.spec.ts",
      fullName: "forms submits [chromium]",
    }),
    {
      program: "playwright",
      args: ["--file", "e2e/a.spec.ts", "-g", "forms submits", "--project", "chromium"],
      // A title with no regular-expression characters is its own pattern.
    },
  );
  // A case with no project suffix greps the whole name.
  assert.deepEqual(
    playwrightAdapter.command({ kind: "case", file: "e2e/a.spec.ts", fullName: "just a title" }),
    { program: "playwright", args: ["--file", "e2e/a.spec.ts", "-g", "just a title"] },
  );
});

test("cargo builds a minimal selector encoding (the native side rebuilds the real cargo argv)", () => {
  assert.deepEqual(cargoAdapter.command({ kind: "all" }), { program: "cargo", args: [] });
  assert.deepEqual(cargoAdapter.command({ kind: "file", file: "math" }), {
    program: "cargo",
    args: ["--filter", "math"],
  });
  assert.deepEqual(
    cargoAdapter.command({ kind: "case", file: "math", fullName: "math::tests::adds" }),
    { program: "cargo", args: ["--exact", "math::tests::adds"] },
  );
});

test("the cargo strategy the native side reports chooses the parser", () => {
  // The same two tests, as each toolchain reports them. Either strategy must produce the run's
  // real result; parsing one with the other parser silently finds no tests at all.
  const json = [
    `{"reason":"build-finished","success":true}`,
    `{ "type": "test", "name": "math::tests::adds", "event": "ok" }`,
    `{ "type": "test", "name": "math::tests::divides", "event": "failed", "stdout": "panicked at src/math.rs:42:9" }`,
  ].join("\n");
  const text = [
    "",
    "running 2 tests",
    "test math::tests::adds ... ok",
    "test math::tests::divides ... FAILED",
    "",
    "test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s",
  ].join("\n");

  for (const [strategy, output] of [
    ["nightlyJson", json],
    ["stableText", text],
  ] as const) {
    const report = cargoAdapter.parse(output, 10, strategy);
    assert.equal(report.summary.passed, 1, strategy);
    assert.equal(report.summary.failed, 1, strategy);
  }
  // No strategy at all is an older native side, which only ever built the JSON run.
  assert.equal(cargoAdapter.parse(json, 10).summary.total, 2);

  // A strategy this build has no parser for says so, rather than reporting an empty suite.
  const unknown = cargoAdapter.parse(text, 10, "somethingNewer");
  assert.equal(unknown.summary.total, 0);
  assert.equal(unknown.compiled, false, "no results, and plainly not a passing run");
  assert.match(unknown.diagnostics?.[0]?.message ?? "", /somethingNewer/);
});

test("selectAdapter returns the first matching adapter, or null", () => {
  assert.equal(selectAdapter(["jest.config.js"])?.id, "jest");
  assert.equal(selectAdapter(["vitest.config.ts"])?.id, "vitest");
  // Jest is listed first, so it wins when both are present.
  assert.equal(selectAdapter(["jest.config.js", "vitest.config.ts"])?.id, "jest");
  assert.equal(selectAdapter(["package.json"]), null);
});

test("vitest command builds safe argv for all / file / case", () => {
  assert.deepEqual(vitestAdapter.command({ kind: "all" }), {
    program: "vitest",
    args: ["run", "--reporter=json"],
  });
  assert.deepEqual(vitestAdapter.command({ kind: "file", file: "/w/a.test.ts" }).args, [
    "run",
    "--reporter=json",
    "/w/a.test.ts",
  ]);
  assert.deepEqual(
    vitestAdapter.command({ kind: "case", file: "/w/a.test.ts", fullName: "math adds" }).args,
    ["run", "--reporter=json", "-t", "^math adds$", "/w/a.test.ts"],
  );
});

test("jest command builds safe argv", () => {
  assert.deepEqual(jestAdapter.command({ kind: "all" }).args, ["--json", "--silent"]);
  assert.deepEqual(
    jestAdapter.command({ kind: "case", file: "/w/a.test.ts", fullName: "x" }).args,
    ["--json", "--silent", "-t", "^x$", "/w/a.test.ts"],
  );
});

test("a test's name is sent as the pattern that matches exactly that test", () => {
  // These runners read their name selector as a regular expression, and a name is prose: the
  // pattern that goes out has to mean the name, not whatever the name says as a pattern.
  const name = "adds (1+1) · costs $1";
  for (const adapter of [vitestAdapter, jestAdapter]) {
    const { args } = adapter.command({ kind: "case", file: "/w/a.test.ts", fullName: name });
    const pattern = args[args.indexOf("-t") + 1]!;
    assert.match(name, new RegExp(pattern), `${adapter.id}: the name matches its own pattern`);
    assert.doesNotMatch("adds 111 · costs x1", new RegExp(pattern));
    assert.doesNotMatch(`${name} slowly`, new RegExp(pattern), "and nothing longer");
  }
  const { args } = playwrightAdapter.command({
    kind: "case",
    file: "e2e/a.spec.ts",
    fullName: "forms submit (twice)",
  });
  const grep = args[args.indexOf("-g") + 1]!;
  // Playwright matches its grep against the whole title path, so the pattern is unanchored --
  // but still the title as text.
  assert.match("e2e/a.spec.ts > forms submit (twice)", new RegExp(grep));
  assert.doesNotMatch("forms submit twice", new RegExp(grep));
});

test("SECURITY: a test name with shell metacharacters stays a single argument", () => {
  const evil = 'evil"; rm -rf / #`$(whoami)';
  for (const adapter of BUILTIN_ADAPTERS) {
    const { program, args } = adapter.command({
      kind: "case",
      file: "/w/a.test.ts",
      fullName: evil,
    });
    // The dangerous name is carried inside exactly ONE argv element (never split, never built
    // into a command line). Some adapters compose it into a node id ("file::name"), so it is
    // *contained* in one element rather than equal to it — still a single argument either way.
    const holders = args.filter((a) => a.includes(evil) || a.includes(literally(evil)));
    assert.equal(holders.length, 1, `${adapter.id}: the name is in exactly one argument`);
    // No *other* argument is a joined shell string.
    assert.ok(
      !args.some(
        (a) =>
          !a.includes(evil) &&
          !a.includes(literally(evil)) &&
          (a.includes(";") || a.includes("&&") || a.includes("|")),
      ),
      `${adapter.id}: no other argument is a shell string`,
    );
    assert.ok(!program.includes(" "), `${adapter.id}: program is a bare executable name`);
  }
});

test("adapters parse the shared jest/vitest JSON", () => {
  const report = vitestAdapter.parse(
    JSON.stringify({
      testResults: [
        {
          name: "/w/a.test.ts",
          assertionResults: [{ title: "ok", fullName: "ok", status: "passed", ancestorTitles: [] }],
        },
      ],
    }),
  );
  assert.equal(report.summary.passed, 1);
});
