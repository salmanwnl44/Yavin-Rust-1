// Each rule in `check-docs.mjs` with a case that passes and a case that fails, so the check cannot
// quietly stop checking -- and the repository itself, so a document that drifts fails `npm test`
// rather than waiting for somebody to run the script by hand.

import { test } from "node:test";
import assert from "node:assert/strict";
import {
  check,
  productVersion,
  versionFaults,
  platformFaults,
  targetFaults,
  bannerFaults,
  NOT_PRODUCT_VERSIONS,
  SUPERSEDED_PLANS,
} from "./check-docs.mjs";

test("the documents agree with the repository", () => {
  assert.deepEqual(check(), []);
});

test("a product-version claim that disagrees with the configuration is named, with its line", () => {
  const files = [
    ["RELEASE.md", "fine\nthe crate's `0.1.0`, not the product `2.2.0`\n"],
    ["ARCHITECTURE.md", "The candidate is **2.2.0**.\n"],
  ];
  assert.deepEqual(versionFaults(files, "2.2.1"), [
    "RELEASE.md:2 says the product is 2.2.0; src-tauri/tauri.conf.json says 2.2.1",
    "ARCHITECTURE.md:1 says the product is 2.2.0; src-tauri/tauri.conf.json says 2.2.1",
  ]);
  // The same sentences, agreeing.
  assert.deepEqual(
    versionFaults(
      files.map(([name, text]) => [name, text.replaceAll("2.2.0", "2.2.1")]),
      "2.2.1",
    ),
    [],
  );
});

test("a version belonging to something other than the product is not a claim about it", () => {
  // These are the seven false matches a looser rule produced, which is why the rule is tight: each
  // is a real line from the documents, and each names a version of something that is not Yavin.
  const notClaims = [
    "Yavin provides extension API **2.0.0**",
    '"yavin": "^2.0.0"',
    "Yavin API 3.0.0 would break",
    "| Candidate version                      | **0.17.3** |",
    "the candidate to pin):** **0.17.3**",
    "Candidate: Ruff 0.17.3",
    "`ed25519` 2.2.3, `signature` 2.2, `subtle` 2.6",
  ];
  assert.deepEqual(versionFaults([["ARCHITECTURE.md", notClaims.join("\n")]], "2.2.1"), []);
});

test("a release record or an extension's own version is left alone", () => {
  const theirs = [
    ["RELEASE_NOTES.md", "the product 2.1.0"],
    ["RELEASE_VALIDATION_2.2.1.md", "the product 2.1.0"],
    ["OPEN_VSX_COMPATIBILITY_AUDIT.md", "the product 2.0.0"],
    ["extensions/catalog/hello-world-2.0.0/CHANGELOG.md", "the product 2.0.0"],
    ["benchmark/openvsx/results.md", "the product 2.8.0"],
  ];
  assert.deepEqual(versionFaults(theirs, "2.2.1"), []);
  // The exclusion is by path, so a document that is not one of those is still checked.
  assert.equal(NOT_PRODUCT_VERSIONS.test("ARCHITECTURE.md"), false);
  assert.equal(versionFaults([["ARCHITECTURE.md", "the product 2.0.0"]], "2.2.1").length, 1);
});

test("the README has to name Windows as the only platform, and is faulted when it stops", () => {
  assert.deepEqual(
    platformFaults("# Yavin\n\n> **Supported platform:** Windows 10/11 x64 only."),
    [],
  );
  assert.deepEqual(platformFaults("# Yavin\n\nRuns anywhere."), [
    "README.md does not say `Windows 10/11 x64 only` in its first 40 lines",
  ]);
  // Past the opening it does not count: a reader of the Status block has to see it.
  const buried = `# Yavin\n${"\n".repeat(60)}Windows 10/11 x64 only`;
  assert.equal(platformFaults(buried).length, 1);
});

test("a bundle target that is not Windows is named", () => {
  assert.deepEqual(targetFaults('{"bundle":{"targets":["msi"]}}'), []);
  assert.deepEqual(targetFaults('{"bundle":{"targets":["msi","nsis"]}}'), []);
  const faults = targetFaults('{"bundle":{"targets":["msi","dmg","deb"]}}');
  assert.equal(faults.length, 1);
  assert.match(faults[0], /dmg, deb/);
  assert.deepEqual(targetFaults('{"bundle":{"targets":"all"}}'), [
    "src-tauri/tauri.conf.json does not list `bundle.targets` as an array",
  ]);
});

test("a superseded plan that loses its banner is named", () => {
  const withBanner = SUPERSEDED_PLANS.map((name) => [
    name,
    `# A plan\n\n> **Historical.** Written before the thing.\n`,
  ]);
  assert.deepEqual(bannerFaults(withBanner), []);

  const without = SUPERSEDED_PLANS.map((name) => [name, "# A plan\n\nDo this, then that.\n"]);
  assert.deepEqual(
    bannerFaults(without),
    SUPERSEDED_PLANS.map((name) => `${name} has no **Historical.** banner in its first five lines`),
  );

  // Pushed past the opening lines, it is as good as absent.
  const buried = SUPERSEDED_PLANS.map((name) => [
    name,
    `# A plan\n\n\n\n\n\n> **Historical.** Too late to help.\n`,
  ]);
  assert.equal(bannerFaults(buried).length, SUPERSEDED_PLANS.length);

  // A plan that is named but missing is a fault, not a pass: the list is part of the invariant.
  assert.deepEqual(bannerFaults([]), [
    ...SUPERSEDED_PLANS.map(
      (name) => `${name} is named as a superseded plan but is not in the repository`,
    ),
  ]);
});

test("the version is read from the configuration, not from a copy of it", () => {
  assert.equal(productVersion('{"version":"9.9.9","bundle":{"targets":["msi"]}}'), "9.9.9");
});
