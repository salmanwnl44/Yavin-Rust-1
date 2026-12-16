// REL-9.3: the third-party notices the installer has to carry.
//
// Yavin ships other people's code -- 280 Rust crates compiled into its binaries, the npm packages
// bundled into `dist`, ripgrep as an executable, and QuickJS inside the extension host. Most of
// those licences (MIT, BSD, Apache-2.0, Zlib) permit that on one condition: the notice travels
// with the code. Before this script only `LICENSE` and ripgrep's three files were tracked, so the
// condition was not met for anything else.
//
// Generated at build time into a bundled resource rather than committed, because a committed
// notices file rots silently: it would stop naming a dependency the moment one was added and
// nothing would say so. `scripts/validate-artifact.mjs` refuses to package a notices file older
// than either lockfile, which is what makes "generated" different from "generated once".
//
// Two sources, because Yavin has two dependency trees:
//
//   * Rust, through `cargo about generate --workspace`, which reads `src-tauri/about.toml`. The
//     `--workspace` is load-bearing: `ide-plugin-host` is not a dependency of `yavin-ide` -- it is
//     built separately into its own executable -- so without it QuickJS, the engine every
//     extension's code runs inside, would be missing from the notices of a product that ships it.
//   * npm, by walking `package-lock.json` and reading each package's licence file out of
//     `node_modules`. A file walk rather than a licence-collector dependency, because adding one
//     would mean editing `package.json`.
//
// Usage: `node scripts/notices.mjs` writes the file; `--check` exits non-zero if what is on disk
// differs from what would be written now, which is how CI asks "is this current?" without a
// timestamp.

import {
  readFileSync,
  writeFileSync,
  readdirSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  rmSync,
} from "node:fs";
import { execFileSync } from "node:child_process";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";

const ROOT = join(import.meta.dirname, "..");

/** Where the generated file goes. Bundled by `bundle.resources` in `tauri.conf.json`. */
export const NOTICES_PATH = join(
  ROOT,
  "src-tauri",
  "resources",
  "notices",
  "THIRD_PARTY_NOTICES.txt",
);

/**
 * The confidence `cargo about` needs before it calls a file a licence.
 *
 * Not the default 0.8, and the reason is concrete rather than cautious. At 0.8 this workspace
 * matches `schemars_derive/src/regex_syntax.rs` -- a Rust source file -- as the MIT licence, and
 * because it sorts first it becomes the *canonical* MIT text for all 55 MIT crates: the notices
 * file would have offered a copy of someone's regex parser as the licence those crates are under.
 * 0.9 excludes it. 0.95 also excludes `dom_query`'s real `LICENSE`, so 0.9 is the lowest threshold
 * that drops the false match without dropping a true one, and `looksLikeLicence` below is the
 * check that notices if a future dependency reintroduces the problem anyway.
 */
export const THRESHOLD = "0.9";

/**
 * Text every licence of a given id must contain, used to catch a file that was identified as a
 * licence and is not one. One distinctive phrase per licence, taken from the licence's own
 * operative sentence -- not a full-text comparison, because a crate's copy legitimately differs in
 * its copyright line, its line wrapping and its appended exceptions.
 *
 * A licence with no phrase here is not checked: that is a gap to fill when one appears, not a
 * reason to fail, so a new dependency does not break the build for being new.
 */
export const LICENCE_PHRASES = {
  MIT: "Permission is hereby granted, free of charge",
  "Apache-2.0": "Licensed under the Apache License, Version 2.0",
  "BSD-3-Clause": "Redistribution and use in source and binary forms",
  "BSD-2-Clause": "Redistribution and use in source and binary forms",
  "MPL-2.0": "Mozilla Public License",
  ISC: "Permission to use, copy, modify",
  Zlib: "This software is provided 'as-is'",
  "Unicode-3.0": "COPYRIGHT AND PERMISSION NOTICE",
  Unlicense: "This is free and unencumbered software released into the public domain",
  "0BSD": "Permission to use, copy, modify, and/or distribute this software",
  "BSL-1.0": "Boost Software License",
  "CC0-1.0": "CC0 1.0 Universal",
};

/**
 * Whether `text` can plausibly be the licence `id` names. Case-insensitive and whitespace-tolerant,
 * because the phrase is often wrapped across lines in the crate's own copy.
 */
export function looksLikeLicence(id, text) {
  const phrase = LICENCE_PHRASES[id];
  if (!phrase) return true;
  const flat = (text ?? "").replace(/\s+/g, " ").toLowerCase();
  return flat.includes(phrase.replace(/\s+/g, " ").toLowerCase());
}

/**
 * The crates `cargo about` found, as `{ name, version, licence }`, with Yavin's own excluded: the
 * four workspace members are the product, not a notice it owes anybody.
 *
 * Sorted and deduplicated by name and version, so two crates at the same version listed under two
 * licence groups appear once and the file is byte-identical between runs -- which is what lets
 * `--check` compare by content instead of by timestamp.
 */
export function rustEntries(about, ours = WORKSPACE_CRATES) {
  const seen = new Map();
  for (const { package: pkg, license } of about.crates ?? []) {
    if (ours.includes(pkg.name)) continue;
    seen.set(`${pkg.name}@${pkg.version}`, {
      name: pkg.name,
      version: pkg.version,
      licence: license ?? pkg.license ?? "",
    });
  }
  return [...seen.values()].sort((a, b) => a.name.localeCompare(b.name) || cmpVersion(a, b));
}

/** The workspace's own crates: named here rather than inferred, so the list is reviewable. */
export const WORKSPACE_CRATES = [
  "yavin-ide",
  "ide-workspace",
  "ide-localgit",
  "ide-terminal-protocol",
  "ide-plugin-host",
];

function cmpVersion(a, b) {
  return a.version.localeCompare(b.version, undefined, { numeric: true });
}

/**
 * The licence texts to append, one group per `{ id, text }`, each naming the crates that use it.
 *
 * `cargo about` emits one entry per *file* it found, so a licence appears many times: once per
 * crate that ships its own copy. Those copies are not redundant -- an MIT copy carries that
 * crate's copyright line, and the copyright line is the part MIT requires be reproduced -- so they
 * are all kept, deduplicated by their text rather than by their id.
 *
 * Throws when a text does not look like the licence it claims to be, which is the
 * `schemars_derive` failure turned into a build failure rather than a wrong notice.
 */
export function licenceTexts(about) {
  const byText = new Map();
  for (const entry of about.licenses ?? []) {
    const text = (entry.text ?? "").replace(/\r\n/g, "\n").trimEnd();
    if (!text) continue;
    if (!looksLikeLicence(entry.id, text))
      throw new Error(
        `${entry.source_path ?? "a file"} was identified as ${entry.id} but does not read like it ` +
          `(expected to find ${JSON.stringify(LICENCE_PHRASES[entry.id])}). Raise THRESHOLD, or ` +
          `clarify the crate in src-tauri/about.toml.`,
      );
    const users = (entry.used_by ?? []).map((u) =>
      typeof u.crate === "string" ? u.crate : (u.crate?.name ?? String(u.crate)),
    );
    const key = `${entry.id}\u0000${text}`;
    const existing = byText.get(key);
    if (existing) for (const u of users) existing.users.add(u);
    else byText.set(key, { id: entry.id, text, users: new Set(users) });
  }
  return [...byText.values()]
    .map((g) => ({ id: g.id, text: g.text, users: [...g.users].sort() }))
    .sort((a, b) => a.id.localeCompare(b.id) || a.users[0]?.localeCompare(b.users[0] ?? "") || 0);
}

/** Licence file names npm packages actually use, in the order they are preferred. */
const LICENCE_FILES = /^(LICEN[CS]E|COPYING|UNLICENSE|NOTICE)(\.(md|txt|markdown))?$/i;

/**
 * Every production dependency in `package-lock.json`, as
 * `{ name, version, licence, text, installed }`.
 *
 * `installed: false` is the normal case for most of them and not a fault: 77 of the 127 production
 * entries are `@esbuild/*` and `@rollup/*` binaries for platforms this installer is not for, which
 * npm records as optional and does not install. They stay in the listing under their licence, with
 * a line saying they were not installed, because the lockfile is the record of the tree and
 * leaving them out silently would make the file disagree with it.
 *
 * `io` is injected so the test can supply a tree without one on disk.
 */
export function npmEntries(lock, io = realIo) {
  const entries = [];
  for (const [path, meta] of Object.entries(lock.packages ?? {})) {
    if (!path.startsWith("node_modules/")) continue;
    if (meta.dev) continue;
    const name = path.slice(path.lastIndexOf("node_modules/") + "node_modules/".length);
    const dir = join(ROOT, path);
    const installed = io.isDir(dir);
    let text = "";
    if (installed) {
      const file = io.list(dir).find((f) => LICENCE_FILES.test(f));
      if (file) text = io.read(join(dir, file)).replace(/\r\n/g, "\n").trimEnd();
    }
    entries.push({
      name,
      version: meta.version ?? "",
      licence: meta.license ?? "",
      text,
      installed,
    });
  }
  return entries.sort((a, b) => a.name.localeCompare(b.name) || cmpVersion(a, b));
}

const realIo = {
  isDir: (p) => existsSync(p),
  list: (p) => readdirSync(p),
  read: (p) => readFileSync(p, "utf8"),
};

/**
 * The binaries Yavin ships that are neither a linked crate nor an npm package, so neither tree
 * names them. ripgrep is an executable copied in by `scripts/setup-search.ps1`; its three licence
 * files are already tracked beside it and are bundled, so this entry points at them rather than
 * repeating them.
 *
 * QuickJS is deliberately *not* here: it arrives as the `rquickjs-sys` crate, which
 * `cargo about --workspace` finds, and listing it twice would suggest two copies ship.
 */
export const BUNDLED_BINARIES = [
  {
    name: "ripgrep (rg.exe)",
    what: "the search tool Yavin runs for Find in Files",
    licence: "MIT OR Unlicense",
    where:
      "resources/search/ -- its own COPYING, LICENSE-MIT and UNLICENSE are bundled beside the executable, " +
      "and resources/search/VERSION.txt records the version and its verified hash.",
  },
];

/** A heading, underlined, the way the rest of the file is laid out. */
function heading(text) {
  return `${text}\n${"=".repeat(text.length)}\n`;
}

/**
 * The whole notices file. Deterministic: the same inputs give the same bytes, which is what
 * `--check` depends on. No generation date, for the same reason -- a date would make every run
 * differ and turn the check into a no-op.
 */
export function render({ rust, npm, licences, binaries = BUNDLED_BINARIES }) {
  const out = [];
  out.push(heading("Third-party notices for Yavin IDE"));
  out.push(
    [
      "Yavin IDE includes software from the projects listed below. Each is used under the licence",
      "named against it, and the full text of every licence follows the listings.",
      "",
      "This file is generated by scripts/notices.mjs from src-tauri/Cargo.lock (through",
      "`cargo about --workspace`, configured by src-tauri/about.toml) and from package-lock.json.",
      "It is not edited by hand: an edit would be lost on the next build, and the build refuses to",
      "package a copy older than either lockfile.",
      "",
      "The Rust listing is what compiles for x86_64-pc-windows-msvc, which is what this installer",
      "contains. The npm listing is the production dependency tree as the lockfile records it,",
      "which is a superset of what reaches the application: build-time tools appear in it too.",
      "Listing more than is strictly owed is deliberate -- a name too many costs a reader a line,",
      "and a name too few is an unmet condition of a licence.",
    ].join("\n"),
  );
  out.push("");

  out.push(heading("Bundled programs"));
  for (const b of binaries)
    out.push(`${b.name}\n  ${b.what}\n  Licence: ${b.licence}\n  See: ${b.where}`);
  out.push("");

  out.push(heading(`Rust crates (${rust.length})`));
  for (const c of rust) out.push(`${c.name} ${c.version} -- ${c.licence}`);
  out.push("");

  const shipped = npm.filter((p) => p.installed);
  const absent = npm.filter((p) => !p.installed);
  out.push(heading(`npm packages (${npm.length})`));
  for (const p of shipped) out.push(`${p.name} ${p.version} -- ${p.licence}`);
  if (absent.length) {
    out.push("");
    out.push(
      [
        `Also in the lockfile, and not installed for this platform (${absent.length}). These are`,
        "platform-specific binaries npm records as optional; they are named because the lockfile",
        "names them, and they are not part of this installer.",
      ].join("\n"),
    );
    out.push("");
    for (const p of absent) out.push(`${p.name} ${p.version} -- ${p.licence}`);
  }
  out.push("");

  out.push(heading("Licence texts"));
  out.push(
    [
      "One entry per distinct licence text. A licence appears more than once where crates ship",
      "their own copies: those copies differ in their copyright lines, and reproducing the",
      "copyright line is the condition MIT and the BSD licences attach, so each is kept.",
    ].join("\n"),
  );
  out.push("");
  for (const g of licences) {
    out.push("-".repeat(78));
    out.push(`${g.id} -- used by: ${g.users.join(", ")}`);
    out.push("-".repeat(78));
    out.push("");
    out.push(g.text);
    out.push("");
  }

  const npmTexts = npm.filter((p) => p.text);
  if (npmTexts.length) {
    out.push(heading("Licence texts: npm packages"));
    out.push(
      [
        "As shipped in each package. A package without a licence file of its own is covered by the",
        "text for its licence above; its SPDX identifier in the listing is the licence it names.",
      ].join("\n"),
    );
    out.push("");
    for (const p of npmTexts) {
      out.push("-".repeat(78));
      out.push(`${p.name} ${p.version} -- ${p.licence}`);
      out.push("-".repeat(78));
      out.push("");
      out.push(p.text);
      out.push("");
    }
  }
  return `${out
    .join("\n")
    .replace(/\n{4,}/g, "\n\n\n")
    .trimEnd()}\n`;
}

/**
 * Runs `cargo about` and returns its JSON. Separate from everything above so the test never shells
 * out and the parsing is tested against fixtures instead.
 *
 * Through a file rather than a pipe because cargo-about refuses to write JSON to stdout when it
 * detects PowerShell, whose encoding would corrupt it -- and the Windows CI runner is PowerShell.
 * The temporary goes in the OS temp directory, not the repository, so a failed run leaves nothing
 * behind to be committed or bundled.
 */
export function readRust() {
  const out = join(mkdtempSync(join(tmpdir(), "yavin-notices-")), "about.json");
  try {
    execFileSync(
      "cargo",
      ["about", "generate", "--workspace", "--format", "json", "--threshold", THRESHOLD, "-o", out],
      { cwd: join(ROOT, "src-tauri"), stdio: ["ignore", "inherit", "inherit"] },
    );
    return JSON.parse(readFileSync(out, "utf8"));
  } finally {
    rmSync(dirname(out), { recursive: true, force: true });
  }
}

/** The whole file, from the repository as it stands. */
export function generate() {
  const about = readRust();
  const lock = JSON.parse(readFileSync(join(ROOT, "package-lock.json"), "utf8"));
  return render({
    rust: rustEntries(about),
    npm: npmEntries(lock),
    licences: licenceTexts(about),
  });
}

function main(argv) {
  const check = argv.includes("--check");
  const text = generate();
  if (check) {
    const current = existsSync(NOTICES_PATH) ? readFileSync(NOTICES_PATH, "utf8") : "";
    if (current === text) {
      console.log(`${NOTICES_PATH} is current.`);
      return 0;
    }
    console.error(
      current
        ? "the notices file does not match the lockfiles -- run `node scripts/notices.mjs`."
        : "the notices file has not been generated -- run `node scripts/notices.mjs`.",
    );
    return 1;
  }
  mkdirSync(dirname(NOTICES_PATH), { recursive: true });
  writeFileSync(NOTICES_PATH, text);
  console.log(`wrote ${NOTICES_PATH} (${text.length} bytes).`);
  return 0;
}

if (process.argv[1] && import.meta.url.endsWith(process.argv[1].replaceAll("\\", "/")))
  process.exitCode = main(process.argv.slice(2));
