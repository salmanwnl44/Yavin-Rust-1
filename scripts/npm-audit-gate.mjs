#!/usr/bin/env node
// REL-9.2: gate the npm advisories that reach a shipped build.
//
// `npm audit --omit=dev --audit-level=high` would be the whole of this file, except for one
// thing: npm audit has no way to accept a named advisory. It is all or nothing by severity, so
// the moment one advisory cannot be fixed today the only lever is to lower the floor -- which
// silently stops gating every other advisory at that level too. `cargo-deny` has
// `[advisories] ignore` for exactly this reason; this script is npm's missing equivalent.
//
// Two rules make an exception honest:
//
//  1. It names the advisory. Lowering a severity floor hides advisories nobody has looked at.
//  2. It expires. An exception past its review date fails the gate as loudly as a new advisory,
//     so the list cannot quietly become permanent by neglect. A review date is not a deadline
//     for a fix; it is a promise to look again.
//
// Usage: node scripts/npm-audit-gate.mjs [--level=high] [--audit-json=<path>]

import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

/** Severity floor: at or above this fails unless the advisory is accepted below. */
const DEFAULT_LEVEL = "high";

const ORDER = ["info", "low", "moderate", "high", "critical"];

/**
 * Advisories that are known, looked at, and not fixable in this repository today.
 *
 * `until` is an ISO date: after it, the advisory fails the gate again whatever is written here.
 * Keep `why` to what is true and checkable -- it is read by whoever the gate stops next, who
 * needs to decide in a minute whether the exception still holds.
 */
export const ACCEPTED = [
  {
    advisory: "GHSA-hrxw-jjj6-2g2j",
    package: "dompurify",
    until: "2027-03-31",
    why:
      "Not reachable in Yavin's own sanitizing, and not fixed by the upgrade npm proposes. " +
      "Every dompurify advisory in this family needs an option Yavin never sets: IN_PLACE " +
      "(GHSA-p98j, GHSA-6688, GHSA-mrv2), SAFE_FOR_TEMPLATES (GHSA-cg2g, GHSA-qm7q, this one), " +
      "PARSER_MEDIA_TYPE=application/xhtml+xml (GHSA-c6gr), or a removing afterSanitize hook. " +
      "Yavin's two call sites -- ExtensionMarkdown.tsx:98 and MarkdownPreview.tsx:57 -- pass " +
      "only FORBID_TAGS, FORBID_ATTR, ALLOW_DATA_ATTR, ALLOW_ARIA_ATTR and " +
      "RETURN_DOM_FRAGMENT, and the tree registers no hook (grep for addHook). What is NOT " +
      "checked here is monaco-editor's own sanitizing, which Yavin does not control. " +
      "`npm audit fix --force` says it fixes this by installing monaco-editor 0.58.0: it does " +
      "not. 0.58.0 pins dompurify at exactly 3.4.17, inside the same <=3.4.18 vulnerable range " +
      "(npm view monaco-editor@0.58.0 dependencies). So that route is a semver-major upgrade " +
      "that changes nothing here, and the only real fix for monaco's copy is an `overrides` " +
      "entry forcing it off the version it pinned -- a dependency decision, not a CI one. " +
      "Dependabot proposes the direct half (dompurify 3.5.1) in the npm group.",
  },
];

/** `npm audit --omit=dev --json`, or a file for the tests. */
export function auditReport({ json } = {}) {
  if (json) return JSON.parse(readFileSync(json, "utf8"));
  // `npm audit` exits non-zero when it finds anything, which is not an error here: this script
  // decides what counts. Only a report it cannot parse is a failure.
  let stdout;
  try {
    // Windows needs both halves of this. npm is a batch shim there, so the name is `npm.cmd`
    // (a plain "npm" is ENOENT), and since the CVE-2024-27980 fix Node refuses to `execFileSync`
    // a `.cmd` at all without `shell: true` (EINVAL). Both were measured, in that order.
    //
    // `shell: true` means cmd.exe parses these arguments. That is safe here and only here:
    // all three are fixed literals in this file, with no spaces or metacharacters, and nothing
    // from the report, the environment or a caller reaches them. Do not add an interpolated
    // argument to this call without replacing the shell.
    const windows = process.platform === "win32";
    stdout = execFileSync(windows ? "npm.cmd" : "npm", ["audit", "--omit=dev", "--json"], {
      encoding: "utf8",
      maxBuffer: 32 * 1024 * 1024,
      shell: windows,
    });
  } catch (error) {
    stdout = error.stdout;
    if (!stdout) throw new Error(`npm audit produced no report: ${error.message}`);
  }
  return JSON.parse(stdout);
}

/** Every advisory in the report, flattened out of npm's per-package `via` lists. */
export function advisories(report) {
  const found = new Map();
  for (const entry of Object.values(report.vulnerabilities ?? {})) {
    for (const via of entry.via ?? []) {
      // A string `via` is a package name -- the same advisory reached through a dependency, and
      // already listed in full against the package it belongs to.
      if (typeof via !== "object") continue;
      const id = String(via.url ?? "")
        .split("/")
        .pop();
      if (!id) continue;
      found.set(id, {
        advisory: id,
        package: via.name,
        severity: via.severity,
        title: via.title,
        range: via.range,
        url: via.url,
      });
    }
  }
  return [...found.values()];
}

/**
 * What the gate makes of a report: the advisories that fail it, and the exceptions that are
 * themselves a problem.
 *
 * An accepted advisory that no longer appears is reported too. A list that outlives what it
 * describes is how a gate ends up accepting something nobody has read in a year.
 */
export function assess(report, { level = DEFAULT_LEVEL, today = new Date() } = {}) {
  const floor = ORDER.indexOf(level);
  if (floor < 0) throw new Error(`unknown severity level: ${level}`);
  const accepted = new Map(ACCEPTED.map((a) => [a.advisory, a]));
  const found = advisories(report);
  const at = today.toISOString().slice(0, 10);

  const failures = [];
  const expired = [];
  for (const a of found) {
    if (ORDER.indexOf(a.severity) < floor) continue;
    const exception = accepted.get(a.advisory);
    if (!exception) {
      failures.push(a);
    } else if (exception.until < at) {
      expired.push({ ...a, until: exception.until });
    }
  }

  const seen = new Set(found.map((a) => a.advisory));
  const stale = ACCEPTED.filter((a) => !seen.has(a.advisory));
  return { found, failures, expired, stale, level, at };
}

/** The gate's report, as lines. Returns `[]` when everything is in order. */
export function problems(assessment) {
  const lines = [];
  for (const a of assessment.failures) {
    lines.push(
      `${a.advisory} (${a.severity}) in ${a.package} ${a.range}: ${a.title}\n` +
        `  ${a.url}\n` +
        `  Fix it, or accept it in ACCEPTED in scripts/npm-audit-gate.mjs with a review date ` +
        `and a reason.`,
    );
  }
  for (const a of assessment.expired) {
    lines.push(
      `${a.advisory} (${a.severity}) in ${a.package}: the exception was to be reviewed by ` +
        `${a.until}, and today is ${assessment.at}. Look again: fix it, or move the date with a ` +
        `reason that is still true.`,
    );
  }
  for (const a of assessment.stale) {
    lines.push(
      `${a.advisory} is accepted in ACCEPTED but no longer reported for ${a.package}. ` +
        `Remove the entry -- an exception for an advisory that is gone hides nothing and ` +
        `misleads whoever reads the list next.`,
    );
  }
  return lines;
}

function main(argv) {
  const level = argv.find((a) => a.startsWith("--level="))?.slice(8) ?? DEFAULT_LEVEL;
  const json = argv.find((a) => a.startsWith("--audit-json="))?.slice(13);
  const assessment = assess(auditReport({ json }), { level });
  const found = assessment.found.length;
  const gated = assessment.found.filter(
    (a) => ORDER.indexOf(a.severity) >= ORDER.indexOf(level),
  ).length;
  console.log(
    `npm audit --omit=dev: ${found} advisor${found === 1 ? "y" : "ies"} in what ships, ` +
      `${gated} at ${level} or above, ${ACCEPTED.length} accepted.`,
  );
  const lines = problems(assessment);
  if (lines.length === 0) {
    console.log("No advisory blocks a release.");
    return 0;
  }
  console.error(`\n${lines.length} problem${lines.length === 1 ? "" : "s"}:\n`);
  for (const line of lines) console.error(`  ${line}\n`);
  return 1;
}

// `pathToFileURL` rather than string-building: a Windows path is `D:\\...`, and the URL for
// it is `file:///D:/...` -- three slashes and forward separators, which no concatenation here
// would have produced. The script ran as a silent no-op until this was right.
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  process.exit(main(process.argv.slice(2)));
}
