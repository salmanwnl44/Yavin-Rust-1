import assert from "node:assert/strict";
import test from "node:test";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { parseCommitDetails } from "./parsers/log.ts";
import { realRepo } from "./testing/realGit.ts";

const body = (n: number) =>
  Array.from({ length: 20 }, (_, i) => `line ${i} of ${n}`).join("\n") + "\n";

/**
 * Real Git, real `Repository`: the paths `commitDetails` reports must be usable as-is by
 * `commitFileDiff`. With plain `--numstat` Git quoted non-ASCII names and printed renames
 * as `old => new`, so the second call silently returned an empty diff.
 */
test("commit detail paths round-trip through commitFileDiff for plain, spaced, non-ASCII and renamed files", async () => {
  const r = realRepo();
  try {
    mkdirSync(join(r.root, "src"));
    mkdirSync(join(r.root, "日本語"));
    writeFileSync(join(r.root, "plain.txt"), body(1));
    writeFileSync(join(r.root, "old name.txt"), body(2));
    writeFileSync(join(r.root, "src", "from.ts"), body(3));
    r.git("add", "-A");
    r.git("commit", "-qm", "base");

    writeFileSync(join(r.root, "plain.txt"), body(1) + "added\n");
    writeFileSync(join(r.root, "café.txt"), body(4));
    writeFileSync(join(r.root, "日本語", "ファイル.md"), body(5));
    writeFileSync(join(r.root, "with space.txt"), body(6));
    r.git("mv", "old name.txt", "new name (v2).txt");
    r.git("mv", "src/from.ts", "日本語/to.ts");
    r.git("add", "-A");
    r.git("commit", "-qm", "the change under test");

    const hash = r.git("rev-parse", "HEAD").trim();
    const details = parseCommitDetails(await r.repository.commitDetails(hash));
    assert.equal(details.summary, "the change under test");

    const byPath = new Map(details.files.map((f) => [f.path, f]));
    assert.deepEqual(
      [...byPath.keys()].sort(),
      [
        "café.txt",
        "plain.txt",
        "with space.txt",
        "new name (v2).txt",
        "日本語/to.ts",
        "日本語/ファイル.md",
      ].sort(),
    );
    assert.equal(byPath.get("new name (v2).txt")?.oldPath, "old name.txt");
    assert.equal(byPath.get("new name (v2).txt")?.status, "R");
    assert.equal(byPath.get("日本語/to.ts")?.oldPath, "src/from.ts");
    assert.equal(byPath.get("plain.txt")?.oldPath, undefined);

    for (const file of details.files) {
      const diff = await r.repository.commitFileDiff(hash, file.path, file.oldPath);
      assert.notEqual(diff.trim(), "", `${file.path}: commitFileDiff returned nothing`);
      if (file.oldPath) {
        // A rename is shown as a rename, not as a whole new file.
        assert.match(diff, /rename from /, `${file.path}: not shown as a rename`);
        assert.doesNotMatch(diff, /new file mode/);
      }
    }
  } finally {
    r.dispose();
  }
});

/**
 * GIT-13.2: the commit card's own numbers, read from Git rather than from a fixture.
 *
 * `tests/ui/commit-graph.spec.ts` asserts that expanding a commit shows its changed files and
 * their totals, against a mocked `git_exec` whose `--numstat` output was written to match what
 * the parser already does. That proves the view renders what it is handed; it cannot notice the
 * parser mis-reading real output, because the fixture would have to be wrong in the same way.
 * So the arithmetic is asserted here instead, against bytes Git produced.
 */
test("GIT-13.2: commitDetails counts each changed file's lines, and totals them", async () => {
  const r = realRepo();
  try {
    writeFileSync(join(r.root, "kept.txt"), "one\ntwo\nthree\n");
    writeFileSync(join(r.root, "doomed.txt"), "a\nb\n");
    r.git("add", "-A");
    r.git("commit", "-qm", "before");

    // Three added, one removed, in one file; a whole file added; a whole file deleted.
    writeFileSync(join(r.root, "kept.txt"), "one\nTWO\nthree\nfour\nfive\nsix\n");
    writeFileSync(join(r.root, "added.txt"), "x\ny\n");
    r.git("rm", "-q", "doomed.txt");
    r.git("add", "-A");
    r.git("commit", "-qm", "the commit under test");

    const hash = r.git("rev-parse", "HEAD").trim();
    const details = parseCommitDetails(await r.repository.commitDetails(hash));
    const byPath = new Map(details.files.map((f) => [f.path, f]));

    assert.equal(details.summary, "the commit under test");
    assert.equal(details.filesChanged, 3);

    // Ground truth from Git itself, so the expected numbers are not mine to get wrong.
    const numstat = r.git("show", "--numstat", "--pretty=format:", hash).trim();
    const truth = new Map(
      numstat
        .split("\n")
        .filter((line) => line.trim() !== "")
        .map((line) => {
          const [added, deleted, path] = line.split("\t");
          return [path, { added: Number(added), deleted: Number(deleted) }];
        }),
    );
    assert.equal(truth.size, 3, numstat);
    for (const [path, counts] of truth) {
      assert.equal(byPath.get(path)?.insertions, counts.added, `${path} insertions`);
      assert.equal(byPath.get(path)?.deletions, counts.deleted, `${path} deletions`);
    }
    assert.equal(
      details.insertions,
      [...truth.values()].reduce((sum, c) => sum + c.added, 0),
      "the total is the files' own added lines",
    );
    assert.equal(
      details.deletions,
      [...truth.values()].reduce((sum, c) => sum + c.deleted, 0),
      "and the files' own removed lines",
    );

    assert.equal(byPath.get("added.txt")?.status, "A");
    assert.equal(byPath.get("doomed.txt")?.status, "D");
    assert.equal(byPath.get("kept.txt")?.status, "M");
  } finally {
    r.dispose();
  }
});

/**
 * GIT-13.2: a binary file has no line counts, and must not be reported as having zero of them.
 * Git writes `-` in both columns; a parser reading that as a number would call it an empty edit.
 */
test("GIT-13.2: a binary file in a commit is marked binary and carries no line counts", async () => {
  const r = realRepo();
  try {
    r.git("commit", "--allow-empty", "-qm", "root");
    // Bytes no text filter will touch, including a NUL.
    writeFileSync(join(r.root, "logo.bin"), Buffer.from([0, 1, 2, 0, 255, 254, 0, 7]));
    writeFileSync(join(r.root, "notes.txt"), "a line\n");
    r.git("add", "-A");
    r.git("commit", "-qm", "with a binary");

    const hash = r.git("rev-parse", "HEAD").trim();
    const raw = await r.repository.commitDetails(hash);
    assert.match(raw, /-\t-\t/, "Git really did report it with dashes");

    const details = parseCommitDetails(raw);
    const binary = details.files.find((f) => f.path === "logo.bin");
    assert.equal(binary?.binary, true, JSON.stringify(details.files));
    assert.equal(binary?.status, "B");
    assert.equal(binary?.insertions, undefined, "no count, rather than a count of zero");
    assert.equal(binary?.deletions, undefined);

    // And it is not counted into the commit's totals, which are the text files' lines.
    assert.equal(details.insertions, 1, "only notes.txt's one line");
    assert.equal(details.deletions, 0);
  } finally {
    r.dispose();
  }
});

/**
 * GIT-13.2: `graphLog`'s `%s` is the subject alone, and the card's body comes from `commitBody`.
 * The UI spec serves the body from a `bodies` fixture keyed by hash, so it never exercises the
 * question that matters here: what Git returns for a message whose body has blank lines, bullet
 * lists and trailers in it.
 */
test("GIT-13.2: commitBody is the whole message where graphLog's subject is only its first line", async () => {
  const r = realRepo();
  try {
    const message = [
      "the subject line",
      "",
      "A paragraph of explanation that runs on.",
      "",
      "- a bullet",
      "- another bullet",
      "",
      "Co-Authored-By: Someone <s@example.test>",
    ].join("\n");
    writeFileSync(join(r.root, "a.txt"), "x\n");
    r.git("add", "-A");
    r.git("commit", "-qm", message);
    const hash = r.git("rev-parse", "HEAD").trim();

    const graph = await r.repository.graphLog(1);
    const subject = graph.split("\x1f")[7];
    assert.equal(subject, "the subject line", "graphLog gives the subject and nothing more");
    assert.doesNotMatch(subject ?? "", /bullet/);

    const full = await r.repository.commitBody(hash);
    assert.match(full, /^the subject line\n/, "the body starts with the subject");
    assert.match(full, /\n- a bullet\n- another bullet\n/, "the bullets survive, as written");
    assert.match(full, /\n\nA paragraph of explanation/, "and the blank line between them");
    assert.match(full, /Co-Authored-By: Someone <s@example\.test>/);
  } finally {
    r.dispose();
  }
});
