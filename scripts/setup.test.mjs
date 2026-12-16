// What `npm run setup` promises about the binary it fetches (REL-1).
//
// This replaces `setup-search.test.mjs`, which made the same promises about `setup-search.ps1`.
// The pin moved into `scripts/setup.mjs` so that a clean clone has one command rather than a
// PowerShell script and a Node script to find, and the tests moved with it. The old file's point
// stands and is kept: a checksum fetched from the same release as the archive proves nothing --
// a replaced asset brings its own matching checksum with it.
//
// `setup.mjs` exports its pin, so this reads the values rather than the file's text. The one
// text assertion left is about `setup-search.ps1`, and it is there to keep a second copy of the
// pin from appearing in it.

import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { LICENCES, RIPGREP, searchIsReady, versionText } from "./setup.mjs";

const read = (relative) => readFileSync(fileURLToPath(new URL(relative, import.meta.url)), "utf8");
const recorded = read("../src-tauri/resources/search/VERSION.txt");

test("the checksum is a literal pinned in the repository, not one from the network", () => {
  assert.match(RIPGREP.sha256, /^[0-9a-f]{64}$/, "the pin is a literal SHA-256");
  const source = read("./setup.mjs");
  // The hash is compared before anything is unpacked, and the comparison is against the pin.
  assert.match(source, /createHash\("sha256"\)/);
  assert.match(source, /got !== RIPGREP\.sha256/);
  // A checksum from the release never becomes the pin. Nothing fetches one, and the failure
  // message says in as many words not to update the pin to match a download.
  assert.ok(
    !/fetch\([^)]*(sha256|checksum|\.sha)/i.test(source),
    "no checksum is downloaded alongside the archive",
  );
  assert.ok(
    source.includes("Do not update the "),
    "the failure says not to update the pin to match a download",
  );
  assert.ok(source.includes("pinned hash to match it"), "and names the pin when it says it");
});

test("the pin, the version fetched and what VERSION.txt records are the same", () => {
  assert.ok(
    RIPGREP.asset.includes(RIPGREP.version),
    `the asset ${RIPGREP.asset} is the pinned version`,
  );
  assert.ok(RIPGREP.base.endsWith(`/${RIPGREP.version}`), "and comes from that release");
  assert.match(recorded, new RegExp(`^${RIPGREP.version}\\n`), "VERSION.txt names the version");
  assert.ok(recorded.includes(RIPGREP.sha256), "VERSION.txt records the pinned checksum");
  assert.ok(recorded.includes(`/${RIPGREP.version}/`), "and the release it came from");
});

test("what setup writes to VERSION.txt is exactly what is on disk", () => {
  // The round-trip the working tree depends on: `.gitattributes` tracks this file with LF
  // endings, so a setup run that wrote it any other way would leave the tree dirty.
  assert.equal(versionText(RIPGREP), recorded);
  assert.ok(!recorded.includes("\r"), "written with LF endings, as the file is tracked");
});

test("a tree with the wrong ripgrep is not mistaken for a ready one", () => {
  // The check is the version file rather than the binary alone, because a tree left by an older
  // pin has an `rg.exe` too -- just the wrong one, which is the case worth catching.
  assert.equal(searchIsReady(), true, "this checkout has the pinned ripgrep");
  const older = { ...RIPGREP, version: "14.1.0" };
  assert.equal(
    searchIsReady(undefined, older),
    false,
    "a tree holding a different version is not ready for this pin",
  );
});

test("the licences the bundle has to ship are the ones setup writes", () => {
  // `tauri.conf.json` names each of these in `bundle.resources`; a build fails on a missing one.
  const bundled = read("../src-tauri/tauri.conf.json");
  for (const name of LICENCES) {
    assert.ok(
      bundled.includes(`resources/search/${name}`),
      `${name} is written by setup and named in bundle.resources`,
    );
  }
});

test("the PowerShell entry point carries no pin of its own", () => {
  // Two copies of a checksum drift, and the one that drifts is the one nobody is looking at.
  // `setup-search.ps1` is a wrapper now; this fails if a version or hash reappears in it.
  const wrapper = read("./setup-search.ps1");
  assert.ok(!/[0-9a-f]{64}/.test(wrapper), "no checksum in the wrapper");
  assert.ok(!/\d+\.\d+\.\d+/.test(wrapper), "no version in the wrapper");
  assert.match(wrapper, /setup\.mjs'\) --search-only/, "it delegates to the one implementation");
});

test("the build script checks the host binary, not the folder it sits in", () => {
  // The first version of this check tested `resources/extension-host`, which is **in the
  // repository** -- it holds a README. So on a clean clone with no host built, the folder existed,
  // the check passed, and the warning that exists to name `npm run setup` said nothing. Precisely
  // the case it was written for was the case it missed, and the folder being there is what made it
  // look right.
  const build = read("../src-tauri/build.rs");
  assert.match(
    build,
    /resources\/extension-host\/yavin-extension-host/,
    "the path checked names the binary",
  );
  assert.ok(
    !/\("resources\/extension-host", /.test(build),
    "and not the folder, which is tracked and therefore always exists",
  );
});

test("CI runs the command the README gives a new clone", () => {
  // #117 asks CI to prove a clean clone builds. It ran `setup-search.ps1`, which is half of
  // setup: no job on a pull request built the extension host, so `npm run setup` could have been
  // broken in any way that does not touch the search half and nothing would have failed. The
  // `rust` job runs it because that job compiles the host's crate regardless.
  const ci = read("../.github/workflows/ci.yml");
  const rust = ci.slice(ci.indexOf("\n  rust:"), ci.indexOf("\n  rust-unix:"));
  assert.ok(rust.length > 0, "the rust job is still named `rust`");
  assert.match(rust, /- run: npm run setup/, "the rust job runs the documented command");
  assert.ok(
    !rust.includes("setup-search.ps1"),
    "and not the search-only wrapper, which is what let the host go unbuilt",
  );
});
