// One command to make a clean clone buildable (REL-1).
//
//   npm run setup
//
// A fresh clone could not run `cargo check`. `tauri.conf.json`'s `bundle.resources` names
// `resources/search/rg.exe` and `resources/extension-host/*`, neither of which is in the
// repository, and neither of which any documented step produced: the README said nothing, and the
// only way to get them was to know that `scripts/setup-search.ps1` and
// `scripts/build-extension-host.mjs` existed.
//
// Node rather than PowerShell so there is one entry point rather than a shell-specific one per
// platform, and so this can say *why* it is doing something rather than only doing it.
//
// Idempotent, and cheaply so: a tree that already has the pinned ripgrep does nothing and says
// nothing was needed. `setup-search.ps1` re-downloaded every run -- it deleted the archive at the
// end and its only skip-check was for the archive it had just deleted.
//
// The ripgrep download is checked against the SHA-256 pinned below and recorded in
// `resources/search/VERSION.txt`, never against a checksum fetched from the same release: a
// replaced release asset would bring its own matching checksum with it. Raising the version means
// updating this hash from an independent source, in the same commit.

import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = dirname(dirname(fileURLToPath(import.meta.url)));

/** The pinned ripgrep, and the hash the download must have. Both are checked, both are recorded. */
export const RIPGREP = {
  version: "15.2.0",
  sha256: "71b2fef860abe467217a538ff31de02f5258807c0129f771846f87bd029aafc5",
  asset: "ripgrep-15.2.0-x86_64-pc-windows-msvc.zip",
  base: "https://github.com/BurntSushi/ripgrep/releases/download/15.2.0",
};

/** The licence files ripgrep's archive carries, which the bundle is required to ship. */
export const LICENCES = ["COPYING", "LICENSE-MIT", "UNLICENSE"];

const searchDir = join(root, "src-tauri", "resources", "search");

/** What `VERSION.txt` records: the version, the verified hash, and where it came from. */
export function versionText({ version, sha256, base, asset }) {
  return `${version}\nSHA256 archive: ${sha256}\n${base}/${asset}\n`;
}

/**
 * Whether the tree already has exactly this ripgrep.
 *
 * The version file rather than the binary alone, because a tree left by an older pin has an
 * `rg.exe` too -- just the wrong one, which is the case worth catching.
 */
export function searchIsReady(dir = searchDir, pin = RIPGREP) {
  const version = join(dir, "VERSION.txt");
  if (!existsSync(join(dir, "rg.exe")) || !existsSync(version)) return false;
  if (!LICENCES.every((name) => existsSync(join(dir, name)))) return false;
  return readFileSync(version, "utf8") === versionText(pin);
}

/** Downloads, verifies and unpacks ripgrep into `src-tauri/resources/search`. */
async function installSearch() {
  mkdirSync(searchDir, { recursive: true });
  const archive = join(searchDir, RIPGREP.asset);
  const url = `${RIPGREP.base}/${RIPGREP.asset}`;
  console.log(`setup: fetching ${RIPGREP.asset}`);
  const response = await fetch(url);
  if (!response.ok) throw new Error(`${url} returned ${response.status} ${response.statusText}`);
  const bytes = Buffer.from(await response.arrayBuffer());

  // Verified before anything is unpacked, so a wrong archive never reaches the extractor.
  const got = createHash("sha256").update(bytes).digest("hex");
  if (got !== RIPGREP.sha256) {
    throw new Error(
      `ripgrep checksum mismatch: expected ${RIPGREP.sha256}, got ${got}. ` +
        `Either the download is corrupt or the release asset was replaced. Do not update the ` +
        `pinned hash to match it -- check the new hash against an independent source first.`,
    );
  }
  writeFileSync(archive, bytes);

  // Windows' own bsdtar, by absolute path, and not whatever `tar` is on PATH.
  //
  // Measured the hard way: a bare `tar -xf` found Git Bash's GNU tar first, which cannot read a
  // zip at all -- "tar: This does not look like a tar archive", exit 2, with the archive left
  // behind and no rg.exe. `System32\tar.exe` is bsdtar on Windows 10 1803 and later, and bsdtar
  // does read zip. This path only runs on Windows, so there is no other platform to serve here.
  //
  // A zip library would be the alternative, hand-rolled or a dependency. Neither is worth it for
  // one archive when the operating system ships an extractor.
  const bsdtar = join(process.env.SystemRoot ?? "C:\\Windows", "System32", "tar.exe");
  if (!existsSync(bsdtar)) {
    throw new Error(
      `${bsdtar} is missing, so there is no zip extractor to use. It ships with Windows 10 ` +
        `1803 and later; on an older build, unpack ${RIPGREP.asset} by hand into ${searchDir}.`,
    );
  }
  execFileSync(bsdtar, ["-xf", RIPGREP.asset], { cwd: searchDir, stdio: "inherit" });
  const extracted = join(searchDir, `ripgrep-${RIPGREP.version}-x86_64-pc-windows-msvc`);

  writeFileSync(join(searchDir, "rg.exe"), readFileSync(join(extracted, "rg.exe")));
  // The licences and VERSION.txt are tracked with LF endings (.gitattributes), so they are
  // written that way here: running setup must leave the working tree clean.
  for (const name of LICENCES) {
    const text = readFileSync(join(extracted, name), "utf8").replace(/\r\n/g, "\n");
    writeFileSync(join(searchDir, name), text, "utf8");
  }
  writeFileSync(join(searchDir, "VERSION.txt"), versionText(RIPGREP), "utf8");

  rmSync(extracted, { recursive: true, force: true });
  rmSync(archive, { force: true });
  console.log(`setup: ripgrep ${RIPGREP.version} in place (SHA-256 verified)`);
}

async function main() {
  // `--search-only` is what `setup-search.ps1` calls, and what the CI jobs that need the search
  // tool but not the host use through it. The host is a cargo build; the `typescript` job has no
  // use for one.
  const searchOnly = process.argv.includes("--search-only");

  if (process.platform !== "win32") {
    // Windows is the only supported platform for now, and the pinned asset is the Windows one.
    // Said rather than silently skipped: a Linux contributor running this should know that the
    // search tool is absent by design and that `cargo check` will say so.
    console.log(`setup: not Windows (${process.platform}); skipping ripgrep, which is pinned for`);
    console.log(`setup: x86_64-pc-windows-msvc only. The extension host still builds.`);
  } else if (searchIsReady()) {
    console.log(`setup: ripgrep ${RIPGREP.version} is already in place`);
  } else {
    await installSearch();
  }

  if (searchOnly) return;

  console.log("setup: building the extension host");
  execFileSync(process.execPath, [join(root, "scripts", "build-extension-host.mjs")], {
    cwd: root,
    stdio: "inherit",
  });
  console.log("setup: done -- `cargo check` and `npm run tauri dev` have what they need");
}

// `pathToFileURL`, not a `file://` template: on Windows a path is `D:\...` and the URL needs
// three slashes and forward separators, so the hand-built form never matches and the script runs
// as a silent no-op. That mistake shipped once already, in `npm-audit-gate.mjs` (REL-9.2).
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  await main();
}
