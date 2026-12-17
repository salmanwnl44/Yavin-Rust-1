// Release artifact & security validation (WS23).
//
// A production build is release-ready only when the shipped bundle is well-formed and carries
// nothing that only a dev or test build may: no test identifier, no `test-registry` default, no
// dev secrets, and every required native resource present. This gate makes that check one command,
// before and after the actual packaging, so a release is validated by evidence, not by eye. It
// adds NO new build system and changes no runtime behaviour -- it only reads what the build
// produced. The version/production-config rules are reused from release-version.mjs (one source of
// truth), never re-implemented here.
//
//   node scripts/validate-artifact.mjs --unpackaged    everything that does not need the packaging
//                                                      step to have run: the production config,
//                                                      the version, and the built frontend dist.
//                                                      For a pull request, where the extension
//                                                      host and the notices are not built yet.
//   node scripts/validate-artifact.mjs                 pre-build gate: the production config is
//                                                      clean, the version is valid, the frontend
//                                                      dist (if present) carries no leaked secret,
//                                                      and every required bundle resource is on disk
//   node scripts/validate-artifact.mjs --installer auto   also validate the installer tauri just
//                                                      built (release/bundle/msi): expected name
//                                                      (version + x64), a sane size, and its SHA-256
//   node scripts/validate-artifact.mjs --installer <path.msi>   validate a specific installer file
//   node scripts/validate-artifact.mjs --config src-tauri/tauri.e2e.conf.json   judge the
//                                                      configuration the build actually used, not
//                                                      the production one
//   node scripts/validate-artifact.mjs --binary auto      also read the bytes of the main binary
//                                                      target/release built and refuse any marker
//                                                      only a test build carries
//
// Exit 0 only when every check passed; exit 1 with a `validate:` line per problem otherwise.
import { createHash } from "node:crypto";
import { readFileSync, readdirSync, existsSync, statSync } from "node:fs";
import { join, resolve, basename } from "node:path";
import { fileURLToPath } from "node:url";
import { parseVersion, productionProblems } from "./release-version.mjs";

const app = fileURLToPath(new URL("..", import.meta.url));

/** The product name in tauri.conf.json: what a release installer is called. */
export const PRODUCT_NAME = "Yavin IDE";

/**
 * An installer's file name for a version, as Tauri's WiX bundle writes it (x64, MSI). The product
 * name comes from the configuration the build used, so the end-to-end configuration's own name
 * (tauri.e2e.conf.json) is never read as the production one.
 */
export function expectedInstallerName(version, productName = PRODUCT_NAME) {
  return `${productName}_${version}_x64_en-US.msi`;
}

/** The main binary cargo builds into target/release, before Tauri renames it for the bundle. */
const MAIN_BINARY = process.platform === "win32" ? "yavin-ide.exe" : "yavin-ide";

/**
 * Byte markers that only a build with a test feature or the test configuration carries: the build
 * flavour build.rs stamps in, the debugging port argument, the registry key hook, and the test
 * identifier. One in a shipped binary means a test build under the release name -- an open
 * debugging port lets every local process drive the window's IPC, and the registry hook lets
 * whoever sets the environment choose which signatures are trusted. A linker writes string
 * literals as bytes, narrow or wide, so each marker is looked for both ways.
 *
 * The registry marker is only exact once registry_trust.rs guards its override with `#[cfg]` rather
 * than `cfg!`: under `cfg!` the names are in the source of every build and survive if the optimiser
 * keeps them. A marker that fires on a clean build is that guard to fix, never a marker to drop.
 */
const BUILD_MARKERS = [
  { text: "yavin-build-flavor=test", what: "the test build flavour" },
  { text: "remote-debugging-port", what: "a remote debugging port argument" },
  { text: "YAVIN_TEST_REGISTRY", what: "the test-registry environment hook" },
  { text: "com.yavin.ide.e2e", what: "the end-to-end test identifier" },
];

/**
 * Test-build markers in the bytes of `path` (a binary or an installer). Returns one problem per
 * marker found. An installer keeps its payload compressed, so a hit there is a bonus and a miss
 * proves nothing: the binary scan is the one that counts.
 */
export function markerProblems(path) {
  const bytes = readFileSync(path);
  const problems = [];
  for (const { text, what } of BUILD_MARKERS)
    if (bytes.includes(Buffer.from(text, "latin1")) || bytes.includes(Buffer.from(text, "utf16le")))
      problems.push(`${basename(path)} contains ${what}: that is a test build, not a release.`);
  return problems;
}

/** The flavour a shipped build must carry, spelled as the linked bytes spell it. */
const PRODUCTION_MARKER = "yavin-build-flavor=production";

/**
 * Whether a binary's bytes claim the production flavour, and the problem if they do not (REL-6.2).
 *
 * `markerProblems` above refuses the *test* marker, which is not the same requirement. A binary
 * with no flavour marker at all -- built from a tree where `build.rs` did not run, or linked in a
 * way that dropped the static, or simply not this product -- passed every check the validator
 * made. Refusing what is known to be wrong is not the same as requiring what must be right, and a
 * release gate has to do the second.
 *
 * Narrow and wide, like the marker scan, because a linker writes string literals either way.
 *
 * Returns `{ problems, flavour }`; `flavour` is `"production"`, `"test"` or `null`, for the note
 * the caller prints.
 */
export function flavourProblems(path, bytes = readFileSync(path)) {
  const has = (text) =>
    bytes.includes(Buffer.from(text, "latin1")) || bytes.includes(Buffer.from(text, "utf16le"));
  if (has(PRODUCTION_MARKER)) return { problems: [], flavour: "production" };
  if (has("yavin-build-flavor=test")) return { problems: [], flavour: "test" };
  return {
    // No problem is reported about the test flavour here: `markerProblems` already says that, and
    // saying it twice in different words reads as two faults.
    flavour: null,
    problems: [
      `${basename(path)} carries no build-flavour marker, so it cannot be shown to be a ` +
        `production build. The marker is the \`#[used]\` static in src-tauri/src/lib.rs, whose ` +
        `value src-tauri/build.rs derives from the features cargo was given -- a build where ` +
        `neither ran, or that is not this product, looks exactly like this.`,
    ],
  };
}

/**
 * A Tauri configuration as `tauri build --config <file>` leaves it: the overlay's value wins, key
 * by key, so what is judged is the configuration the build ran with rather than the production one
 * sitting beside it.
 */
export function mergeConfig(base, overlay) {
  const plain = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
  if (!plain(overlay)) return overlay;
  const merged = plain(base) ? { ...base } : {};
  for (const [key, value] of Object.entries(overlay)) merged[key] = mergeConfig(merged[key], value);
  return merged;
}

/**
 * Bundle resources (tauri.conf.json `bundle.resources`) that must exist on disk before packaging,
 * resolved under `src-tauri`. A glob (`dir/*`) is satisfied by the directory holding at least one
 * non-placeholder file, so a build never silently ships an empty resource folder. Returns the list
 * of problems (missing or empty resources).
 */
export function missingResources(tauriConf, tauriDir, platform = process.platform) {
  const problems = [];
  const hostBin = platform === "win32" ? "yavin-extension-host.exe" : "yavin-extension-host";
  for (const entry of tauriConf.bundle?.resources ?? []) {
    if (entry.endsWith("/*")) {
      const dir = join(tauriDir, entry.slice(0, -2));
      // The extension host is built by scripts/build-extension-host.mjs into this folder; the
      // README placeholder alone is not a packaged host.
      const real = existsSync(dir)
        ? readdirSync(dir).filter((f) => f !== "README.md" && !f.startsWith("."))
        : [];
      if (entry.includes("extension-host") && !real.includes(hostBin))
        problems.push(
          `the extension host (${hostBin}) is not built into ${entry.slice(0, -2)} -- run scripts/build-extension-host.mjs --release.`,
        );
      else if (!real.length) problems.push(`${entry} has no packaged file.`);
    } else {
      const path = join(tauriDir, entry);
      if (!existsSync(path)) problems.push(`the bundle resource ${entry} is missing (${path}).`);
    }
  }
  return problems;
}

/**
 * REL-9.3: the third-party notices, which have to be present, non-trivial, and no older than
 * either lockfile.
 *
 * The staleness part is the point. `missingResources` already refuses a missing or empty file, but
 * a notices file is the one bundled resource that can be *present and wrong*: it is generated from
 * `Cargo.lock` and `package-lock.json`, so a dependency added after it was written leaves a file
 * that still looks fine and no longer names everything the installer carries. Comparing its
 * modification time against both lockfiles catches that, and is the reason the file is generated
 * rather than committed.
 *
 * A size floor as well as existence: this file runs to hundreds of kilobytes for this dependency
 * tree, and anything under a few kilobytes is a generator that failed part way rather than a
 * licence set that is genuinely small.
 *
 * `stat` is injected so the test can state times without touching the clock.
 */
export function noticesProblems(tauriDir, appDir, stat = statSync) {
  const notices = join(tauriDir, "resources", "notices", "THIRD_PARTY_NOTICES.txt");
  let own;
  try {
    own = stat(notices);
  } catch {
    return [`the third-party notices are missing (${notices}) -- run node scripts/notices.mjs.`];
  }
  const problems = [];
  if (own.size < MIN_NOTICES_BYTES)
    problems.push(
      `the third-party notices are ${own.size} bytes, under the ${MIN_NOTICES_BYTES} expected -- ` +
        `the generator did not finish. Run node scripts/notices.mjs.`,
    );
  for (const lock of [join(tauriDir, "Cargo.lock"), join(appDir, "package-lock.json")]) {
    let lockStat;
    try {
      lockStat = stat(lock);
    } catch {
      problems.push(`${lock} does not exist, so the notices cannot be shown to be current.`);
      continue;
    }
    if (lockStat.mtimeMs > own.mtimeMs)
      problems.push(
        `${basename(lock)} changed after the third-party notices were generated -- ` +
          `run node scripts/notices.mjs.`,
      );
  }
  return problems;
}

/**
 * The floor for the notices file's size. Yavin's is around 650 KB; 4 KB is low enough that a
 * genuine shrink in the dependency tree would not trip it and high enough to catch a generator
 * that wrote only its header.
 */
export const MIN_NOTICES_BYTES = 4096;

/**
 * Secret/credential markers that must never reach the shipped frontend or production config. These
 * are leak shapes (a private key block, a registry key from the environment, a bearer/token
 * literal), not a password dictionary -- the aim is to catch an accidental commit, not to audit
 * cryptography. Returns one problem per file that matches.
 */
const SECRET_MARKERS = [
  { re: /-----BEGIN (?:RSA |EC |OPENSSH |PGP )?PRIVATE KEY-----/, what: "a private key" },
  { re: /YAVIN_TEST_REGISTRY/, what: "the test-registry environment hook" },
  { re: /com\.yavin\.ide\.e2e/, what: "the end-to-end test identifier" },
  { re: /xox[baprs]-[0-9A-Za-z-]{10,}/, what: "a Slack token" },
  { re: /AKIA[0-9A-Z]{16}/, what: "an AWS access key id" },
  { re: /ghp_[0-9A-Za-z]{36}/, what: "a GitHub token" },
];

/** Text files directly under `dir` (recursively) that a scan should read; binaries are skipped. */
function textFiles(dir, out = []) {
  if (!existsSync(dir)) return out;
  for (const name of readdirSync(dir)) {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) textFiles(path, out);
    else if (/\.(js|mjs|cjs|css|html|json|map|svg|txt)$/.test(name)) out.push(path);
  }
  return out;
}

/** Secret markers found across the given files. Returns one problem per (file, marker). */
export function scanForSecrets(files) {
  const problems = [];
  for (const file of files) {
    let text;
    try {
      text = readFileSync(file, "utf8");
    } catch {
      continue;
    }
    for (const { re, what } of SECRET_MARKERS)
      if (re.test(text)) problems.push(`${file} contains ${what}.`);
  }
  return problems;
}

/**
 * The window's test hooks, as they appear in a bundle that carries them (#709).
 *
 * These are `window` properties the UI suite reaches for. They used to be gated on
 * `import.meta.env.DEV`, so no build could have them and nothing needed checking; the suite now
 * runs against the built application, which means a build *can* be made with them -- anything
 * built with `VITE_TEST_HOOKS=1`. That build must never be the one that ships.
 *
 * They are not equally harmful (reading the language servers' state is not the same as setting
 * the workspace roots), and the check does not grade them. Any one of them in a release bundle
 * means the release was built with the flag, and that is the fault.
 */
const TEST_HOOK_MARKERS = [
  { text: "__yavinPropose", what: "the proposal test hook" },
  { text: "__yavinSetRoots", what: "the multiple-roots test hook" },
  { text: "__yavinLsp", what: "the language-server test hook" },
  { text: "__yavinWorkspaces", what: "the workspace-lifecycle test hook" },
  { text: "__yavinFlushSession", what: "the session-flush test hook" },
  { text: "__yavinEditor", what: "the editor test hook" },
  { text: "__yavinThemes", what: "the theme-list test hook" },
];

/**
 * Test hooks in the built web assets (#709). One problem per hook found, per file.
 *
 * A plain substring search, not a regular expression: these are property names a minifier keeps
 * verbatim because they are reached from outside the bundle, which is what makes them findable
 * and what makes them a problem.
 *
 * Verified both ways before this check was written: a build with no flag contains none of the
 * six, and `VITE_TEST_HOOKS=1` puts all six in. So a clean release passes without anything being
 * excluded, and a flagged one cannot pass at all.
 */
export function testHookProblems(files) {
  const problems = [];
  for (const file of files) {
    let text;
    try {
      text = readFileSync(file, "utf8");
    } catch {
      continue;
    }
    for (const { text: marker, what } of TEST_HOOK_MARKERS)
      if (text.includes(marker))
        problems.push(
          `${file} contains ${what} (${marker}): that is a VITE_TEST_HOOKS build, not a release.`,
        );
  }
  return problems;
}

/** A built installer's problems (name, size), plus its SHA-256 and size for the record. */
export function validateInstaller(
  path,
  version,
  { minBytes = 5e6, maxBytes = 500e6, productName = PRODUCT_NAME } = {},
) {
  const problems = [];
  const name = basename(path);
  const expected = expectedInstallerName(version, productName);
  if (name !== expected)
    problems.push(`the installer is "${name}", not the expected "${expected}" (version + x64).`);
  const size = statSync(path).size;
  if (size < minBytes)
    problems.push(`the installer is ${size} bytes: implausibly small for a packaged app.`);
  if (size > maxBytes)
    problems.push(`the installer is ${size} bytes: larger than the ${maxBytes}-byte ceiling.`);
  const sha256 = createHash("sha256").update(readFileSync(path)).digest("hex").toUpperCase();
  return { problems, size, sha256 };
}

/** The installer Tauri built for this version under the given bundle folder, or null. */
export function locateInstaller(bundleDir, version, productName = PRODUCT_NAME) {
  if (!existsSync(bundleDir)) return null;
  const name = expectedInstallerName(version, productName);
  return readdirSync(bundleDir).includes(name) ? join(bundleDir, name) : null;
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
  const tauriDir = join(app, "src-tauri");
  const base = JSON.parse(readFileSync(join(tauriDir, "tauri.conf.json"), "utf8"));
  // What the build ran with: tauri.conf.json, plus any `--config` overlay the same way Tauri
  // merges it. Judging the production file while another config was packaged is how a test build
  // passes every gate.
  const overlay = argument(process.argv, "--config");
  const tauriConf = overlay
    ? mergeConfig(base, JSON.parse(readFileSync(resolve(app, overlay), "utf8")))
    : base;
  const version = tauriConf.version;
  const productName = tauriConf.productName ?? PRODUCT_NAME;
  const problems = [];
  const notes = [];
  if (overlay)
    notes.push(`judging ${overlay} merged over tauri.conf.json (product "${productName}").`);

  // 1. Version + production-config rules (reused from release-version.mjs, one source of truth).
  // The against-released-tags comparison stays in release-version.mjs (it owns git); here we gate
  // the shape and the production-vs-test config of exactly what is about to be packaged.
  if (!parseVersion(version)) problems.push(`"${version}" is not an installer version.`);
  problems.push(
    ...productionProblems(tauriConf, readFileSync(join(tauriDir, "Cargo.toml"), "utf8")),
  );

  // 2. Required bundle resources present (missing ones fail the build, not the user), and the
  // third-party notices current for both lockfiles (REL-9.3) -- a resource that can be present and
  // out of date, which existence alone would not catch.
  //
  // `--unpackaged` skips exactly this section (REL-5): the extension host binary and the notices
  // are produced by the packaging steps, so on a pull request they are legitimately absent and
  // their absence says nothing about the change. Every other check here needs no bundle and so
  // still runs -- which is the point of the flag rather than skipping the whole script.
  const unpackaged = process.argv.includes("--unpackaged");
  if (unpackaged) {
    notes.push("--unpackaged: not judging bundle resources or the notices, which packaging makes.");
  } else {
    problems.push(...missingResources(tauriConf, tauriDir));
    problems.push(...noticesProblems(tauriDir, app));
  }

  // 3. No secret leaked into the shipped frontend (dist/) or the production config.
  const dist = join(app, "dist");
  if (existsSync(dist)) {
    const built = textFiles(dist);
    problems.push(...scanForSecrets(built));
    // #709: and no test hook, now that the UI suite runs against a build that has them.
    problems.push(...testHookProblems(built));
  } else notes.push("dist/ is absent: run the frontend build before a full artifact validation.");
  problems.push(...scanForSecrets([join(tauriDir, "tauri.conf.json")]));

  const releaseDir = join(process.env.CARGO_TARGET_DIR ?? join(tauriDir, "target"), "release");

  // 4. The built binary's own bytes, if asked for: a config and a feature list can say anything,
  // the linked executable cannot.
  const binary = argument(process.argv, "--binary");
  if (binary) {
    const path = binary === "auto" ? join(releaseDir, MAIN_BINARY) : resolve(binary);
    if (existsSync(path)) {
      const bytes = readFileSync(path);
      problems.push(...markerProblems(path));
      // REL-6.2: and it must positively say it is a production build. Only on this path -- an
      // installer keeps its payload compressed, so neither a hit nor a miss inside one means
      // anything, exactly as the comment on `markerProblems` says.
      const { problems: flavour, flavour: found } = flavourProblems(path, bytes);
      problems.push(...flavour);
      notes.push(
        `scanned ${basename(path)} (${(statSync(path).size / 1e6).toFixed(1)} MB) for ` +
          `test-build markers; build flavour ${found ?? "absent"}.`,
      );
    } else problems.push(`the binary ${path} does not exist -- build first.`);
  }

  // 5. The built installer, if asked for.
  const installer = argument(process.argv, "--installer");
  if (installer) {
    let path = installer !== "auto" ? resolve(installer) : null;
    if (!path) {
      const bundleDir = join(releaseDir, "bundle", "msi");
      path = locateInstaller(bundleDir, version, productName);
      if (!path)
        problems.push(
          `no ${expectedInstallerName(version, productName)} under ${bundleDir} -- build first.`,
        );
    }
    if (path && existsSync(path)) {
      // REL-6.2: the explicit path is held to the same name as the located one. `--installer auto`
      // finds a file *by* the expected name, so it cannot be the wrong file; `--installer <path>`
      // took whatever it was given, and a release run that was pointed at last month's MSI, or at
      // another product's, reported its size and SHA-256 without comment.
      if (installer !== "auto") {
        const expected = expectedInstallerName(version, productName);
        if (basename(path) !== expected)
          problems.push(
            `the installer ${basename(path)} is not ${expected}: --installer was given a path ` +
              `that does not match this build's product name and version.`,
          );
      }
      const {
        problems: installerProblems,
        size,
        sha256,
      } = validateInstaller(path, version, { productName });
      problems.push(...installerProblems, ...markerProblems(path));
      notes.push(`installer ${basename(path)}: ${(size / 1e6).toFixed(1)} MB, SHA-256 ${sha256}.`);
    } else if (path) {
      problems.push(`the installer ${path} does not exist.`);
    }
  }

  for (const note of notes) console.log(`note: ${note}`);
  if (problems.length) {
    for (const problem of problems) console.error(`validate: ${problem}`);
    process.exit(1);
  }
  console.log(`artifact validation passed for version ${version}.`);
}
