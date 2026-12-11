// Nothing in the suite is skipped silently (REL-5.3).
//
//   node scripts/check-skips.mjs
//
// `npm test` ends with a count -- "skipped 1", "todo 1" -- and a count is easy to read past. A
// test that stopped running because a tool was missing from the machine then looks exactly like
// a test that passed, which is how `debugpy: a real session from initialize to terminated` came
// to prove nothing in CI for as long as it did.
//
// So every skip and every todo has to be named here, with the reason it is acceptable. One that
// is not named fails this check. The suite runs through the TAP reporter, which prints the
// directive and its reason; the spec reporter `npm test` uses does not.
//
// An entry that matches nothing fails too, the way an unfulfilled `#[expect]` does in Rust: when
// a skip is fixed, its exemption has to go, or the next skip to arrive under the same reason
// would inherit a pass.
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const app = fileURLToPath(new URL("..", import.meta.url));

/**
 * The skips and todos this suite is allowed to report, by exact reason. Deliberately short: a
 * reason belongs here only when the run genuinely cannot decide the test, never to quiet one.
 */
const ALLOWED = [
  {
    // REL-5.2 left this one: ruff's default output has never been captured, and the matcher
    // cannot be written against a guess. The capture needs a pinned ruff, which the typescript
    // job now installs, so the next run of it can record the real output.
    reason: "",
    directive: "TODO",
    test: "A7 ruff's default output",
  },
];

const { scripts } = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
// The same files and flags as `npm test`, with the reporter swapped: the check must cover the
// suite that actually runs, not a list of its own that could drift.
const argv = scripts.test.replace(/^node\s+/, "").split(/\s+/);
const result = spawnSync(process.execPath, ["--test-reporter=tap", ...argv], {
  cwd: app,
  encoding: "utf8",
  maxBuffer: 1 << 28,
  // No shell: node is an executable, and `process.execPath` holds spaces on Windows
  // ("C:\Program Files\nodejs"), which a shell would split.
});
const output = `${result.stdout}${result.stderr}`;

// `ok 12 - the test's name # SKIP the reason`, and the same with TODO. A nested test is indented.
const reported = [];
for (const line of output.split("\n")) {
  const match = /^\s*(?:not )?ok\s+\d+\s+-\s+(.*?)\s+#\s+(SKIP|TODO)(?:\s+(.*))?\s*$/.exec(line);
  if (match)
    reported.push({ test: match[1], directive: match[2], reason: (match[3] ?? "").trim() });
}

if (!/^# fail \d+$/m.test(output) && !reported.length && !/^# pass \d+$/m.test(output)) {
  console.error("the suite produced no TAP summary; its output follows:");
  console.error(output);
  process.exit(1);
}

let failed = false;
const used = new Set();
for (const entry of reported) {
  const allowed = ALLOWED.findIndex(
    (a) =>
      a.directive === entry.directive && a.reason === entry.reason && entry.test.startsWith(a.test),
  );
  if (allowed === -1) {
    console.error(
      `${entry.directive}: ${entry.test}\n  reason: ${entry.reason || "(none given)"}\n` +
        "  Not in the list in scripts/check-skips.mjs. Either make the test run here, or add it\n" +
        "  there with the reason this run cannot decide it.",
    );
    failed = true;
    continue;
  }
  used.add(allowed);
}

for (const [index, entry] of ALLOWED.entries()) {
  if (used.has(index)) continue;
  console.error(
    `${entry.directive} "${entry.test}" is allowed in scripts/check-skips.mjs but nothing ` +
      "reported it.\n  If it runs now, remove the entry: an exemption left behind would cover " +
      "the next skip to arrive under it.",
  );
  failed = true;
}

// The suite's own result still matters: this check runs the tests, so a failure here is a
// failure, not just an unexplained skip.
if (result.status !== 0) {
  // Whole output, not a tail: this is the step that runs the suite in CI, so its failures have
  // to be as readable here as `npm test`'s are.
  console.error(`the suite exited ${result.status}; its output follows:`);
  console.error(output);
  process.exit(1);
}

if (failed) process.exit(1);
console.log(`no unexplained skips: ${reported.length} reported, all named.`);
