// The install-script allowlist, against the tree the lockfile describes (REL-1.5).
//
// npm 12 blocks a dependency's install scripts unless `allowScripts` in package.json names it,
// and an entry is pinned to a version: `esbuild@0.28.2`. The audit's question was whether npm
// honours the key at all. It does, and the way it fails is the problem -- measured, not assumed,
// by pointing the pin at 0.28.1 while 0.28.2 was installed:
//
//   $ npm ci                            # exit 0
//   npm warn install-scripts 1 package had install scripts blocked because they are not
//   npm warn install-scripts   covered by allowScripts: esbuild@0.28.2 (postinstall: node install.js)
//
//   $ npm ci --strict-allow-scripts     # exit 1
//   npm error code ESTRICTALLOWSCRIPTS
//
// esbuild's postinstall is what puts its platform binary in place. A stale pin means that does
// not happen, `npm ci` exits 0, and the breakage surfaces later as something that looks unrelated.
//
// CI now passes `--strict-allow-scripts`, which is the real guard. These tests are the second
// one: they fail in the suite, on a developer's machine, before CI is reached, and they say which
// entry is wrong rather than only that one is.

import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const read = (name) => JSON.parse(readFileSync(new URL(`../${name}`, import.meta.url), "utf8"));
const pkg = read("package.json");
const lock = read("package-lock.json");

/** Every package in the lockfile that runs a script when it is installed. */
function installScripted() {
  return Object.entries(lock.packages ?? {})
    .filter(([path, entry]) => path && entry.hasInstallScript)
    .map(([path, entry]) => ({
      name: path.replace(/^(.*\/)?node_modules\//, ""),
      version: entry.version,
      optional: entry.optional === true,
      os: entry.os,
    }));
}

test("every allowScripts entry names a version the lockfile actually resolves", () => {
  const entries = Object.keys(pkg.allowScripts ?? {});
  assert.ok(entries.length > 0, "there is an allowlist to check");
  for (const entry of entries) {
    // `name@version`, where the name itself may be scoped (`@scope/name@1.2.3`).
    const at = entry.lastIndexOf("@");
    assert.ok(at > 0, `${entry} is not name@version; npm pins allowScripts entries by version`);
    const [name, pinned] = [entry.slice(0, at), entry.slice(at + 1)];
    const found = installScripted().find((p) => p.name === name);
    assert.ok(found, `allowScripts names ${name}, which the lockfile has no install script for`);
    assert.equal(
      found.version,
      pinned,
      `allowScripts pins ${name}@${pinned} but the lockfile resolves ${found.version}. ` +
        `Plain \`npm ci\` would exit 0 and skip its install script; run ` +
        `\`npm install-scripts approve\` so the pin follows the bump.`,
    );
  }
});

test("no package runs an install script without being accounted for", () => {
  const allowed = new Set(Object.keys(pkg.allowScripts ?? {}));
  const unaccounted = installScripted().filter((p) => {
    if (allowed.has(`${p.name}@${p.version}`)) return false;
    // An optional dependency restricted to another platform never installs on the ones CI runs
    // (`windows-latest` and `ubuntu-latest`), so it cannot run a script there. `fsevents` is the
    // one: `optional: true, os: ["darwin"]`. If a macOS runner is ever added, strict mode will
    // reject it and it will need approving then -- which is the right moment to decide.
    return !(
      p.optional &&
      Array.isArray(p.os) &&
      !p.os.includes("linux") &&
      !p.os.includes("win32")
    );
  });
  assert.deepEqual(
    unaccounted,
    [],
    `install scripts that neither allowScripts covers nor platform excludes: an install script ` +
      `is arbitrary code at install time, so a new one is a decision, not a default.`,
  );
});

test("CI installs with the strict flag, on every job that installs at all", () => {
  // Without it a stale pin is a warning nobody reads. The count matters as much as the presence:
  // one job left on plain `npm ci` is one job that still builds against a half-installed tree.
  const ci = readFileSync(new URL("../.github/workflows/ci.yml", import.meta.url), "utf8");
  const plain = ci.match(/^ +- run: npm ci$/gm) ?? [];
  const strict = ci.match(/^ +- run: npm ci --strict-allow-scripts$/gm) ?? [];
  assert.deepEqual(plain, [], "every `npm ci` in ci.yml carries --strict-allow-scripts");
  assert.ok(
    strict.length >= 6,
    `expected every installing job to be strict, found ${strict.length}`,
  );
});
