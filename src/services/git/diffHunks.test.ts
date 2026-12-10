import assert from "node:assert/strict";
import test from "node:test";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { buildPatch, parseUnifiedDiff } from "./diffHunks.ts";

const SAMPLE_DIFF = [
  "diff --git a/a.txt b/a.txt",
  "index abc123..def456 100644",
  "--- a/a.txt",
  "+++ b/a.txt",
  "@@ -1,2 +1,2 @@",
  " one",
  "-two",
  "+TWO",
  "@@ -10,2 +10,3 @@",
  " ten",
  "+eleven",
  " twelve",
  "",
].join("\n");

test("parseUnifiedDiff separates the header block from each hunk", () => {
  const parsed = parseUnifiedDiff(SAMPLE_DIFF);
  assert.deepEqual(parsed.headerLines, [
    "diff --git a/a.txt b/a.txt",
    "index abc123..def456 100644",
    "--- a/a.txt",
    "+++ b/a.txt",
  ]);
  assert.equal(parsed.hunks.length, 2);
  assert.equal(parsed.hunks[0].header, "@@ -1,2 +1,2 @@");
  assert.equal(parsed.hunks[0].additions, 1);
  assert.equal(parsed.hunks[0].deletions, 1);
  assert.equal(parsed.hunks[1].header, "@@ -10,2 +10,3 @@");
  assert.equal(parsed.hunks[1].additions, 1);
  assert.equal(parsed.hunks[1].deletions, 0);
});

test("buildPatch with every hunk selected reproduces the original text", () => {
  const parsed = parseUnifiedDiff(SAMPLE_DIFF);
  const rebuilt = buildPatch(parsed, new Set([0, 1]));
  assert.equal(rebuilt, SAMPLE_DIFF);
});

test("buildPatch with a subset keeps the header but drops the other hunk", () => {
  const parsed = parseUnifiedDiff(SAMPLE_DIFF);
  const onlyFirst = buildPatch(parsed, new Set([0]));
  assert.ok(onlyFirst.includes("@@ -1,2 +1,2 @@"));
  assert.ok(!onlyFirst.includes("@@ -10,2 +10,3 @@"));
  assert.ok(!onlyFirst.includes("eleven"));
});

test("buildPatch with nothing selected returns an empty string", () => {
  const parsed = parseUnifiedDiff(SAMPLE_DIFF);
  assert.equal(buildPatch(parsed, new Set()), "");
});

// --- Integration: the reconstructed patch must actually apply with real Git. ---
// This is the property that matters -- a sub-patch that merely "looks right" but
// that Git rejects (or applies wrong) would be a silent staging bug in production.

function git(cwd: string, args: string[], input?: string): string {
  return execFileSync("git", args, { cwd, input, encoding: "utf8" });
}

test("staging only the selected hunk leaves the other hunk's change unstaged", () => {
  const dir = mkdtempSync(join(tmpdir(), "yavin-diffhunks-"));
  try {
    git(dir, ["init", "-q"]);
    git(dir, ["config", "user.email", "test@example.invalid"]);
    git(dir, ["config", "user.name", "Yavin Test"]);
    git(dir, ["config", "commit.gpgsign", "false"]);
    git(dir, ["config", "core.autocrlf", "false"]);

    // Two well-separated regions so Git produces two distinct hunks.
    const original = Array.from({ length: 20 }, (_, i) => `line ${i}`).join("\n") + "\n";
    writeFileSync(join(dir, "a.txt"), original);
    git(dir, ["add", "a.txt"]);
    git(dir, ["commit", "-qm", "base"]);

    const lines = original.split("\n");
    lines[0] = "CHANGED FIRST";
    lines[18] = "CHANGED NEAR END";
    writeFileSync(join(dir, "a.txt"), lines.join("\n"));

    const diffText = git(dir, ["diff", "--", "a.txt"]);
    const parsed = parseUnifiedDiff(diffText);
    assert.equal(parsed.hunks.length, 2, "the two edits should form separate hunks");

    const patch = buildPatch(parsed, new Set([0]));
    git(dir, ["apply", "--cached"], patch);

    const staged = git(dir, ["diff", "--cached", "--", "a.txt"]);
    const stillUnstaged = git(dir, ["diff", "--", "a.txt"]);

    assert.ok(staged.includes("CHANGED FIRST"), "the selected hunk was staged");
    assert.ok(!staged.includes("CHANGED NEAR END"), "the other hunk was not staged");
    assert.ok(
      stillUnstaged.includes("CHANGED NEAR END"),
      "the unselected hunk's change remains in the working tree, unstaged",
    );
    assert.ok(
      !stillUnstaged.includes("CHANGED FIRST"),
      "the staged hunk no longer shows as an unstaged change",
    );
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

function freshRepo(): string {
  const dir = mkdtempSync(join(tmpdir(), "yavin-diffhunks-"));
  git(dir, ["init", "-q"]);
  git(dir, ["config", "user.email", "test@example.invalid"]);
  git(dir, ["config", "user.name", "Yavin Test"]);
  git(dir, ["config", "commit.gpgsign", "false"]);
  git(dir, ["config", "core.autocrlf", "false"]);
  return dir;
}

test("a renamed file's diff header survives buildPatch's reconstruction unmodified", () => {
  const dir = freshRepo();
  try {
    writeFileSync(join(dir, "old.txt"), "line1\nline2\nline3\n");
    git(dir, ["add", "old.txt"]);
    git(dir, ["commit", "-qm", "base"]);
    git(dir, ["mv", "old.txt", "new.txt"]);
    writeFileSync(join(dir, "new.txt"), "line1\nCHANGED\nline3\n");
    git(dir, ["add", "new.txt"]);

    const diffText = git(dir, ["diff", "--cached", "-M", "--", "new.txt", "old.txt"]);
    const parsed = parseUnifiedDiff(diffText);
    const rebuilt = buildPatch(parsed, new Set(parsed.hunks.map((_, i) => i)));
    assert.equal(rebuilt, diffText, "reconstruction with every hunk selected must be lossless");
    assert.ok(rebuilt.includes("rename from old.txt"));
    assert.ok(rebuilt.includes("rename to new.txt"));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("a deleted file's diff parses as a single all-deletion hunk", () => {
  const dir = freshRepo();
  try {
    writeFileSync(join(dir, "gone.txt"), "line1\nline2\n");
    git(dir, ["add", "gone.txt"]);
    git(dir, ["commit", "-qm", "base"]);
    git(dir, ["rm", "-q", "gone.txt"]);

    const diffText = git(dir, ["diff", "--cached", "--", "gone.txt"]);
    const parsed = parseUnifiedDiff(diffText);
    assert.equal(parsed.hunks.length, 1);
    assert.equal(parsed.hunks[0].additions, 0);
    assert.equal(parsed.hunks[0].deletions, 2);
    assert.ok(parsed.headerLines.some((line) => line.includes("deleted file mode")));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("a file with no trailing newline preserves Git's own marker in the hunk", () => {
  const dir = freshRepo();
  try {
    writeFileSync(join(dir, "a.txt"), "one\ntwo");
    git(dir, ["add", "a.txt"]);
    git(dir, ["commit", "-qm", "base"]);
    writeFileSync(join(dir, "a.txt"), "one\nTWO");

    const diffText = git(dir, ["diff", "--", "a.txt"]);
    const parsed = parseUnifiedDiff(diffText);
    assert.equal(parsed.hunks.length, 1);
    assert.ok(parsed.hunks[0].lines.some((line) => line.includes("No newline at end of file")));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("a binary file's diff is safely non-hunked, never throws", () => {
  const dir = freshRepo();
  try {
    writeFileSync(join(dir, "img.bin"), Buffer.from([0, 1, 2, 0, 255, 254]));
    git(dir, ["add", "img.bin"]);
    git(dir, ["commit", "-qm", "base"]);
    writeFileSync(join(dir, "img.bin"), Buffer.from([9, 9, 9, 0, 0, 0]));

    const diffText = git(dir, ["diff", "--", "img.bin"]);
    assert.ok(diffText.includes("Binary files"));
    const parsed = parseUnifiedDiff(diffText);
    assert.equal(parsed.hunks.length, 0);
    assert.ok(parsed.headerLines.some((line) => line.includes("Binary files")));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("GIT-10 a patch of several files is one diff per file, each with its own statistics", async () => {
  const { splitFileDiffs } = await import("./diffHunks.ts");
  const one = [
    "diff --git a/a.txt b/a.txt",
    "index 1111111..2222222 100644",
    "--- a/a.txt",
    "+++ b/a.txt",
    "@@ -1,2 +1,2 @@",
    " keep",
    "-old a",
    "+new a",
    "",
  ].join("\n");
  const two = [
    "diff --git a/b.txt b/b.txt",
    "index 3333333..4444444 100644",
    "--- a/b.txt",
    "+++ b/b.txt",
    "@@ -10,1 +10,2 @@",
    " ten",
    "+eleven",
    "",
  ].join("\n");
  const patch = one + two;

  // Read as one file it used to put the second file's header inside the first file's hunk
  // and count it; now the one-file parser says it cannot read a patch of several files.
  const merged = parseUnifiedDiff(patch);
  assert.equal(merged.unreadable, "severalFiles");
  assert.deepEqual(merged.hunks, []);

  const parts = splitFileDiffs(patch);
  assert.deepEqual(parts, [one, two]);
  assert.equal(parts.join(""), patch, "nothing is lost or added");
  const [first, second] = parts.map(parseUnifiedDiff);
  assert.equal(first.headerLines[0], "diff --git a/a.txt b/a.txt");
  assert.deepEqual(
    [first.hunks.length, first.hunks[0].additions, first.hunks[0].deletions],
    [1, 1, 1],
  );
  assert.equal(
    first.hunks[0].lines.some((line) => line.startsWith("diff --git")),
    false,
  );
  assert.equal(second.headerLines[0], "diff --git a/b.txt b/b.txt");
  assert.equal(second.hunks[0].header, "@@ -10,1 +10,2 @@");
  assert.deepEqual([second.hunks[0].additions, second.hunks[0].deletions], [1, 0]);
});

test("GIT-10 one file, a commit header before it, and file content that looks like a header", async () => {
  const { splitFileDiffs } = await import("./diffHunks.ts");
  assert.deepEqual(splitFileDiffs(SAMPLE_DIFF), [SAMPLE_DIFF]);
  assert.deepEqual(splitFileDiffs(""), [""]);
  const withHeader = `commit abc\nAuthor: someone\n\n    message\n\n${SAMPLE_DIFF}`;
  assert.deepEqual(splitFileDiffs(withHeader), [withHeader]);
  // A changed line whose text is "diff --git ..." carries its marker, so it starts nothing.
  const tricky = [
    "diff --git a/notes.md b/notes.md",
    "--- a/notes.md",
    "+++ b/notes.md",
    "@@ -1,1 +1,2 @@",
    " see:",
    "+diff --git a/x b/x",
    "",
  ].join("\n");
  assert.deepEqual(splitFileDiffs(tricky), [tricky]);
  // A merge's combined diff starts its files with `diff --cc`.
  const combined =
    "diff --cc a.txt\n@@@ -1,1 -1,1 +1,1 @@@\n  x\ndiff --cc b.txt\n@@@ -1 -1 +1 @@@\n  y\n";
  assert.equal(splitFileDiffs(combined).length, 2);
});

const TWO_FILE_PATCH = [
  "diff --git a/a.txt b/a.txt",
  "index 1111111..2222222 100644",
  "--- a/a.txt",
  "+++ b/a.txt",
  "@@ -1,2 +1,2 @@",
  " keep",
  "-old a",
  "+new a",
  "diff --git a/b.txt b/b.txt",
  "index 3333333..4444444 100644",
  "--- a/b.txt",
  "+++ b/b.txt",
  "@@ -10,1 +10,2 @@",
  " ten",
  "+eleven",
  "",
].join("\n");

test("GIT-10 a patch of several files is grouped by path, each file numbered from its own header", async () => {
  const { parseFileDiffs } = await import("./diffHunks.ts");
  const files = parseFileDiffs(TWO_FILE_PATCH);

  assert.deepEqual(
    files.map((file) => file.path),
    ["a.txt", "b.txt"],
  );
  // Each file's line numbers come from its own hunk header, not from where the file
  // before it left off.
  assert.deepEqual(
    files.map((file) => file.hunks.map((hunk) => [hunk.oldStart, hunk.newStart])),
    [[[1, 1]], [[10, 10]]],
  );
  // The statistics count only the file's own changed lines: the next file's header is
  // not a removed and an added line.
  assert.deepEqual(
    files.map((file) => [
      file.hunks.reduce((sum, hunk) => sum + hunk.additions, 0),
      file.hunks.reduce((sum, hunk) => sum + hunk.deletions, 0),
    ]),
    [
      [1, 1],
      [1, 0],
    ],
  );
  for (const file of files)
    for (const hunk of file.hunks)
      assert.equal(
        hunk.lines.some((line) => line.startsWith("diff --")),
        false,
        "no file's hunk swallowed the next file's header",
      );
});

test("GIT-10 a new file, a deleted file and a rename each report the path they changed", async () => {
  const { parseFileDiffs } = await import("./diffHunks.ts");
  const dir = freshRepo();
  try {
    writeFileSync(join(dir, "old.txt"), "line1\nline2\nline3\n");
    writeFileSync(join(dir, "gone.txt"), "bye\n");
    git(dir, ["add", "."]);
    git(dir, ["commit", "-qm", "base"]);
    git(dir, ["mv", "old.txt", "new.txt"]);
    writeFileSync(join(dir, "new.txt"), "line1\nCHANGED\nline3\n");
    git(dir, ["rm", "-q", "gone.txt"]);
    writeFileSync(join(dir, "added.txt"), "hello\n");
    git(dir, ["add", "."]);

    const files = parseFileDiffs(git(dir, ["diff", "--cached", "-M"]));
    const byPath = new Map(files.map((file) => [file.path, file]));
    assert.deepEqual([...byPath.keys()].sort(), ["added.txt", "gone.txt", "new.txt"]);
    assert.equal(byPath.get("new.txt")!.oldPath, "old.txt", "a rename remembers the old name");
    assert.equal(byPath.get("added.txt")!.oldPath, "", "a new file has no old name");
    assert.equal(byPath.get("gone.txt")!.oldPath, "gone.txt");
    assert.equal(byPath.get("added.txt")!.hunks[0].oldStart, 0, "a new file starts at line 0");
    assert.equal(byPath.get("added.txt")!.hunks[0].newStart, 1);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("GIT-10 a mode-only change and a binary file report their path from the diff line", async () => {
  const { parseFileDiffs } = await import("./diffHunks.ts");
  const dir = freshRepo();
  try {
    writeFileSync(join(dir, "script.sh"), "echo hi\n");
    writeFileSync(join(dir, "img.bin"), Buffer.from([0, 1, 2, 0, 255, 254]));
    git(dir, ["add", "."]);
    git(dir, ["commit", "-qm", "base"]);
    git(dir, ["update-index", "--chmod=+x", "script.sh"]);
    writeFileSync(join(dir, "img.bin"), Buffer.from([9, 9, 9, 0, 0, 0]));
    git(dir, ["add", "img.bin"]);

    const files = parseFileDiffs(git(dir, ["diff", "--cached"]));
    assert.deepEqual(
      files.map((file) => file.path).sort(),
      ["img.bin", "script.sh"],
      "neither a mode change nor a binary file has ---/+++ lines to read the path from",
    );
    for (const file of files) assert.deepEqual(file.hunks, [], "neither has any hunk");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("GIT-10 a merge's combined diff is refused, never read as ordinary hunks", async () => {
  const { parseFileDiffs, parseUnifiedDiff: parseOne } = await import("./diffHunks.ts");
  const dir = freshRepo();
  try {
    writeFileSync(join(dir, "f.txt"), "one\ntwo\nthree\n");
    git(dir, ["add", "f.txt"]);
    git(dir, ["commit", "-qm", "base"]);
    git(dir, ["switch", "-qc", "side"]);
    writeFileSync(join(dir, "f.txt"), "one\nSIDE\nthree\n");
    git(dir, ["commit", "-qam", "side"]);
    git(dir, ["switch", "-q", "-"]);
    writeFileSync(join(dir, "f.txt"), "one\nMAIN\nthree\n");
    git(dir, ["commit", "-qam", "main"]);
    try {
      git(dir, ["merge", "side", "-m", "merge"]);
    } catch {
      // The conflict is the point: resolving it is what makes Git show a combined diff.
    }
    writeFileSync(join(dir, "f.txt"), "one\nRESOLVED\nthree\n");
    git(dir, ["add", "f.txt"]);
    git(dir, ["commit", "-qm", "merge"]);

    // This is exactly what `Repository.commitFileDiff` runs, so this really does reach
    // the parser whenever a merge commit is opened.
    const text = git(dir, [
      "show",
      "--no-ext-diff",
      "--no-textconv",
      "--no-color",
      "-M",
      "--pretty=format:",
      "HEAD",
      "--",
      "f.txt",
    ]);
    assert.ok(text.includes("@@@"), "Git really does produce a combined diff here");

    const [file] = parseFileDiffs(text);
    assert.equal(file.unreadable, "combined");
    assert.deepEqual(file.hunks, [], "a combined hunk is not read as an ordinary one");
    assert.equal(file.path, "f.txt");
    assert.equal(parseOne(text).unreadable, "combined");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("GIT-10 a combined diff's two columns are never mistaken for content", async () => {
  const { parseFileDiffs } = await import("./diffHunks.ts");
  const combined = [
    "diff --cc f.txt",
    "index f4c4712,ed8445c..7ca7110",
    "--- a/f.txt",
    "+++ b/f.txt",
    "@@@ -1,3 -1,3 +1,3 @@@",
    "  one",
    "- MAIN",
    " -SIDE",
    "++RESOLVED",
    "  three",
    "",
  ].join("\n");
  const [file] = parseFileDiffs(combined);
  assert.equal(file.unreadable, "combined");
  // Read as an ordinary diff, " -SIDE" passes for context, "++RESOLVED" keeps a marker in
  // its text and the `@@@` header yields no line numbers at all, so the counts and the
  // text both come out wrong. A diff it cannot read claims no statistics instead.
  assert.equal(
    file.hunks.reduce((sum, hunk) => sum + hunk.additions + hunk.deletions, 0),
    0,
  );
  assert.deepEqual(file.hunks, []);
  assert.equal(file.path, "f.txt");
});

test("GIT-10 a hunk header the parser cannot read is refused, not numbered from zero", async () => {
  const { parseFileDiffs } = await import("./diffHunks.ts");
  const broken = [
    "diff --git a/a.txt b/a.txt",
    "--- a/a.txt",
    "+++ b/a.txt",
    "@@ this is not a range @@",
    " keep",
    "+added",
    "",
  ].join("\n");
  const [file] = parseFileDiffs(broken);
  assert.equal(file.unreadable, "hunkHeader");
  assert.deepEqual(file.hunks, []);
  assert.equal(file.path, "a.txt");
});

test("GIT-10 each unreadable form says in plain English why the diff is not shown", async () => {
  const { unreadableDiffReason } = await import("./diffHunks.ts");
  for (const kind of ["combined", "severalFiles", "hunkHeader"] as const) {
    assert.match(unreadableDiffReason(kind), /\w+ \w+/);
  }
});

test("GIT-10 staging a hunk of the second file leaves the first file alone", async () => {
  const { parseFileDiffs, buildFilePatch } = await import("./diffHunks.ts");
  const dir = freshRepo();
  try {
    writeFileSync(join(dir, "a.txt"), "a1\na2\na3\n");
    writeFileSync(join(dir, "b.txt"), "b1\nb2\nb3\n");
    git(dir, ["add", "."]);
    git(dir, ["commit", "-qm", "base"]);
    writeFileSync(join(dir, "a.txt"), "a1\nA CHANGED\na3\n");
    writeFileSync(join(dir, "b.txt"), "b1\nB CHANGED\nb3\n");

    const files = parseFileDiffs(git(dir, ["diff"]));
    assert.equal(files.length, 2);
    // Hunks are numbered across the patch, file after file, exactly as the diff view
    // numbers them: index 1 here is the second file's only hunk.
    const patch = buildFilePatch(files, new Set([1]));
    git(dir, ["apply", "--cached"], patch);

    const staged = git(dir, ["diff", "--cached"]);
    assert.ok(staged.includes("B CHANGED"), "the selected file's hunk was staged");
    assert.ok(!staged.includes("A CHANGED"), "the other file was untouched");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("GIT-10 a patch of several files cannot be read as one file's diff", async () => {
  const { parseUnifiedDiff: parseOne, buildPatch: build } = await import("./diffHunks.ts");
  const parsed = parseOne(TWO_FILE_PATCH);
  assert.equal(parsed.unreadable, "severalFiles");
  assert.deepEqual(parsed.hunks, []);
  assert.throws(() => build(parsed, new Set([0])), /several files/i);
});

test("GIT-10 a file's path is read whatever diff prefixes the repository is configured for", async () => {
  const { parseFileDiffs } = await import("./diffHunks.ts");
  const dir = freshRepo();
  try {
    git(dir, ["config", "diff.mnemonicPrefix", "true"]);
    writeFileSync(join(dir, "a.txt"), "one\ntwo\n");
    git(dir, ["add", "a.txt"]);
    git(dir, ["commit", "-qm", "base"]);
    writeFileSync(join(dir, "a.txt"), "one\nTWO\n");

    // Mnemonic prefixes replace a/ and b/ with i/, w/, c/ or o/.
    const mnemonic = git(dir, ["diff", "--", "a.txt"]);
    assert.ok(/^diff --git [cio]\//m.test(mnemonic), "the repository really writes i/w/c/o");
    assert.equal(parseFileDiffs(mnemonic)[0].path, "a.txt");

    // With no prefix at all, a path's own first component must survive.
    const bare = git(dir, ["diff", "--no-prefix", "--", "a.txt"]);
    assert.equal(parseFileDiffs(bare)[0].path, "a.txt");
    git(dir, ["checkout", "-q", "--", "a.txt"]);

    const nested = join(dir, "src");
    mkdirSync(nested);
    writeFileSync(join(nested, "app.ts"), "export {};\n");
    git(dir, ["add", "."]);
    const added = git(dir, ["diff", "--cached", "--no-prefix"]);
    assert.equal(parseFileDiffs(added)[0].path, "src/app.ts", "src/ is the path, not a prefix");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
