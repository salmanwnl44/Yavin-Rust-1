/**
 * The version ranges a manifest is read against (`engines.yavin`, EXT-12): what `satisfies`
 * must answer for the ranges registries and manifests actually write, including the ones the
 * hand-written reader used to get wrong -- a range of two comparators, and a caret on `0.0.x`.
 */
import assert from "node:assert/strict";
import test from "node:test";
import { EXTENSION_API, satisfies } from "./manifest.ts";

test("a version range may be several comparators at once, or alternatives", () => {
  // ">=1.2.0 <2.0.0": every comparator must hold, as npm and the native side read it.
  assert.equal(satisfies("1.5.0", ">=1.2.0 <2.0.0"), true);
  assert.equal(satisfies("2.0.0", ">=1.2.0 <2.0.0"), false);
  assert.equal(satisfies("1.1.0", ">=1.2.0 <2.0.0"), false);
  // Alternatives: any may hold.
  assert.equal(satisfies("1.4.0", "^1.0.0 || ^2.0.0"), true);
  assert.equal(satisfies("2.4.0", "^1.0.0 || ^2.0.0"), true);
  assert.equal(satisfies("3.0.0", "^1.0.0 || ^2.0.0"), false);
  // The comparators the single-comparator reader did not know.
  assert.equal(satisfies("1.2.3", ">1.2.2"), true);
  assert.equal(satisfies("1.2.3", ">1.2.3"), false);
  assert.equal(satisfies("1.2.3", "<=1.2.3"), true);
  assert.equal(satisfies("1.2.3", "=1.2.3"), true);
  // What cannot be read is said so (null), not guessed.
  assert.equal(satisfies("1.2.3", ">=1.2"), null);
  assert.equal(satisfies("1.2.3", "nonsense"), null);
});

test("a caret keeps the leftmost non-zero number, so ^0.0.3 is that patch alone", () => {
  assert.equal(satisfies("0.0.3", "^0.0.3"), true);
  assert.equal(satisfies("0.0.4", "^0.0.3"), false, "0.0.x has no compatible range above it");
  assert.equal(satisfies("0.1.0", "^0.0.3"), false);
  assert.equal(satisfies("0.2.5", "^0.2.3"), true);
  assert.equal(satisfies("0.3.0", "^0.2.3"), false);
  assert.equal(satisfies("1.9.9", "^1.2.3"), true);
  assert.equal(satisfies("2.0.0", "^1.2.3"), false);
  assert.equal(satisfies("1.2.2", "^1.2.3"), false);
  // A tilde keeps the minor; `*` and an exact version are unchanged.
  assert.equal(satisfies("1.2.9", "~1.2.3"), true);
  assert.equal(satisfies("1.3.0", "~1.2.3"), false);
  assert.equal(satisfies("9.9.9", "*"), true);
  assert.equal(satisfies(EXTENSION_API, "^2.0.0"), true);
});

test("pre-release identifiers are compared one by one, numbers numerically", () => {
  // The semantic-versioning specification's own example (item 11).
  const ordered = [
    "1.0.0-alpha",
    "1.0.0-alpha.1",
    "1.0.0-alpha.beta",
    "1.0.0-beta",
    "1.0.0-beta.2",
    "1.0.0-beta.11",
    "1.0.0-rc.1",
    "1.0.0",
  ];
  for (let i = 1; i < ordered.length; i++) {
    assert.equal(
      satisfies(ordered[i], `>${ordered[i - 1]}`),
      true,
      `${ordered[i]} is above ${ordered[i - 1]}`,
    );
    assert.equal(
      satisfies(ordered[i - 1], `>=${ordered[i]}`),
      false,
      `${ordered[i - 1]} is below ${ordered[i]}`,
    );
  }
  // rc.10 is above rc.9: a text comparison puts it below.
  assert.equal(satisfies("1.0.0-rc.10", ">1.0.0-rc.9"), true);
  // Build metadata takes no part in precedence.
  assert.equal(satisfies("1.0.0+build.7", "=1.0.0"), true);
});
