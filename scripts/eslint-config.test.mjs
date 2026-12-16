// The lint configuration, checked by running it (REL-3).
//
// A lint config is the kind of thing that stops working without anybody noticing: a glob that no
// longer matches `src/`, a rule quietly turned off to clear a build, a `reportUnusedDisableDirectives`
// dropped in a merge. In every one of those cases `npm run lint` keeps exiting 0 and keeps saying
// nothing, which is indistinguishable from a clean tree.
//
// So these tests feed ESLint actual source and assert on what it says, rather than reading the
// config file for the strings it ought to contain. The config's own text would pass a grep while
// reporting nothing at all.

import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { ESLint } from "eslint";

/** The messages ESLint produces for `code`, as if it were the file at `filePath`. */
async function lint(code, filePath) {
  const eslint = new ESLint({ cwd: process.cwd() });
  const [result] = await eslint.lintText(code, { filePath });
  return result.messages;
}

/** A path inside `src/`, so the config's `files` globs apply to it. */
const INSIDE = "src/components/a-fixture.tsx";

test("a hook called in a loop is an error, not a warning", async () => {
  // The rule that catches bugs rather than style, and the one that found the real defect this
  // change fixes: `useContributedLanguage` was a plain function over a module-level set, called
  // in a `for` loop, whose `use` prefix told every reader it was a hook. It is now
  // `markContributedLanguage`.
  const messages = await lint(
    `import { useEffect } from "react";
     export function Thing({ ids }: { ids: string[] }) {
       for (const id of ids) useEffect(() => void id, [id]);
       return null;
     }`,
    INSIDE,
  );
  const hooks = messages.filter((m) => m.ruleId === "react-hooks/rules-of-hooks");
  assert.ok(hooks.length > 0, `rules-of-hooks said nothing: ${JSON.stringify(messages)}`);
  // Severity 2 is an error. A warning here would not fail a build, and this rule's findings are
  // not advisory -- a hook whose call order changes between renders corrupts state in ways that
  // surface as an unrelated fault somewhere else.
  assert.equal(hooks[0].severity, 2, "rules-of-hooks must fail the build, not merely mention it");
});

test("a mismatched dependency list is reported, as a warning", async () => {
  const messages = await lint(
    `import { useEffect } from "react";
     export function Thing({ id }: { id: string }) {
       useEffect(() => void id, []);
       return null;
     }`,
    INSIDE,
  );
  const deps = messages.filter((m) => m.ruleId === "react-hooks/exhaustive-deps");
  assert.equal(deps.length, 1, `exhaustive-deps said nothing: ${JSON.stringify(messages)}`);
  // Deliberately severity 1. Adding a dependency can put a component into a render loop, so the
  // 24 findings in the tree need a reading of each effect rather than a bulk edit; `--max-warnings`
  // is what stops the number growing meanwhile.
  assert.equal(deps[0].severity, 1, "a warning, so the count can be worked down without a red CI");
});

test("an eslint-disable that suppresses nothing is itself an error", async () => {
  // This is the finding: nine `eslint-disable-next-line` comments in a tree with no linter. Two
  // of them suppressed rules that no longer fired even once ESLint was configured. Without this,
  // the next orphan sits in the file for a year looking like it means something.
  const messages = await lint(
    `export function plain(): number {
       // eslint-disable-next-line react-hooks/exhaustive-deps
       return 1;
     }`,
    INSIDE,
  );
  const unused = messages.filter((m) => !m.ruleId && /unused eslint-disable/i.test(m.message));
  assert.equal(unused.length, 1, `no unused-directive report: ${JSON.stringify(messages)}`);
  assert.equal(unused[0].severity, 2, "an orphan directive fails the build");
});

test("control-character classes are left alone, because every one of them is deliberate", async () => {
  // Measured before deciding: all 14 findings were a tab-name validator excluding
  // `\u0000-\u001f`, an ANSI escape stripper, or a path validator doing the same. The rule is for
  // a control character that reached a pattern by accident; none of these did.
  const messages = await lint(
    `export const ANSI = /\\u001b\\[[0-9;?]*[ -/]*[@-~]/g;
     export const NAME = /^[^\\u0000-\\u001f\\u007f]{1,120}$/;`,
    "src/services/a-fixture.ts",
  );
  assert.deepEqual(
    messages.filter((m) => m.ruleId === "no-control-regex"),
    [],
    "no-control-regex is not configured; if it is switched on, 14 suppressions arrive with it",
  );
});

test("the Rust crate's JavaScript is not linted here", async () => {
  // `src-tauri/` holds the extension host's bundled JavaScript, which has its own check
  // (`scripts/check-host-js.mjs`) with different rules. Linting it with the window's config would
  // report findings nobody can act on from here.
  const eslint = new ESLint({ cwd: process.cwd() });
  assert.equal(
    await eslint.isPathIgnored("src-tauri/crates/ide-plugin-host/src/vscode.js"),
    true,
    "the host's JavaScript is checked by check-host-js.mjs, not by this config",
  );
  assert.equal(await eslint.isPathIgnored("src/App.tsx"), false, "the window itself is linted");
});

// REL-3: `console` in the window. The audit called 32 non-test calls "untriaged"; the triage's
// answer was that there was nothing to clean up -- every `console.log` under `src/` is in a test
// file, and non-test source uses only `warn`, `error` and `debug`. So the rule is a ratchet, and
// what has to hold is the shape of it rather than a count.
test("a stray console.log in the window is an error", async () => {
  const messages = await lint(`export const go = () => console.log("left in by mistake");`, INSIDE);
  const logs = messages.filter((m) => m.ruleId === "no-console");
  assert.equal(logs.length, 1, `no-console said nothing: ${JSON.stringify(messages)}`);
  assert.equal(logs[0].severity, 2, "a debugging print does not ship");
});

test("a deliberate diagnostic is not", async () => {
  // `warn`, `error` and `debug` are how the window reports; banning them would mean 26 findings
  // and no way to say anything at all. The distinction is the triage, not an oversight.
  for (const method of ["warn", "error", "debug"]) {
    const messages = await lint(
      `export const go = (why: string) => console.${method}("something went wrong:", why);`,
      INSIDE,
    );
    assert.deepEqual(
      messages.filter((m) => m.ruleId === "no-console"),
      [],
      `console.${method} is a diagnostic the window is allowed to make`,
    );
  }
});

test("a script and a test may print, because printing is what they are for", async () => {
  // `scripts/` holds the release gates, the registry builder and the mutation runners: 80 of the
  // 111 findings in the tree. This exemption is last in the config on purpose -- flat config is
  // ordered, and put first it is overridden and all 80 come back.
  for (const where of ["scripts/a-fixture.mjs", "src/services/a-fixture.test.ts"]) {
    const messages = await lint(`console.log("the output of this tool");`, where);
    assert.deepEqual(
      messages.filter((m) => m.ruleId === "no-console"),
      [],
      `${where} may print`,
    );
  }
});

test("the ratchet is wired up, in the script and in CI", () => {
  // The config can be perfect and still report into a void if nothing runs it. `--max-warnings`
  // is what makes the warning count a number that can fall and cannot rise.
  const pkg = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
  assert.match(
    pkg.scripts.lint ?? "",
    /--max-warnings \d+/,
    "npm run lint pins the warning count, or the 24 can quietly become 40",
  );
  const ci = readFileSync(new URL("../.github/workflows/ci.yml", import.meta.url), "utf8");
  assert.match(ci, /^ {6}- run: npm run lint$/m, "the typescript job runs the linter");
});
