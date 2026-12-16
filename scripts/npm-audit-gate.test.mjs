// REL-9.2: the npm advisory gate.
//
// Every test here feeds `assess` a report rather than running `npm audit`, because the point of
// a gate is what it decides, and a test that depended on the registry would answer a different
// question each week -- and a different one again on the day the advisory it relies on is fixed.
// One test does run the real thing, and only checks that the report parses.

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import test from "node:test";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { ACCEPTED, advisories, assess, problems } from "./npm-audit-gate.mjs";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

/**
 * A report in npm's shape: one package, one advisory per `via` entry.
 *
 * Every accepted advisory is included by default, because `assess` reports an exception whose
 * advisory has vanished -- so a report that left them out would trip that check in every test
 * about something else. `reportWithout` is for the tests that are about exactly that.
 */
const reportOf = (...found) =>
  reportWithout(...found, ...ACCEPTED.map((a) => ({ ...a, severity: "high" })));

/** A report with only what is passed, accepted advisories included only if named. */
const reportWithout = (...found) => ({
  vulnerabilities: Object.fromEntries(
    found.map((a) => [
      a.package ?? "somepkg",
      {
        severity: a.severity,
        via: [
          {
            url: `https://github.com/advisories/${a.advisory}`,
            name: a.package ?? "somepkg",
            severity: a.severity,
            title: a.title ?? "a title",
            range: a.range ?? "<1.0.0",
          },
        ],
      },
    ]),
  ),
});

const day = (iso) => new Date(`${iso}T12:00:00Z`);

test("an advisory at the floor that nobody accepted fails the gate", () => {
  const r = assess(reportOf({ advisory: "GHSA-aaaa-aaaa-aaaa", severity: "high" }), {
    today: day("2026-01-01"),
  });
  assert.equal(r.failures.length, 1);
  assert.equal(r.failures[0].advisory, "GHSA-aaaa-aaaa-aaaa");
  const text = problems(r).join("\n");
  assert.match(text, /GHSA-aaaa-aaaa-aaaa/);
  // The message has to say what to do, not only that something is wrong: the person it stops is
  // usually not the person who can fix the dependency.
  assert.match(text, /accept it in ACCEPTED/);
});

test("an advisory below the floor does not fail the gate", () => {
  // `--omit=dev` keeps dev-only advisories out; the floor keeps low-severity ones from blocking
  // a release. Both are deliberate, and this pins the second.
  const r = assess(reportOf({ advisory: "GHSA-bbbb-bbbb-bbbb", severity: "moderate" }), {
    today: day("2026-01-01"),
  });
  assert.deepEqual(problems(r), []);
});

test("critical is above high, so a critical advisory is gated by a high floor", () => {
  // Severity is ordered, not matched: a gate that compared strings would let critical through.
  const r = assess(reportOf({ advisory: "GHSA-cccc-cccc-cccc", severity: "critical" }), {
    level: "high",
    today: day("2026-01-01"),
  });
  assert.equal(r.failures.length, 1);
});

test("an accepted advisory passes while its review date is in the future", () => {
  const report = reportOf({
    advisory: ACCEPTED[0].advisory,
    package: ACCEPTED[0].package,
    severity: "high",
  });
  const r = assess(report, { today: day("2026-01-01") });
  assert.deepEqual(r.failures, []);
  assert.deepEqual(r.expired, []);
  assert.deepEqual(problems(r), []);
});

test("an accepted advisory fails again the day after its review date", () => {
  const entry = ACCEPTED[0];
  const report = reportOf({ advisory: entry.advisory, package: entry.package, severity: "high" });
  // The whole value of the list is that it expires. An exception nobody has to look at again is
  // indistinguishable from lowering the severity floor and forgetting.
  const r = assess(report, { today: day("2099-01-01") });
  assert.equal(r.expired.length, 1);
  const text = problems(r).join("\n");
  assert.match(text, /to be reviewed by/);
  assert.match(text, new RegExp(entry.until));
  assert.match(text, /2099-01-01/);
});

test("the review date is compared, not merely present", () => {
  const entry = ACCEPTED[0];
  const report = reportOf({ advisory: entry.advisory, package: entry.package, severity: "high" });
  const onTheDay = assess(report, { today: day(entry.until) });
  assert.deepEqual(onTheDay.expired, [], "the review date itself is still inside the exception");
  // Added as milliseconds, not by incrementing the day field: 2027-03-31 + 1 that way is
  // "2027-03-32", which `Date` answers as an invalid date and `toISOString` throws on. The first
  // version of this test did that and the throw is what caught it.
  const nextDay = new Date(day(entry.until).getTime() + 24 * 60 * 60 * 1000);
  assert.match(nextDay.toISOString(), /^\d{4}-\d{2}-\d{2}T/, "the arithmetic produced a real date");
  const after = assess(report, { today: nextDay });
  assert.equal(after.expired.length, 1, "the day after is not");
});

test("an exception for an advisory that is no longer reported is itself reported", () => {
  // Otherwise the list grows a tail of entries describing nothing, and the next reader cannot
  // tell which lines still mean something.
  const r = assess(reportWithout(), { today: day("2026-01-01") });
  assert.equal(r.stale.length, ACCEPTED.length);
  assert.match(problems(r).join("\n"), /no longer reported/);
});

test("the same advisory reached through two packages is one advisory", () => {
  // npm lists a transitive advisory against every package on the path, with the dependency named
  // as a bare string in `via`. Counting those as separate findings would report one problem
  // several times and make the exception list look incomplete.
  const report = {
    vulnerabilities: {
      leaf: {
        severity: "high",
        via: [
          {
            url: "https://github.com/advisories/GHSA-dddd-dddd-dddd",
            name: "leaf",
            severity: "high",
            title: "one problem",
            range: "<2",
          },
        ],
      },
      parent: { severity: "high", via: ["leaf"] },
    },
  };
  assert.equal(advisories(report).length, 1);
  const r = assess(report, { today: day("2026-01-01") });
  assert.equal(r.failures.length, 1);
});

test("a report with nothing in it is not a problem", () => {
  const r = assess({ vulnerabilities: {} }, { today: day("2026-01-01") });
  assert.deepEqual(r.failures, []);
  assert.deepEqual(r.expired, []);
  // A missing `vulnerabilities` key is not a crash either: npm omits it on a clean tree.
  assert.deepEqual(assess({}, { today: day("2026-01-01") }).failures, []);
});

test("an unknown severity level is refused rather than treated as zero", () => {
  // `ORDER.indexOf` answers -1 for a typo, and a floor of -1 gates nothing at all. A gate that
  // silently stops gating because of a typo in a workflow file is the worst way for this to fail.
  assert.throws(() => assess(reportWithout(), { level: "severe" }), /unknown severity level/);
});

test("every accepted advisory names a reason and a reviewable date", () => {
  for (const entry of ACCEPTED) {
    assert.match(entry.advisory, /^GHSA-/, "an advisory is identified by its GHSA id");
    assert.ok(entry.package, `${entry.advisory} names the package it is against`);
    assert.match(entry.until, /^\d{4}-\d{2}-\d{2}$/, `${entry.advisory} has an ISO review date`);
    assert.ok(
      entry.why && entry.why.length > 80,
      `${entry.advisory} explains itself in more than a phrase -- the reason is read by whoever ` +
        `the gate stops next, who has to judge in a minute whether it still holds`,
    );
  }
});

test("the gate runs against this repository and its report parses", () => {
  // The one test that touches the network. It deliberately does not assert how many advisories
  // there are: that number changes without anything in this repository changing, and a test that
  // pinned it would fail on the day somebody else published a fix.
  const out = execFileSync(process.execPath, ["scripts/npm-audit-gate.mjs"], {
    cwd: ROOT,
    encoding: "utf8",
  });
  assert.match(out, /advisor(y|ies) in what ships/);
  assert.match(out, /No advisory blocks a release/);
});
