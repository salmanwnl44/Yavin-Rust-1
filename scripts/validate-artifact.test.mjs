// Tests for the pure helpers in validate-artifact.mjs (WS23). No build, no network, no disk writes
// beyond a throwaway temp tree; deterministic so it runs in `npm test` on CI.
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { readFileSync } from "node:fs";
import {
  expectedInstallerName,
  missingResources,
  scanForSecrets,
  testHookProblems,
  validateInstaller,
  locateInstaller,
  markerProblems,
  flavourProblems,
  mergeConfig,
  noticesProblems,
  MIN_NOTICES_BYTES,
} from "./validate-artifact.mjs";
import { productionProblems } from "./release-version.mjs";

test("expectedInstallerName encodes version and x64", () => {
  assert.equal(expectedInstallerName("2.2.0"), "Yavin IDE_2.2.0_x64_en-US.msi");
  assert.equal(
    expectedInstallerName("2.2.0", "Yavin IDE E2E"),
    "Yavin IDE E2E_2.2.0_x64_en-US.msi",
  );
});

test("the end-to-end installer cannot be taken for the one that ships", () => {
  const conf = (name) => JSON.parse(readFileSync(new URL(name, import.meta.url), "utf8"));
  const production = conf("../src-tauri/tauri.conf.json");
  const e2e = mergeConfig(production, conf("../src-tauri/tauri.e2e.conf.json"));
  assert.notEqual(production.productName, e2e.productName);
  assert.notEqual(
    expectedInstallerName(production.version, production.productName),
    expectedInstallerName(e2e.version, e2e.productName),
  );
  assert.ok(e2e.mainBinaryName && e2e.mainBinaryName !== production.mainBinaryName);
});

test("the bundle the configuration asks for is the one the release builds", () => {
  const conf = (name) => JSON.parse(readFileSync(new URL(name, import.meta.url), "utf8"));
  const production = conf("../src-tauri/tauri.conf.json");
  const e2e = mergeConfig(production, conf("../src-tauri/tauri.e2e.conf.json"));
  // Windows is the supported platform and an MSI is what ships: the validator looks for one,
  // the release job builds one, and the configuration says so rather than "all", which would
  // name bundle kinds nothing here produces or checks.
  assert.deepEqual(production.bundle.targets, ["msi"]);
  assert.deepEqual(e2e.bundle.targets, ["msi"]);
  const ci = readFileSync(new URL("../.github/workflows/ci.yml", import.meta.url), "utf8");
  assert.ok(
    ci.includes("tauri build --bundles msi"),
    "the release job builds the bundle the configuration names",
  );
});

test("missingResources flags an absent file, an empty glob folder, and a host that is only the placeholder", () => {
  const dir = mkdtempSync(join(tmpdir(), "yavin-res-"));
  try {
    const conf = {
      bundle: {
        resources: [
          "resources/search/rg.exe",
          "resources/search/VERSION.txt",
          "resources/extension-host/*",
        ],
      },
    };
    // Nothing on disk yet.
    let problems = missingResources(conf, dir, "win32");
    assert.ok(problems.some((p) => p.includes("rg.exe")));
    assert.ok(problems.some((p) => p.includes("VERSION.txt")));
    assert.ok(problems.some((p) => p.includes("extension host")));

    // Create the two plain files and only the README placeholder for the host → host still missing.
    mkdirSync(join(dir, "resources/search"), { recursive: true });
    writeFileSync(join(dir, "resources/search/rg.exe"), "x");
    writeFileSync(join(dir, "resources/search/VERSION.txt"), "15.2.0");
    mkdirSync(join(dir, "resources/extension-host"), { recursive: true });
    writeFileSync(join(dir, "resources/extension-host/README.md"), "placeholder");
    problems = missingResources(conf, dir, "win32");
    assert.equal(problems.length, 1);
    assert.ok(problems[0].includes("extension host"));

    // Add the real host binary → clean.
    writeFileSync(join(dir, "resources/extension-host/yavin-extension-host.exe"), "MZ");
    assert.deepEqual(missingResources(conf, dir, "win32"), []);

    // The non-Windows host name differs.
    const unixProblems = missingResources(conf, dir, "linux");
    assert.ok(unixProblems.some((p) => p.includes("yavin-extension-host")));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("scanForSecrets catches a private key, the test-registry hook, and the e2e identifier; passes clean files", () => {
  const dir = mkdtempSync(join(tmpdir(), "yavin-sec-"));
  try {
    const key = join(dir, "leak.js");
    writeFileSync(
      key,
      "const k = `-----BEGIN PRIVATE KEY-----\\nAAA\\n-----END PRIVATE KEY-----`;",
    );
    const reg = join(dir, "reg.js");
    writeFileSync(reg, "fetch(process.env.YAVIN_TEST_REGISTRY)");
    const e2e = join(dir, "id.json");
    writeFileSync(e2e, '{"identifier":"com.yavin.ide.e2e"}');
    const clean = join(dir, "ok.js");
    writeFileSync(clean, "export const APP_VERSION = '2.2.0';");

    const problems = scanForSecrets([key, reg, e2e, clean]);
    assert.equal(problems.length, 3);
    assert.ok(problems.some((p) => p.includes("private key")));
    assert.ok(problems.some((p) => p.includes("test-registry")));
    assert.ok(problems.some((p) => p.includes("end-to-end test identifier")));
    assert.ok(!problems.some((p) => p.includes("ok.js")));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("testHookProblems refuses a bundle built with VITE_TEST_HOOKS and passes a release one", () => {
  const dir = mkdtempSync(join(tmpdir(), "yavin-hooks-"));
  try {
    // What a `VITE_TEST_HOOKS=1` bundle actually looks like: the property names survive
    // minification, because they are reached from outside the bundle.
    const flagged = join(dir, "index-abc123.js");
    writeFileSync(flagged, "const w=window;w.__yavinPropose=async(a,b)=>{};w.__yavinLsp=l;");
    const alsoFlagged = join(dir, "CodeEditor-def456.js");
    writeFileSync(alsoFlagged, "window.__yavinEditor=e;");
    // And a release bundle, where the branch is dead code and the names are gone. Mentioning
    // "yavin" is not the test -- the hook names are.
    const release = join(dir, "index-999999.js");
    writeFileSync(release, 'const v="2.2.1";window.yavinReady=!0;export{v};');

    const problems = testHookProblems([flagged, alsoFlagged, release]);
    assert.equal(problems.length, 3, problems.join("\n"));
    assert.ok(problems.some((p) => p.includes("__yavinPropose")));
    assert.ok(problems.some((p) => p.includes("__yavinLsp")));
    assert.ok(problems.some((p) => p.includes("__yavinEditor")));
    assert.ok(problems.every((p) => p.includes("VITE_TEST_HOOKS build, not a release")));
    assert.ok(
      !problems.some((p) => p.includes("index-999999.js")),
      "a release bundle is not refused",
    );
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("validateInstaller checks name and size and reports a SHA-256", () => {
  const dir = mkdtempSync(join(tmpdir(), "yavin-msi-"));
  try {
    const good = join(dir, "Yavin IDE_2.2.0_x64_en-US.msi");
    writeFileSync(good, Buffer.alloc(6_000_000, 7));
    const ok = validateInstaller(good, "2.2.0");
    assert.deepEqual(ok.problems, []);
    assert.equal(ok.size, 6_000_000);
    assert.match(ok.sha256, /^[0-9A-F]{64}$/);

    // Wrong name (version/arch) and too small.
    const bad = join(dir, "Yavin IDE_2.2.0_x86_en-US.msi");
    writeFileSync(bad, Buffer.alloc(10, 1));
    const res = validateInstaller(bad, "2.2.0");
    assert.ok(res.problems.some((p) => p.includes("expected")));
    assert.ok(res.problems.some((p) => p.includes("implausibly small")));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("locateInstaller finds the version's installer and ignores others", () => {
  const dir = mkdtempSync(join(tmpdir(), "yavin-loc-"));
  try {
    assert.equal(locateInstaller(join(dir, "nope"), "2.2.0"), null);
    writeFileSync(join(dir, "Yavin IDE_2.1.0_x64_en-US.msi"), "old");
    assert.equal(locateInstaller(dir, "2.2.0"), null);
    writeFileSync(join(dir, "Yavin IDE_2.2.0_x64_en-US.msi"), "new");
    assert.equal(locateInstaller(dir, "2.2.0"), join(dir, "Yavin IDE_2.2.0_x64_en-US.msi"));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("a binary built with a test-only feature or a debugging port is not shippable", () => {
  const dir = mkdtempSync(join(tmpdir(), "yavin-bin-"));
  try {
    // A real binary is bytes, not text, and Windows holds wide string literals: each fixture puts
    // the marker in a buffer the way a linker would, next to bytes that are not text at all.
    const fixture = (name, marker, encoding) => {
      const path = join(dir, name);
      writeFileSync(
        path,
        Buffer.concat([
          Buffer.from("MZ\u0000\u0000", "latin1"),
          Buffer.alloc(64, 0),
          Buffer.from(marker, encoding),
          Buffer.alloc(64, 0xff),
        ]),
      );
      return path;
    };

    const flavour = fixture("flavour.exe", "yavin-build-flavor=test", "latin1");
    assert.match(markerProblems(flavour).join(), /test build flavour/);

    const port = fixture("port.exe", "--remote-debugging-port=9339", "utf16le");
    assert.match(markerProblems(port).join(), /remote debugging port/);

    const hook = fixture("hook.exe", "YAVIN_TEST_REGISTRY_KEY", "latin1");
    assert.match(markerProblems(hook).join(), /test-registry/);

    const clean = fixture("clean.exe", "yavin-build-flavor=production", "latin1");
    assert.deepEqual(markerProblems(clean), []);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// REL-6.2: refusing the test marker is not the same requirement as demanding the production one.
// A binary with no flavour marker at all -- from a tree where `build.rs` did not run, or linked in
// a way that dropped the `#[used]` static, or simply not this product -- passed every check the
// validator made.
test("a binary must say it is a production build, not merely fail to say it is a test one", () => {
  const dir = mkdtempSync(join(tmpdir(), "yavin-flavour-"));
  try {
    const fixture = (name, marker, encoding) => {
      const path = join(dir, name);
      writeFileSync(
        path,
        Buffer.concat([
          Buffer.from("MZ\u0000\u0000", "latin1"),
          Buffer.alloc(64, 0),
          ...(marker === null ? [] : [Buffer.from(marker, encoding)]),
          Buffer.alloc(64, 0xff),
        ]),
      );
      return path;
    };

    const production = fixture("prod.exe", "yavin-build-flavor=production", "latin1");
    const judged = flavourProblems(production);
    assert.deepEqual(judged.problems, [], "the production marker is what the gate is looking for");
    assert.equal(judged.flavour, "production");

    // Wide as well as narrow: a Windows build holds its string literals as UTF-16, and a gate
    // that only looked one way would refuse every real release binary.
    const wide = fixture("prod-wide.exe", "yavin-build-flavor=production", "utf16le");
    assert.deepEqual(flavourProblems(wide).problems, []);
    assert.equal(flavourProblems(wide).flavour, "production");

    // The case this change is for.
    const none = fixture("unflavoured.exe", null);
    const missing = flavourProblems(none);
    assert.equal(missing.flavour, null);
    assert.equal(missing.problems.length, 1);
    assert.match(missing.problems[0], /no build-flavour marker/);
    // The message has to name the thing that carries the marker, or the reader has nowhere to go.
    assert.match(missing.problems[0], /src-tauri\/src\/lib\.rs/);
    assert.match(missing.problems[0], /src-tauri\/build\.rs/);

    // A test build is refused, but by `markerProblems` and only once: the two checks must not
    // both report the same binary, which reads as two separate faults.
    const test = fixture("test.exe", "yavin-build-flavor=test", "latin1");
    assert.match(markerProblems(test).join(), /test build flavour/);
    assert.deepEqual(
      flavourProblems(test).problems,
      [],
      "the test flavour is already reported by the marker scan; saying it twice reads as two bugs",
    );
    assert.equal(flavourProblems(test).flavour, "test", "but it is still reported in the note");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// REL-6.2: `--installer auto` finds a file by the expected name, so it cannot be the wrong file.
// `--installer <path>` took whatever it was given.
test("an installer given by path is held to the name the build would produce", () => {
  const name = expectedInstallerName("2.2.1", "Yavin IDE");
  assert.equal(name, "Yavin IDE_2.2.1_x64_en-US.msi");
  // The check the script makes is this comparison; the test pins the pieces it is made of, since
  // the script's own `main` is a process that exits rather than a function to call.
  assert.notEqual(
    "Yavin IDE_2.2.0_x64_en-US.msi",
    name,
    "last release's installer does not pass for this one",
  );
  assert.notEqual(
    expectedInstallerName("2.2.1", "Yavin IDE E2E"),
    name,
    "and neither does the end-to-end build's, which is the one most likely to be lying around",
  );
});

test("the configuration a build actually used is the one that is judged", () => {
  const base = {
    productName: "Yavin IDE",
    identifier: "com.yavin.ide",
    app: { windows: [{ title: "Yavin IDE" }] },
  };
  const overlay = {
    productName: "Yavin IDE E2E",
    identifier: "com.yavin.ide.e2e",
    app: {
      windows: [{ title: "Yavin IDE E2E", additionalBrowserArgs: "--remote-debugging-port=9339" }],
    },
  };
  assert.deepEqual(productionProblems(base, ""), []);
  const merged = mergeConfig(base, overlay);
  assert.equal(merged.identifier, "com.yavin.ide.e2e");
  const problems = productionProblems(merged, "").join();
  assert.match(problems, /identifier is com\.yavin\.ide\.e2e/);
  assert.match(problems, /remote debugging port/);
});

// REL-9.3: the third-party notices. A `stat` is injected rather than files written, because the
// rule is about modification *times* and a test that waited for the clock would be slow and flaky.
const stats = (table) => (path) => {
  const key = Object.keys(table).find((k) => path.replaceAll("\\", "/").endsWith(k));
  if (!key) throw Object.assign(new Error("ENOENT"), { code: "ENOENT" });
  return table[key];
};
const NOTICES = "resources/notices/THIRD_PARTY_NOTICES.txt";

test("notices newer than both lockfiles pass", () => {
  assert.deepEqual(
    noticesProblems(
      "src-tauri",
      ".",
      stats({
        [NOTICES]: { size: 650_000, mtimeMs: 300 },
        "src-tauri/Cargo.lock": { size: 1, mtimeMs: 200 },
        "package-lock.json": { size: 1, mtimeMs: 100 },
      }),
    ),
    [],
  );
});

test("a missing notices file is named, with the command that writes it", () => {
  const problems = noticesProblems("src-tauri", ".", stats({}));
  assert.equal(problems.length, 1);
  assert.match(problems[0], /third-party notices are missing/);
  assert.match(problems[0], /scripts\/notices\.mjs/);
});

test("a lockfile changed after the notices were generated fails, and says which", () => {
  const problems = noticesProblems(
    "src-tauri",
    ".",
    stats({
      [NOTICES]: { size: 650_000, mtimeMs: 100 },
      "src-tauri/Cargo.lock": { size: 1, mtimeMs: 500 },
      "package-lock.json": { size: 1, mtimeMs: 50 },
    }),
  );
  assert.equal(problems.length, 1, problems.join("; "));
  assert.match(problems[0], /Cargo\.lock changed after/);
  assert.ok(!problems[0].includes("package-lock"), "the untouched lockfile is not blamed");
});

test("both lockfiles newer than the notices are both reported", () => {
  const problems = noticesProblems(
    "src-tauri",
    ".",
    stats({
      [NOTICES]: { size: 650_000, mtimeMs: 10 },
      "src-tauri/Cargo.lock": { size: 1, mtimeMs: 20 },
      "package-lock.json": { size: 1, mtimeMs: 30 },
    }),
  );
  assert.equal(problems.length, 2, problems.join("; "));
});

test("a notices file the same age as a lockfile passes: equal is not stale", () => {
  // The generator reads the lockfile and writes the notices in the same second, so a strict
  // comparison here would fail every fresh generation on a filesystem with coarse timestamps.
  assert.deepEqual(
    noticesProblems(
      "src-tauri",
      ".",
      stats({
        [NOTICES]: { size: 650_000, mtimeMs: 100 },
        "src-tauri/Cargo.lock": { size: 1, mtimeMs: 100 },
        "package-lock.json": { size: 1, mtimeMs: 100 },
      }),
    ),
    [],
  );
});

test("a notices file too small to be real fails on its size, even when it is current", () => {
  const problems = noticesProblems(
    "src-tauri",
    ".",
    stats({
      [NOTICES]: { size: MIN_NOTICES_BYTES - 1, mtimeMs: 300 },
      "src-tauri/Cargo.lock": { size: 1, mtimeMs: 100 },
      "package-lock.json": { size: 1, mtimeMs: 100 },
    }),
  );
  assert.equal(problems.length, 1);
  assert.match(problems[0], /under the 4096 expected/);
});

test("a lockfile that does not exist is a problem, not a pass", () => {
  const problems = noticesProblems(
    "src-tauri",
    ".",
    stats({ [NOTICES]: { size: 650_000, mtimeMs: 300 } }),
  );
  assert.equal(problems.length, 2, problems.join("; "));
  for (const p of problems) assert.match(p, /cannot be shown to be current/);
});

test("the notices folder is a declared bundle resource, so packaging carries it", () => {
  const conf = JSON.parse(
    readFileSync(join(import.meta.dirname, "..", "src-tauri", "tauri.conf.json"), "utf8"),
  );
  // The folder, not the file. `tauri_build` checks every resource path at build time, so naming
  // the generated file directly panics `build.rs` wherever it has not been generated -- which is
  // a fresh clone and every Rust CI job. The glob plus a committed README satisfies the build;
  // `noticesProblems` is what refuses to ship a bundle without the real file. The arrangement
  // itself is pinned in scripts/notices.test.mjs.
  assert.ok(
    conf.bundle.resources.includes("resources/notices/*"),
    "the notices are generated and validated but not bundled",
  );
});
