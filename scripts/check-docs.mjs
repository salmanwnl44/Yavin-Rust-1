// The documentation claims that can be checked against the repository rather than read and
// believed. #120 found the documents describing a product that had moved on; these are the few of
// its claims that are mechanical, so they stay true without anybody re-reading them.
//
// Deliberately only the mechanical ones. Prose that describes the product is not checkable, and a
// check that pretended otherwise would be turned off the first week it cried wolf -- which is the
// same reason the version rule below is narrow rather than thorough: see `versionFaults`.

import { readFileSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { join } from "node:path";

const ROOT = join(import.meta.dirname, "..");

/** The product's one version: the installer's, in the Tauri configuration. */
export function productVersion(config) {
  return JSON.parse(config).version;
}

/**
 * Files whose versions are their own business: release records name the version they were written
 * for, audits quote what they found, and every extension, sample and benchmark has a version of
 * its own that has nothing to do with the product's.
 */
export const NOT_PRODUCT_VERSIONS =
  /^(RELEASE_NOTES\.md|RELEASE_VALIDATION_.*\.md|.*_AUDIT\.md|benchmark\/|extensions\/catalog\/|extensions\/samples\/|registry\/)/;

/**
 * A sentence claiming the product *is* a version: "the product 2.2.0", "the candidate is 2.2.0".
 *
 * The version has to sit within a dozen characters of the claim, and that bound is the whole rule.
 * Yavin ships several versioned things and the loose form of this check cannot tell them apart: of
 * nine matches for a rule that merely looked for a version near the words "product", "candidate"
 * or "Yavin", two were real and seven were the extension API's version, the `yavin` engine field,
 * or Ruff's. An intervening name or qualifier -- "candidate: Ruff 0.17.3", "Yavin API 3.0.0" --
 * pushes the number past the bound, which is how those are excluded.
 *
 * So this finds two phrasings and makes no claim about a third. It is worth having because those
 * two are the ones the documents actually used, not because it is exhaustive.
 */
const VERSION_CLAIM = /\b(?:product|candidate is)\b[\s`*:()]{0,12}(\d+\.\d+\.\d+)/gi;

/** Product-version claims that disagree with the configuration. `files`: `[name, text]` pairs. */
export function versionFaults(files, version) {
  const faults = [];
  for (const [name, text] of files) {
    if (NOT_PRODUCT_VERSIONS.test(name)) continue;
    text.split(/\r?\n/).forEach((line, index) => {
      for (const found of line.matchAll(VERSION_CLAIM)) {
        if (found[1] !== version)
          faults.push(
            `${name}:${index + 1} says the product is ${found[1]}; ` +
              `src-tauri/tauri.conf.json says ${version}`,
          );
      }
    });
  }
  return faults;
}

/** Windows is the only supported platform, and the README's Status block has to say so. */
export function platformFaults(readme) {
  const block = readme.split(/\r?\n/).slice(0, 40).join("\n");
  if (!/Windows 10\/11 x64 only/.test(block))
    return ["README.md does not say `Windows 10/11 x64 only` in its first 40 lines"];
  return [];
}

/** Only Windows bundles are built, so only Windows targets may be configured (#457: MSI only). */
export const WINDOWS_TARGETS = ["msi", "nsis"];

export function targetFaults(config) {
  const targets = JSON.parse(config).bundle?.targets;
  if (!Array.isArray(targets))
    return ["src-tauri/tauri.conf.json does not list `bundle.targets` as an array"];
  const foreign = targets.filter((target) => !WINDOWS_TARGETS.includes(target));
  if (foreign.length)
    return [
      `src-tauri/tauri.conf.json builds ${foreign.join(", ")}, which is not a Windows bundle; ` +
        `only ${WINDOWS_TARGETS.join(" and ")} are supported`,
    ];
  return [];
}

/**
 * Plans that were written before the thing they planned. They are kept as history, which is only
 * safe while they say so where a reader sees it before the plan itself.
 */
export const SUPERSEDED_PLANS = ["MENUS.md", "SEARCH_SOURCE_CONTROL_PLAN.md"];

export function bannerFaults(files) {
  const faults = [];
  for (const name of SUPERSEDED_PLANS) {
    const found = files.find(([file]) => file === name);
    if (!found) {
      faults.push(`${name} is named as a superseded plan but is not in the repository`);
      continue;
    }
    const opening = found[1].split(/\r?\n/).slice(0, 5).join("\n");
    if (!/\*\*Historical\.\*\*/.test(opening))
      faults.push(`${name} has no **Historical.** banner in its first five lines`);
  }
  return faults;
}

/** Every tracked Markdown file, as `[name, text]`. */
function markdown() {
  const listed = execFileSync("git", ["ls-files", "*.md"], { cwd: ROOT, encoding: "utf8" });
  return listed
    .split(/\r?\n/)
    .filter(Boolean)
    .map((name) => [name, readFileSync(join(ROOT, name), "utf8")]);
}

export function check() {
  const config = readFileSync(join(ROOT, "src-tauri", "tauri.conf.json"), "utf8");
  const files = markdown();
  const readme = files.find(([name]) => name === "README.md")?.[1] ?? "";
  return [
    ...versionFaults(files, productVersion(config)),
    ...platformFaults(readme),
    ...targetFaults(config),
    ...bannerFaults(files),
  ];
}

if (process.argv[1] && import.meta.url.endsWith(process.argv[1].replaceAll("\\", "/"))) {
  const faults = check();
  if (faults.length) {
    console.error(`The documents disagree with the repository:\n  ${faults.join("\n  ")}`);
    process.exit(1);
  }
  console.log("The checkable documentation claims agree with the repository.");
}
