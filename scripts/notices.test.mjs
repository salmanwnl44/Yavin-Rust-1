// REL-9.3. The generator's rules, each with a case that passes and a case that fails, plus the
// repository itself: a dependency added without regenerating the notices fails `npm test` rather
// than waiting for somebody to notice at release time.
//
// None of these shells out to `cargo about` -- the parsing is exercised against fixtures shaped
// like its JSON, so the suite stays fast and does not need the tool installed. The one check that
// needs the real thing is the generated file's own contents, which is compared against the two
// lockfiles rather than regenerated.

import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync, existsSync } from "node:fs";
import { join } from "node:path";
import {
  rustEntries,
  npmEntries,
  licenceTexts,
  looksLikeLicence,
  render,
  NOTICES_PATH,
  LICENCE_PHRASES,
  WORKSPACE_CRATES,
  BUNDLED_BINARIES,
} from "./notices.mjs";

const ROOT = join(import.meta.dirname, "..");

/** A `cargo about --format json` payload, as small as the code reads. */
function about({ crates = [], licenses = [] } = {}) {
  return {
    crates: crates.map(([name, version, license]) => ({
      package: { name, version, license },
      license,
    })),
    licenses,
  };
}

/** A `package-lock.json` payload, likewise. */
function lockOf(packages) {
  return { packages: Object.fromEntries(packages) };
}

const io = (tree) => ({
  isDir: (p) => Object.keys(tree).some((d) => p.replaceAll("\\", "/").endsWith(d)),
  list: (p) =>
    Object.keys(tree[Object.keys(tree).find((d) => p.replaceAll("\\", "/").endsWith(d))]),
  read: (p) => {
    const dir = Object.keys(tree).find((d) => p.replaceAll("\\", "/").includes(`${d}/`));
    return tree[dir][p.replaceAll("\\", "/").slice(p.replaceAll("\\", "/").lastIndexOf("/") + 1)];
  },
});

test("every crate cargo about found is listed, and Yavin's own crates are not", () => {
  const data = about({
    crates: [
      ["serde", "1.0.230", "MIT OR Apache-2.0"],
      ["yavin-ide", "0.1.0", null],
      ["ide-localgit", "0.1.0", null],
      ["zip", "8.6.0", "MIT"],
    ],
  });
  assert.deepEqual(rustEntries(data), [
    { name: "serde", version: "1.0.230", licence: "MIT OR Apache-2.0" },
    { name: "zip", version: "8.6.0", licence: "MIT" },
  ]);
});

test("a crate at two versions is listed twice, in version order, and a repeat once", () => {
  const data = about({
    crates: [
      ["base64", "0.23.1", "MIT"],
      ["base64", "0.22.1", "MIT"],
      ["base64", "0.22.1", "MIT"],
    ],
  });
  assert.deepEqual(
    rustEntries(data).map((c) => c.version),
    ["0.22.1", "0.23.1"],
  );
});

test("the workspace crates the generator excludes are the workspace's actual members", () => {
  // Named rather than inferred, so this is what stops the list going stale: a new member crate
  // would otherwise be attributed to a third party in the shipped notices.
  const root = readFileSync(join(ROOT, "src-tauri", "Cargo.toml"), "utf8");
  const members = [...root.matchAll(/"crates\/([a-z-]+)"/g)].map((m) => m[1]);
  assert.ok(members.length >= 4, `expected the workspace members, found ${members.length}`);
  for (const m of members)
    assert.ok(WORKSPACE_CRATES.includes(m), `${m} is a workspace member and is not excluded`);
  assert.ok(WORKSPACE_CRATES.includes("yavin-ide"), "the root crate is not excluded");
});

test("every production dependency in the lockfile is listed, and dev dependencies are not", () => {
  const lock = lockOf([
    ["", { name: "yavin_200" }],
    ["node_modules/react", { version: "19.1.0", license: "MIT" }],
    ["node_modules/typescript", { version: "5.9.0", license: "Apache-2.0", dev: true }],
    ["node_modules/@xterm/xterm", { version: "6.0.0", license: "MIT" }],
  ]);
  const entries = npmEntries(lock, io({}));
  assert.deepEqual(
    entries.map((p) => p.name),
    ["@xterm/xterm", "react"],
  );
  assert.deepEqual(
    entries.map((p) => p.installed),
    [false, false],
  );
});

test("a nested dependency is named by its package name, not its path", () => {
  const lock = lockOf([
    ["node_modules/a/node_modules/semver", { version: "7.0.0", license: "ISC" }],
  ]);
  assert.equal(npmEntries(lock, io({}))[0].name, "semver");
});

test("an installed package's licence file is read, and a package without one is still listed", () => {
  const lock = lockOf([
    ["node_modules/react", { version: "19.1.0", license: "MIT" }],
    ["node_modules/marked", { version: "14.0.0", license: "MIT" }],
  ]);
  const entries = npmEntries(
    lock,
    io({
      "node_modules/react": { "LICENSE.md": "MIT License\r\n\r\nCopyright (c) Meta\n" },
      "node_modules/marked": { "package.json": "{}" },
    }),
  );
  const react = entries.find((p) => p.name === "react");
  const marked = entries.find((p) => p.name === "marked");
  // CRLF normalised, trailing blank lines trimmed: the file must be byte-identical between runs.
  assert.equal(react.text, "MIT License\n\nCopyright (c) Meta");
  assert.equal(react.installed, true);
  assert.equal(marked.text, "");
  assert.equal(marked.installed, true, "an installed package without a licence file is installed");
});

test("a licence text that does not read like the licence it claims to be is refused", () => {
  // The `schemars_derive` failure: a Rust source file matched as MIT at the default confidence,
  // and sorted first, so it would have become the canonical MIT text for every MIT crate.
  const data = about({
    licenses: [
      {
        id: "MIT",
        text: "#![allow(clippy::all)]\n// Copied from regex_syntax crate\n",
        source_path: "schemars_derive-0.8.22/src/regex_syntax.rs",
        used_by: [{ crate: { name: "schemars_derive" } }],
      },
    ],
  });
  assert.throws(() => licenceTexts(data), /does not read like it/);
  assert.throws(() => licenceTexts(data), /regex_syntax\.rs/);
});

test("a real licence text passes the same check, for each licence the phrases cover", () => {
  const samples = {
    MIT: "MIT License\n\nCopyright (c) 2024 Someone\n\nPermission is hereby granted, free of charge, to any person",
    "Apache-2.0": "Apache License\nVersion 2.0\n\nLicensed under the Apache License, Version 2.0",
    "BSD-3-Clause": "Copyright (c) 2016\n\nRedistribution and use in source and binary forms, with",
    ISC: "Copyright 2024\n\nPermission to use, copy, modify, and/or distribute",
    Unlicense: "This is free and unencumbered software released into the public domain.",
    "MPL-2.0": "Mozilla Public License Version 2.0",
  };
  for (const [id, text] of Object.entries(samples))
    assert.ok(looksLikeLicence(id, text), `${id} should pass`);
  // Wrapping does not matter: the phrase is matched with whitespace collapsed.
  assert.ok(looksLikeLicence("MIT", "Permission is hereby\ngranted,   free of\ncharge"));
  // A licence with no phrase recorded is not checked rather than refused, so a new dependency
  // does not fail the build for being new.
  assert.ok(looksLikeLicence("Beerware", "do whatever"));
  assert.ok(!Object.keys(LICENCE_PHRASES).includes("Beerware"));
});

test("identical copies of one licence are merged and their users joined; different copies are kept", () => {
  const data = about({
    licenses: [
      {
        id: "MIT",
        text: "Permission is hereby granted, free of charge -- A",
        used_by: [{ crate: { name: "a" } }],
      },
      {
        id: "MIT",
        text: "Permission is hereby granted, free of charge -- A",
        used_by: [{ crate: { name: "b" } }],
      },
      {
        id: "MIT",
        text: "Permission is hereby granted, free of charge -- C",
        used_by: [{ crate: { name: "c" } }],
      },
    ],
  });
  const groups = licenceTexts(data);
  assert.equal(groups.length, 2, "two distinct texts");
  const merged = groups.find((g) => g.text.endsWith("A"));
  assert.deepEqual(merged.users, ["a", "b"]);
});

test("an empty licence text is dropped rather than printed as a blank notice", () => {
  const data = about({ licenses: [{ id: "MIT", text: "   \n", used_by: [] }] });
  assert.deepEqual(licenceTexts(data), []);
});

test("the rendered file names every dependency, both bundled programs and both trees", () => {
  const text = render({
    rust: [{ name: "serde", version: "1.0.230", licence: "MIT OR Apache-2.0" }],
    npm: [
      { name: "react", version: "19.1.0", licence: "MIT", text: "MIT text", installed: true },
      {
        name: "@esbuild/linux-x64",
        version: "0.27.2",
        licence: "MIT",
        text: "",
        installed: false,
      },
    ],
    licences: [{ id: "MIT", text: "Permission is hereby granted", users: ["serde"] }],
  });
  assert.match(text, /serde 1\.0\.230 -- MIT OR Apache-2\.0/);
  assert.match(text, /react 19\.1\.0 -- MIT/);
  assert.match(text, /@esbuild\/linux-x64 0\.27\.2 -- MIT/);
  assert.match(text, /not installed for this platform \(1\)/);
  assert.match(text, /ripgrep/);
  assert.match(text, /Permission is hereby granted/);
  assert.match(text, /MIT text/);
  assert.ok(text.endsWith("\n"), "the file ends with exactly one newline");
  assert.ok(!text.includes("\n\n\n\n"), "no run of blank lines");
});

test("rendering is deterministic: the same inputs give the same bytes", () => {
  const input = {
    rust: [{ name: "serde", version: "1.0.230", licence: "MIT" }],
    npm: [{ name: "react", version: "19.1.0", licence: "MIT", text: "t", installed: true }],
    licences: [{ id: "MIT", text: "Permission is hereby granted", users: ["serde"] }],
  };
  assert.equal(render(input), render(input));
  // No date, which is what a check by content depends on.
  assert.ok(!/\b20\d\d-\d\d-\d\d\b/.test(render(input)), "the file carries no generation date");
});

test("the bundled programs name where their own licence files are, not a repeated copy", () => {
  for (const b of BUNDLED_BINARIES) {
    assert.ok(b.licence, `${b.name} has no licence`);
    assert.ok(b.where.includes("resources/"), `${b.name} does not say where its licence is`);
  }
});

test("the real lockfile's production packages all reach the rendered file", () => {
  // The npm half end to end against the repository, with no tooling: every production package in
  // package-lock.json has to appear in the text by name and version. This is the half the
  // generator can check for itself -- the Rust half needs `cargo about`, so its currency is
  // enforced by the build instead (`validate-artifact.mjs` refuses a notices file older than
  // either lockfile, and the installer job regenerates it).
  const lock = JSON.parse(readFileSync(join(ROOT, "package-lock.json"), "utf8"));
  const npm = npmEntries(lock);
  const text = render({ rust: [], npm, licences: [] });

  const absent = [];
  for (const [path, meta] of Object.entries(lock.packages)) {
    if (!path.startsWith("node_modules/") || meta.dev) continue;
    const name = path.slice(path.lastIndexOf("node_modules/") + "node_modules/".length);
    if (!text.includes(`\n${name} ${meta.version} --`)) absent.push(`${name} ${meta.version}`);
  }
  assert.deepEqual(absent, [], `production npm packages with no notice: ${absent.join(", ")}`);

  // And the ones that reach the user's browser specifically, named so that a change to the
  // scoping above cannot quietly drop them: these are bundled into dist.
  for (const shipped of ["monaco-editor", "@xterm/xterm", "dompurify", "marked", "react"])
    assert.ok(
      npm.some((p) => p.name === shipped && p.installed),
      `${shipped} is bundled into dist and is not in the notices as an installed package`,
    );
  assert.ok(npm.length > 100, `expected the production tree, found ${npm.length} packages`);
});

test("every package without a licence field is reported rather than listed blank", () => {
  // A package npm records with no `license` would otherwise be rendered as "name 1.0.0 -- ",
  // which reads like a notice and says nothing. The repository has none today; this is the rule
  // for when it does.
  const lock = lockOf([["node_modules/mystery", { version: "1.0.0" }]]);
  const [entry] = npmEntries(lock, io({}));
  assert.equal(entry.licence, "", "an absent licence field is empty, not invented");
  const real = JSON.parse(readFileSync(join(ROOT, "package-lock.json"), "utf8"));
  const unlicensed = npmEntries(real).filter((p) => !p.licence);
  assert.deepEqual(
    unlicensed.map((p) => p.name),
    [],
    "a production package with no licence field cannot be attributed -- resolve it by hand",
  );
});

test("the licences about.toml accepts are the licences deny.toml allows", () => {
  // Two files stating one policy. They answer different questions -- what may be depended on, and
  // what was shipped -- but from the same allow-list, and a licence added to one and not the other
  // means one of the two gates is judging by a list nobody updated.
  const allowed = (text, key) => {
    const at = text.indexOf(key);
    assert.notEqual(at, -1, `${key} not found`);
    const list = text.slice(text.indexOf("[", at), text.indexOf("]", at));
    return [...list.matchAll(/"([^"]+)"/g)].map((m) => m[1]).sort();
  };
  const deny = readFileSync(join(ROOT, "src-tauri", "deny.toml"), "utf8");
  const about = readFileSync(join(ROOT, "src-tauri", "about.toml"), "utf8");
  assert.deepEqual(allowed(about, "accepted = "), allowed(deny, "allow = "));
});

// The arrangement that lets a generated resource exist at all: `bundle.resources` names a glob,
// a committed README satisfies it, and the release gate is what refuses a bundle without the real
// file. Pinned because getting this wrong does not fail quietly -- naming the generated file
// directly made `cargo check` panic in `build.rs` on every Rust CI job, in a fresh clone, and for
// anybody who had not installed `cargo-about`.
test("the notices resource is a glob a committed file satisfies", () => {
  const conf = JSON.parse(readFileSync(join(ROOT, "src-tauri", "tauri.conf.json"), "utf8"));
  const resources = conf.bundle.resources;
  assert.ok(
    resources.includes("resources/notices/*"),
    "bundle.resources names the notices folder as a glob",
  );
  assert.ok(
    !resources.some((r) => r.endsWith("THIRD_PARTY_NOTICES.txt")),
    "and not the generated file itself, which tauri_build checks at build time",
  );
  assert.ok(
    existsSync(join(ROOT, "src-tauri", "resources", "notices", "README.md")),
    "a committed file satisfies the glob, so a fresh clone builds",
  );
  // The same arrangement, for the same reason, as the host binary beside it.
  assert.ok(
    resources.includes("resources/extension-host/*"),
    "which is how the extension host already does it",
  );
});

test("the generated notices file is not committed", () => {
  const ignored = readFileSync(join(ROOT, ".gitignore"), "utf8");
  assert.ok(
    ignored.includes("src-tauri/resources/notices/THIRD_PARTY_NOTICES.txt"),
    "a committed notices file would stop naming a dependency the moment one was added",
  );
  assert.ok(
    !ignored.includes("src-tauri/resources/notices/README.md"),
    "but the file that satisfies the glob has to be committed to satisfy it",
  );
});
