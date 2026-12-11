// Release assets and draft release notes (REL-6.1).
//
// A tag's `installer` job builds and validates one Windows MSI and uploads it as a workflow
// artifact; this turns that artifact into what a release actually ships: a checksums file, notes
// that quote those checksums rather than a hand-typed copy of them, and a refusal if the asset set
// is not exactly the one installer a release is allowed to carry. It invents no rule of its own --
// the naming, size and test-build rules are validate-artifact.mjs's, re-applied here to the bytes
// that came back out of the artifact, and the version rules are release-version.mjs's.
//
//   node scripts/release-notes.mjs --assets <dir> --tag v2.2.2
//        --repository <owner/name> --run-url <url> --commit <sha> [--changes <file>]
//
// Writes `<dir>/SHA256SUMS.txt` and `<dir>/RELEASE_DRAFT_NOTES.md` (override with `--out`), and
// prints the asset paths for the release to attach, one per line, on stdout. Exit 0 only when the
// asset set is publishable; exit 1 with a `release-notes:` line per problem otherwise.
import { createHash } from "node:crypto";
import { readFileSync, writeFileSync, readdirSync, statSync } from "node:fs";
import { join, resolve, basename } from "node:path";
import { fileURLToPath } from "node:url";
import {
  expectedInstallerName,
  markerProblems,
  validateInstaller,
  PRODUCT_NAME,
} from "./validate-artifact.mjs";
import { parseVersion } from "./release-version.mjs";

const app = fileURLToPath(new URL("..", import.meta.url));

/** The checksums file attached to every release; the notes quote it rather than restate it. */
export const CHECKSUMS_NAME = "SHA256SUMS.txt";

/** Where the generated notes go by default, inside the assets folder and never attached. */
export const NOTES_NAME = "RELEASE_DRAFT_NOTES.md";

/**
 * The last published release that shipped an NSIS `-setup.exe` as well as an MSI. Releases are MSI
 * only now, so an installed copy of that build is the one upgrade path a reader cannot work out
 * from the asset list, and the notes have to spell it out. Clear this (to `null`) once upgrading
 * from it is no longer a path anyone takes.
 */
export const NSIS_RELEASE = "2.2.1";

/** Files the job writes itself: present on a re-run, never part of the asset set under judgement. */
const GENERATED = new Set([CHECKSUMS_NAME, NOTES_NAME]);

/** `<digest>  <name>` per asset, the usual sha256sum text format. Digests are uppercase hex. */
export function checksumsText(entries) {
  return entries.map(({ name, sha256 }) => `${sha256}  ${name}\n`).join("");
}

/** The entries in a checksums file. The name may contain spaces, the digest never does. */
export function parseChecksums(text) {
  return text
    .split("\n")
    .filter((line) => line.trim())
    .map((line) => {
      const [sha256, ...rest] = line.split("  ");
      return { name: rest.join("  "), sha256 };
    });
}

/** Each named file's SHA-256 (uppercase hex, as the validator and the release notes record it). */
export function checksumEntries(dir, names) {
  return names.map((name) => {
    const path = join(dir, name);
    return {
      name,
      size: statSync(path).size,
      sha256: createHash("sha256").update(readFileSync(path)).digest("hex").toUpperCase(),
    };
  });
}

/**
 * What is wrong with the files in the downloaded artifact, judged against the one installer a
 * release of `version` may carry. An extra file is a problem rather than something to ignore: an
 * NSIS `-setup.exe` would mean the bundle configuration and the published asset set had diverged
 * again, which is the thing this release shape exists to prevent, and anything else (a debug
 * symbol file, a stray log) would be published by accident.
 */
export function assetProblems(names, version, productName = PRODUCT_NAME) {
  const expected = expectedInstallerName(version, productName);
  const candidates = names.filter((name) => !GENERATED.has(name));
  const problems = [];
  if (!candidates.includes(expected))
    problems.push(
      `no ${expected} in the artifact (found ${candidates.length ? candidates.map((n) => `"${n}"`).join(", ") : "nothing"}).`,
    );
  for (const name of candidates) {
    if (name === expected) continue;
    if (/-setup\.exe$/i.test(name))
      problems.push(
        `"${name}" is an NSIS installer; releases are MSI only, so a release must not carry it.`,
      );
    else problems.push(`"${name}" is not a release asset: only ${expected} is published.`);
  }
  return problems;
}

/** Whether the tag being published is exactly `v<version>` of the configuration that was built. */
export function tagProblems(tag, version) {
  const expected = `v${version}`;
  return tag === expected ? [] : [`the tag is "${tag}", not the version's own "${expected}".`];
}

/**
 * Everything that must hold before a release is created: the tag, the asset set, and the installer
 * itself. The installer is re-judged here by the same rules the `installer` job applied before
 * upload (expected name, plausible size, no byte only a test build carries) because these are the
 * bytes a release actually attaches -- they have been through an artifact upload and download since
 * anything looked at them. The pre-build checks are not repeated: the publish runner has none of
 * the bundle resources, and the job that built this file already ran them.
 */
export function publishProblems(dir, names, tag, version, productName = PRODUCT_NAME) {
  const problems = [...tagProblems(tag, version), ...assetProblems(names, version, productName)];
  if (problems.length) return problems;
  const path = join(dir, expectedInstallerName(version, productName));
  return [...validateInstaller(path, version, { productName }).problems, ...markerProblems(path)];
}

const megabytes = (bytes) => `${(bytes / 1e6).toFixed(1)} MB`;

/**
 * The draft's notes. Everything here is either a fact about this run or a standing property of the
 * installer; the summary of what changed is left to the person who promotes the draft, because
 * nothing generated can write it.
 */
export function releaseNotes({ tag, version, commit, repository, runUrl, assets, changes = null }) {
  const installer = assets[0];
  const lines = [
    `# ${PRODUCT_NAME} ${version}`,
    "",
    `**Windows x64, MSI only.** Built from \`${tag}\` (commit \`${commit}\`) by [this workflow run](${runUrl}).`,
    "",
    "This is a **draft**: review it, write the summary below, and publish it by hand. Nothing here",
    "is a claim that the build was installed or exercised on a real machine.",
    "",
    "## What's changed",
    "",
    changes?.trim() ? changes.trim() : "_To be written before this draft is published._",
    "",
    "## Download",
    "",
    "| Asset | Size | SHA-256 |",
    "| --- | --- | --- |",
    ...assets.map(
      ({ name, size, sha256 }) => `| \`${name}\` | ${megabytes(size)} | \`${sha256}\` |`,
    ),
    "",
    `Every digest above is copied from \`${CHECKSUMS_NAME}\`, attached to this release and written by`,
    "the same job that hashed the file; none of them is typed out by hand.",
    "",
    "## Verifying the download",
    "",
    "```powershell",
    `Get-FileHash ".\\${installer.name}" -Algorithm SHA256`,
    "```",
    "",
    `Compare the result with \`${CHECKSUMS_NAME}\` (hex case does not matter). The installer is also`,
    "attested to this workflow run and commit, which you can check with the GitHub CLI:",
    "",
    "```",
    `gh attestation verify "${installer.name}" --repo ${repository}`,
    "```",
    "",
    "## Installing and upgrading",
    "",
    `- **From an earlier MSI install** — run \`${installer.name}\`; it upgrades in place. The`,
    "  installer refuses to replace a newer Yavin with an older one.",
    ...(NSIS_RELEASE
      ? [
          `- **From the ${NSIS_RELEASE} \`-setup.exe\` build** — releases are MSI only now, so install the MSI.`,
          `  A \`-setup.exe\` install is a separate entry in Installed apps and the MSI does not take it`,
          `  over, so uninstall "${PRODUCT_NAME}" there first; otherwise both are listed and the older`,
          "  one stays on disk.",
        ]
      : []),
    "- **Settings, workspaces and extensions** live outside the install directory and are kept across",
    "  an upgrade.",
    "",
    "## Known limitations",
    "",
    "- The installer is **not code-signed**, so Windows SmartScreen will likely warn on first run.",
    "- There is no in-app updater: a new version is installed by running its MSI.",
    "",
  ];
  return `${lines.join("\n")}`;
}

/** The value of a `--flag value` or `--flag=value` argument, or null when the flag is absent. */
function argument(argv, flag) {
  const found = argv.find((a) => a === flag || a.startsWith(`${flag}=`));
  if (!found) return null;
  return found.includes("=")
    ? found.split("=").slice(1).join("=")
    : (argv[argv.indexOf(found) + 1] ?? null);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  const required = (flag) => {
    const value = argument(process.argv, flag);
    if (!value) {
      console.error(`release-notes: ${flag} is required.`);
      process.exit(1);
    }
    return value;
  };
  const dir = resolve(required("--assets"));
  const tag = required("--tag");
  const repository = required("--repository");
  const runUrl = required("--run-url");
  const commit = required("--commit");
  const changesFile = argument(process.argv, "--changes");

  const tauriConf = JSON.parse(readFileSync(join(app, "src-tauri", "tauri.conf.json"), "utf8"));
  const version = tauriConf.version;
  const productName = tauriConf.productName ?? PRODUCT_NAME;

  const problems = [];
  if (!parseVersion(version)) problems.push(`"${version}" is not an installer version.`);
  problems.push(...publishProblems(dir, readdirSync(dir), tag, version, productName));
  if (problems.length) {
    for (const problem of problems) console.error(`release-notes: ${problem}`);
    process.exit(1);
  }

  const installer = expectedInstallerName(version, productName);
  const assets = checksumEntries(dir, [installer]);
  writeFileSync(join(dir, CHECKSUMS_NAME), checksumsText(assets));
  const notesPath = resolve(argument(process.argv, "--out") ?? join(dir, NOTES_NAME));
  writeFileSync(
    notesPath,
    releaseNotes({
      tag,
      version,
      commit,
      repository,
      runUrl,
      assets,
      changes: changesFile ? readFileSync(resolve(changesFile), "utf8") : null,
    }),
  );
  console.error(
    `release-notes: ${basename(notesPath)} and ${CHECKSUMS_NAME} written for ${tag}; ` +
      `${installer} is ${megabytes(assets[0].size)}, SHA-256 ${assets[0].sha256}.`,
  );
  // stdout is only the files to attach, so the job can pass it straight to `gh release create`.
  for (const name of [installer, CHECKSUMS_NAME]) console.log(join(dir, name));
}
