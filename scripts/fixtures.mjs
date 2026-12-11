// The VS Code extension packages the real-host specs need, fetched and checked (REL-5.4).
//
//   node scripts/fixtures.mjs            # fetch into .fixtures/ and print the paths
//   node scripts/fixtures.mjs --check    # verify what is already there, fetch nothing
//
// Why a pinned download and not a committed file: a signed extension package is megabytes of
// binary, and these specs test the real installation path -- the package, its signature and the
// checksum a mirror serves -- which a package built here by hand would not exercise.
//
// Each package is checked against the hash pinned below, never against the `.sha256` the
// registry serves beside it: a replaced asset would bring its own matching checksum. That is
// the same rule, and the same reason, as the ripgrep pin in scripts/setup-search.ps1. Raising a
// version means taking the new hash from somewhere other than the file being pinned.
//
// Where the pinned values came from, so the next person can repeat it: each package was
// downloaded, hashed with sha256, and the result compared with the `.sha256` Open VSX publishes
// for it. Both agreed. That is corroboration rather than independence -- both come from the same
// registry -- but the signature Open VSX publishes alongside (`.sigzip`, under the public key
// the specs pin) is what the specs themselves then verify.
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const app = fileURLToPath(new URL("..", import.meta.url));

/** The packages, their identities, and the bytes each must be. */
const FIXTURES = [
  {
    env: "YAVIN_E2E_SVG_VSIX",
    namespace: "jock",
    name: "svg",
    version: "1.5.3",
    size: 1566829,
    sha256: "fc4e8cefd4c2de0af0dcdd66369d290027db10c4e1badbd6d9ad37d85bff2831",
  },
  {
    env: "YAVIN_E2E_YAML_VSIX",
    namespace: "redhat",
    name: "vscode-yaml",
    version: "2.1.2026102008",
    size: 1106171,
    sha256: "a332cadbb27f5fcd85530e230864803ea1771bdf5a22e362faa0c41e4634c734",
  },
];

const file = (f) => `${f.namespace}.${f.name}-${f.version}.vsix`;
const url = (f) => `https://open-vsx.org/api/${f.namespace}/${f.name}/${f.version}/file/${file(f)}`;
const digest = (bytes) => createHash("sha256").update(bytes).digest("hex");

const check = process.argv.includes("--check");
const directory = join(app, ".fixtures");
mkdirSync(directory, { recursive: true });

let failed = false;
const found = [];
for (const fixture of FIXTURES) {
  const path = join(directory, file(fixture));
  let bytes = existsSync(path) ? readFileSync(path) : null;
  let wrong = false;
  if (bytes && digest(bytes) !== fixture.sha256) {
    // Not a fault on its own: a truncated download is the ordinary case. Fetched again, and
    // only a second wrong answer is refused.
    wrong = true;
    bytes = null;
  }
  if (!bytes && check) {
    console.error(
      wrong
        ? `${file(fixture)}: on disk, but not the pinned bytes.`
        : `${file(fixture)}: missing. Run \`node scripts/fixtures.mjs\` first.`,
    );
    failed = true;
    continue;
  }
  if (wrong) console.warn(`${file(fixture)}: not the pinned bytes; fetching again`);
  if (!bytes) {
    const response = await fetch(url(fixture));
    if (!response.ok) {
      console.error(`${url(fixture)}: ${response.status} ${response.statusText}`);
      failed = true;
      continue;
    }
    bytes = Buffer.from(await response.arrayBuffer());
  }
  const sha = digest(bytes);
  if (sha !== fixture.sha256 || bytes.length !== fixture.size) {
    // Deliberately not written to disk: a package that is not the pinned one is never left
    // where a spec could pick it up.
    console.error(
      `${file(fixture)}: refused.\n` +
        `  expected ${fixture.size} bytes, sha256 ${fixture.sha256}\n` +
        `  received ${bytes.length} bytes, sha256 ${sha}`,
    );
    failed = true;
    continue;
  }
  if (!existsSync(path) || digest(readFileSync(path)) !== sha) writeFileSync(path, bytes);
  found.push([fixture.env, path]);
}

if (failed) process.exit(1);

// `$GITHUB_ENV` when CI set it, so the e2e job's later steps see the variables; otherwise the
// lines a shell can read, so the same script serves a developer running the specs by hand.
const lines = found.map(([name, path]) => `${name}=${path}`);
if (process.env.GITHUB_ENV) {
  writeFileSync(process.env.GITHUB_ENV, `${lines.join("\n")}\n`, { flag: "a" });
  for (const line of lines) console.log(line);
} else {
  for (const line of lines) console.log(line);
}
