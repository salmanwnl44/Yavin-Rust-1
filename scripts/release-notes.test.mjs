// Tests for the pure helpers in release-notes.mjs (REL-6.1). No network, no release, no git: the
// publish job itself can only be exercised by a real tag, so what is testable here is exactly the
// part that decides what gets attached and what the notes say about it.
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, writeFileSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  CHECKSUMS_NAME,
  NSIS_RELEASE,
  checksumsText,
  parseChecksums,
  checksumEntries,
  assetProblems,
  tagProblems,
  publishProblems,
  releaseNotes,
} from "./release-notes.mjs";
import { expectedInstallerName } from "./validate-artifact.mjs";

const MSI = expectedInstallerName("2.2.2");
const DIGEST = "A".repeat(64);

test("the checksums file is one line per asset and survives a round trip", () => {
  const entries = [
    { name: MSI, sha256: DIGEST },
    { name: "notes.md", sha256: "B".repeat(64) },
  ];
  const text = checksumsText(entries);
  // Two spaces between digest and name, as the usual sha256sum text format: the installer's name
  // contains a space, so the separator has to be unambiguous.
  assert.equal(text.split("\n")[0], `${DIGEST}  ${MSI}`);
  assert.ok(text.endsWith("\n"));
  assert.deepEqual(parseChecksums(text), entries);
});

test("a digest in the checksums file is the file's real SHA-256", () => {
  const dir = mkdtempSync(join(tmpdir(), "yavin-notes-"));
  try {
    writeFileSync(join(dir, MSI), "hello");
    const [entry] = checksumEntries(dir, [MSI]);
    assert.equal(entry.name, MSI);
    // SHA-256 of "hello", the published test vector.
    assert.equal(entry.sha256, "2CF24DBA5FB0A30E26E83B2AC5B9E29E1B161E5C1FA7425E73043362938B9824");
    assert.equal(entry.size, 5);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("the expected MSI, and only it, is a publishable asset set", () => {
  assert.deepEqual(assetProblems([MSI], "2.2.2"), []);
  // A re-run of the job finds its own output already there; that is not a problem.
  assert.deepEqual(assetProblems([MSI, CHECKSUMS_NAME, "RELEASE_DRAFT_NOTES.md"], "2.2.2"), []);
});

test("an NSIS installer in the artifact is refused, not quietly published", () => {
  const problems = assetProblems([MSI, "Yavin IDE_2.2.2_x64-setup.exe"], "2.2.2");
  assert.equal(problems.length, 1);
  assert.match(problems[0], /setup\.exe/);
  assert.match(problems[0], /MSI only/i);
});

test("a missing or misnamed installer stops the publish", () => {
  assert.match(assetProblems([], "2.2.2").join(" "), /no .*\.msi/i);
  const wrong = assetProblems(["Yavin IDE_2.2.1_x64_en-US.msi"], "2.2.2");
  assert.match(wrong.join(" "), /2\.2\.2/);
  const extra = assetProblems([MSI, "yavin-ide.pdb"], "2.2.2");
  assert.match(extra.join(" "), /yavin-ide\.pdb/);
});

test("the tag has to be exactly v<version>", () => {
  assert.deepEqual(tagProblems("v2.2.2", "2.2.2"), []);
  assert.match(tagProblems("v2.2.3", "2.2.2").join(" "), /v2\.2\.2/);
  assert.match(tagProblems("2.2.2", "2.2.2").join(" "), /v2\.2\.2/);
});

test("the bytes about to be published are judged, not just their name", () => {
  const dir = mkdtempSync(join(tmpdir(), "yavin-publish-"));
  try {
    // An installer that survived the upload and download but is not a packaged app any more.
    writeFileSync(join(dir, MSI), "truncated");
    assert.match(publishProblems(dir, [MSI], "v2.2.2", "2.2.2").join(" "), /implausibly small/);
    // A test build under the release name is refused here too, not only before the upload.
    writeFileSync(join(dir, MSI), `${"x".repeat(6e6)}yavin-build-flavor=test`);
    assert.match(publishProblems(dir, [MSI], "v2.2.2", "2.2.2").join(" "), /test build/);
    // The tag and the asset set are judged first: a bad tag never reaches the file at all.
    writeFileSync(join(dir, MSI), "truncated");
    assert.deepEqual(publishProblems(dir, [MSI], "v9.9.9", "2.2.2"), [
      'the tag is "v9.9.9", not the version\'s own "v2.2.2".',
    ]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

const notes = () =>
  releaseNotes({
    tag: "v2.2.2",
    version: "2.2.2",
    commit: "0123456789abcdef0123456789abcdef01234567",
    repository: "owner/repo",
    runUrl: "https://example.invalid/run/1",
    assets: [{ name: MSI, size: 11_600_000, sha256: DIGEST }],
  });

test("the notes carry the asset, its size and the digest from the checksums file", () => {
  const text = notes();
  assert.ok(text.includes(MSI));
  assert.ok(text.includes(DIGEST));
  assert.match(text, /11\.6 MB/);
  // The digest a reader compares against is the one in the attached file, not a retyped copy.
  assert.ok(text.includes(CHECKSUMS_NAME));
  assert.match(text, /copied from/i);
});

test("the notes say the release is MSI only and how an NSIS install upgrades", () => {
  const text = notes();
  assert.match(text, /MSI only/i);
  assert.ok(text.includes(`${NSIS_RELEASE} \`-setup.exe\``));
  assert.match(text, /install the MSI/i);
});

test("the notes do not claim the installer is signed", () => {
  const text = notes();
  assert.match(text, /not code-signed/i);
  assert.match(text, /SmartScreen/);
});

test("the notes tie the build to this commit and run, and leave the summary to a human", () => {
  const text = notes();
  assert.ok(text.includes("0123456789abcdef0123456789abcdef01234567"));
  assert.ok(text.includes("https://example.invalid/run/1"));
  assert.ok(text.includes("owner/repo"));
  assert.match(text, /draft/i);
  // Nothing generated can summarise a release; the draft says so instead of pretending.
  assert.match(notes(), /What's changed/);
  assert.match(
    releaseNotes({
      tag: "v2.2.2",
      version: "2.2.2",
      commit: "0".repeat(40),
      repository: "owner/repo",
      runUrl: "https://example.invalid/run/1",
      assets: [{ name: MSI, size: 11_600_000, sha256: DIGEST }],
      changes: "- a thing changed\n",
    }),
    /- a thing changed/,
  );
});

test("the workflow downloads exactly the artifact the installer job uploads", () => {
  // The publish job reaches for the installer by name across a job boundary, so a rename in one
  // place and not the other is a release that publishes nothing. Checked as text, since the
  // repository has no YAML parser.
  const text = readFileSync(new URL("../.github/workflows/ci.yml", import.meta.url), "utf8");
  const names = [...text.matchAll(/name: (yavin-ide-installer-\S+)/g)].map((m) => m[1]);
  assert.equal(names.length, 2, "one upload in `installer`, one download in `publish`");
  assert.equal(names[0], names[1]);
});
