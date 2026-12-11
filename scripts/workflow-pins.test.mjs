// Every third-party action the workflows use is pinned to a full commit SHA with the version it
// stands for written beside it. #142 did that by hand to 21 `uses:` lines; there are 25 now, which
// is the reason this is a test and not a note in a document: the next one is added by somebody who
// has not read #142.
//
// A tag is not a pin. `actions/checkout@v4` follows whatever that tag points at today, so the code
// in the job that holds the signing key can change without a commit here. A SHA with no version
// comment is pinned but unreviewable -- nobody can tell `11d5960` from a downgrade -- so the
// comment is required rather than encouraged.

import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";

const WORKFLOWS = join(import.meta.dirname, "..", ".github", "workflows");

/** `owner/repo@<40 lowercase hex>` followed by `# v<version>`, with an optional subpath. */
const PINNED = /^[\w.-]+\/[\w.-]+(?:\/[\w.-]+)*@[0-9a-f]{40}$/;

/**
 * What is wrong with one `uses:` value, or `null` if nothing is. `comment` is the text after the
 * value on the same line, `#` and all.
 *
 * Exported, and the negative cases below go through this same function rather than a copy of the
 * rule: a test that checks its own restatement of a rule passes whatever the real one does.
 */
export function faultOf(value, comment) {
  if (value.startsWith("./")) return null; // This repository's own action or reusable workflow.
  if (value.startsWith("docker://")) return "a docker reference is not reviewable here";
  const at = value.lastIndexOf("@");
  if (at === -1) return "names no version at all";
  const ref = value.slice(at + 1);
  if (!PINNED.test(value)) {
    if (/^[0-9a-f]+$/i.test(ref))
      return `is pinned to ${ref.length} hex characters, not a full 40-character commit SHA`;
    return `is pinned to \`${ref}\`, which is a tag or branch and not a commit SHA`;
  }
  if (!/#\s*v\d+(\.\d+)*/.test(comment))
    return "has no `# v<version>` comment saying which release the SHA is";
  return null;
}

/** Every `uses:` in the workflows, with the file and line it came from. */
export function usesIn(files) {
  const found = [];
  for (const [name, text] of files) {
    text.split(/\r?\n/).forEach((line, index) => {
      // `uses:` as a key, whether or not the list dash is on the same line. A `uses` inside a
      // quoted string or a run block would not match, because the key must start the content.
      const match = /^\s*(?:-\s+)?uses:\s*(\S+)(.*)$/.exec(line);
      if (match) found.push({ file: name, line: index + 1, value: match[1], comment: match[2] });
    });
  }
  return found;
}

function workflows() {
  return readdirSync(WORKFLOWS)
    .filter((name) => name.endsWith(".yml") || name.endsWith(".yaml"))
    .map((name) => [name, readFileSync(join(WORKFLOWS, name), "utf8")]);
}

test("every action a workflow uses is pinned to a full SHA with its version beside it", () => {
  const uses = usesIn(workflows());
  // If the walk finds nothing, every assertion below passes without having read anything. The
  // count is the guard against that, not a fact worth asserting for its own sake.
  assert.ok(uses.length >= 20, `only ${uses.length} \`uses:\` lines were found; the walk is wrong`);

  const faults = uses
    .map((use) => ({ ...use, fault: faultOf(use.value, use.comment) }))
    .filter((use) => use.fault)
    .map((use) => `${use.file}:${use.line} \`${use.value}\` ${use.fault}`);

  assert.deepEqual(faults, [], `\n${faults.join("\n")}\n`);
});

test("Dependabot watches the actions, so a pin is moved by a reviewable pull request", () => {
  // Without this the pins are correct and frozen: a fix upstream reaches Yavin only when somebody
  // remembers to look. #148, #149 and #150 are what this configuration produces.
  const config = readFileSync(join(WORKFLOWS, "..", "dependabot.yml"), "utf8");
  assert.match(
    config,
    /package-ecosystem:\s*["']?github-actions["']?/,
    "`.github/dependabot.yml` does not declare the `github-actions` ecosystem",
  );
});

test("the rule refuses a tag, a short SHA and a bare SHA, and accepts what the repository writes", () => {
  const sha = "11d5960a326750d5838078e36cf38b85af677262";
  const cases = [
    { name: "a tag", value: `actions/checkout@v4`, comment: "", refused: /tag or branch/ },
    { name: "a branch", value: `actions/checkout@main`, comment: "", refused: /tag or branch/ },
    {
      name: "a short SHA",
      value: `actions/checkout@11d5960`,
      comment: " # v4.4.0",
      refused: /7 hex characters/,
    },
    {
      name: "a SHA with no version comment",
      value: `actions/checkout@${sha}`,
      comment: "",
      refused: /no `# v<version>` comment/,
    },
    {
      name: "a SHA whose comment is not a version",
      value: `actions/checkout@${sha}`,
      comment: " # pinned",
      refused: /no `# v<version>` comment/,
    },
    { name: "no version at all", value: `actions/checkout`, comment: "", refused: /no version/ },
    { name: "a docker reference", value: `docker://alpine:3`, comment: "", refused: /docker/ },
  ];

  for (const one of cases) {
    const fault = faultOf(one.value, one.comment);
    assert.ok(fault, `${one.name} was accepted`);
    assert.match(fault, one.refused, `${one.name} was refused for the wrong reason`);
  }

  // The accepted forms, including the one shape nothing in the repository uses yet: a subpath.
  assert.equal(faultOf(`actions/checkout@${sha}`, " # v4.4.0"), null);
  assert.equal(faultOf(`actions/cache/restore@${sha}`, " # v4"), null);
  assert.equal(faultOf("./.github/actions/setup", ""), null);
});

test("the walk reads a `uses:` with or without its list dash, and ignores one inside a command", () => {
  const found = usesIn([
    [
      "sample.yml",
      [
        "jobs:",
        "  one:",
        "    steps:",
        "      - uses: actions/checkout@abc # v1",
        "      - name: step",
        "        uses: actions/setup-node@def # v2",
        "      - run: echo uses: actions/not-a-step@ghi",
      ].join("\n"),
    ],
  ]);
  assert.deepEqual(
    found.map((use) => `${use.line}:${use.value}`),
    ["4:actions/checkout@abc", "6:actions/setup-node@def"],
  );
});
