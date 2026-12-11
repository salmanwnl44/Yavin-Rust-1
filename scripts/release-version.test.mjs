import assert from "node:assert/strict";
import test from "node:test";
import { check, parseVersion, releaseTags } from "./release-version.mjs";

test("EXT-24 an installer version is MAJOR.MINOR.PATCH, numbers only, within Windows Installer's limits", () => {
  assert.deepEqual(parseVersion("2.2.0"), [2, 2, 0]);
  for (const bad of [
    "2.2",
    "2.2.0-rc.1",
    "v2.2.0",
    "256.0.0",
    "1.256.0",
    "1.0.65536",
    "02.x.0",
    "",
  ])
    assert.equal(parseVersion(bad), null, bad);
  assert.deepEqual(
    releaseTags(["v2.1.0", "nightly", "v2.0", "v3.0.0-rc1"]).map((t) => t.tag),
    ["v2.1.0"],
  );
});

test("EXT-24 every build: never below a released version; still the released one is said", () => {
  assert.deepEqual(check("2.2.0", ["v2.1.0"]), { problems: [], notes: [] });
  assert.match(check("2.0.0", ["v2.1.0"]).problems[0], /below the released v2\.1\.0/);
  assert.match(check("2.1.0", ["v2.1.0"]).notes[0], /raise the version before the next release/);
  assert.equal(check("2.1.0", ["v2.1.0"]).problems.length, 0);
  assert.match(check("2.2.0-rc.1", []).problems[0], /not an installer version/);
});

test("EXT-24 a release: the tag is v<version>, and the version is above every other release", () => {
  assert.deepEqual(check("2.2.0", ["v2.1.0", "v2.2.0"], "v2.2.0").problems, []);
  assert.match(
    check("2.2.0", ["v2.1.0"], "v2.2.1").problems.join(" "),
    /tag v2\.2\.1 is not v2\.2\.0/,
  );
  // Re-releasing a version under another tag, or below one already out.
  assert.match(
    check("2.1.0", ["v2.1.0", "v2.1.0-again"], "v2.1.0-again").problems.join(" "),
    /already released as v2\.1\.0/,
  );
  assert.match(
    check("2.0.5", ["v2.1.0", "v2.0.5"], "v2.0.5").problems.join(" "),
    /below the released v2\.1\.0/,
  );
});

test("EXT-24 the window's code spells the version out nowhere: it reads it from appVersion.ts", async () => {
  const { hardcoded } = await import("./release-version.mjs");
  const { mkdtempSync, rmSync, writeFileSync } = await import("node:fs");
  const { join } = await import("node:path");
  const { tmpdir } = await import("node:os");
  const dir = mkdtempSync(join(tmpdir(), "yavin-version-"));
  try {
    const files = ["title.tsx", "lsp.ts", "other.ts"].map((name) => join(dir, name));
    writeFileSync(files[0], "<span>v2.2.0</span>");
    writeFileSync(files[1], 'clientInfo: { version: "2.2.0" }');
    writeFileSync(files[2], 'const api = "^2.0.0"; const read = APP_VERSION;');
    assert.deepEqual(hardcoded("2.2.0", files), files.slice(0, 2));
  } finally {
    // REL-5.6: on the way out however the test ended, not on its last line.
    rmSync(dir, { recursive: true, force: true });
  }
});

test("native code never takes the product version from the crate", async () => {
  const { crateVersioned } = await import("./release-version.mjs");
  const { mkdtempSync, rmSync, writeFileSync } = await import("node:fs");
  const { join } = await import("node:path");
  const { tmpdir } = await import("node:os");
  const dir = mkdtempSync(join(tmpdir(), "yavin-version-"));
  try {
    const files = ["agent.rs", "report.rs"].map((name) => join(dir, name));
    writeFileSync(files[0], 'user_agent(concat!("Yavin/", env!("CARGO_PKG_VERSION")))');
    writeFileSync(files[1], 'render(env!("YAVIN_VERSION"))');
    assert.deepEqual(crateVersioned(files), [files[0]]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("EXT-24 the production configuration has nothing only a test build may have", async () => {
  const { productionProblems } = await import("./release-version.mjs");
  const window = { title: "Yavin IDE" };
  const conf = (extra = {}, id = "com.yavin.ide") => ({
    identifier: id,
    app: { windows: [{ ...window, ...extra }] },
  });
  assert.deepEqual(productionProblems(conf(), "[features]\ntest-registry = []\n"), []);
  assert.match(
    productionProblems(conf({ additionalBrowserArgs: "--remote-debugging-port=9339" }), "").join(),
    /remote debugging port/,
  );
  assert.match(
    productionProblems(
      conf(),
      '[features]\ndefault = ["test-registry"]\ntest-registry = []\n',
    ).join(),
    /test-registry by default/,
  );
  assert.match(
    productionProblems(conf({}, "com.yavin.ide.e2e"), "").join(),
    /identifier is com\.yavin\.ide\.e2e/,
  );
});

test("a build that turns a test-only feature on needs a configuration of its own", async () => {
  const { testFeatureProblems } = await import("./release-version.mjs");
  // A release step: the production configuration, no extra features.
  assert.deepEqual(
    testFeatureProblems("ci.yml", "      - run: npx tauri build --bundles msi\n"),
    [],
  );
  // The same step with a test feature: its installer would carry the production name.
  for (const feature of ["test-registry", "c2-test-profiles"])
    assert.match(
      testFeatureProblems("ci.yml", `      - run: npx tauri build --features ${feature}\n`).join(),
      new RegExp(feature),
      feature,
    );
  // The end-to-end build is allowed it: its own configuration gives it its own name.
  assert.deepEqual(
    testFeatureProblems(
      "e2e.mjs",
      'run("npx", ["tauri", "build", "--config", "src-tauri/tauri.e2e.conf.json", "--features", "test-registry"]);\n',
    ),
    [],
  );
  // One step's configuration never covers another step's features.
  assert.match(
    testFeatureProblems(
      "ci.yml",
      "      - run: npx tauri build --config src-tauri/tauri.e2e.conf.json\n" +
        "      - run: npx tauri build --features c2-test-profiles\n",
    ).join(),
    /c2-test-profiles/,
  );
});

test("the production configuration turns no test-only feature on, whichever way it is named", async () => {
  const { productionProblems } = await import("./release-version.mjs");
  const conf = (build) => ({ identifier: "com.yavin.ide", build });
  assert.deepEqual(productionProblems(conf(), ""), []);
  assert.match(
    productionProblems(conf({ features: ["test-registry"] }), "").join(),
    /test-registry/,
  );
  assert.match(
    productionProblems(conf(), 'default = ["c2-test-profiles"]\n').join(),
    /c2-test-profiles/,
  );
});
