import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { realRepo } from "./testing/realGit.ts";

/**
 * Real Git, real `Repository`: Discard restores the bytes the index holds (GIT-04).
 *
 * It used to be a text replacement -- read the file as text, read the index version as text,
 * write one over the other -- and a file whose bytes are not UTF-8 lost them to that decode.
 * These tests are about bytes, so they write and read bytes.
 */

test("discard restores bytes that are not UTF-8, exactly as they were committed", async () => {
  const r = realRepo();
  try {
    // "café" in Windows-1252, a CRLF, and a byte that is valid in no UTF-8 sequence.
    const committed = Buffer.from([0x63, 0x61, 0x66, 0xe9, 0x0d, 0x0a, 0x80, 0x0a]);
    const file = join(r.root, "bytes.bin");
    writeFileSync(file, committed);
    r.git("add", "-A");
    r.git("commit", "-qm", "bytes");
    writeFileSync(file, "edited as UTF-8\n");

    await r.repository.discardWorktree([file]);

    assert.deepEqual(
      [...readFileSync(file)],
      [...committed],
      "every byte came back, not a decoding of it",
    );
    assert.equal(r.git("status", "--porcelain").trim(), "");
  } finally {
    r.dispose();
  }
});

test("discard restores a file holding a NUL, and one larger than the text reader takes", async () => {
  const r = realRepo();
  try {
    const binary = join(r.root, "binary.bin");
    const large = join(r.root, "large.txt");
    const committedBinary = Buffer.from([0x61, 0x00, 0x62, 0xff]);
    // Over the 10 MB the text reader refuses, so the old path could not discard it at all.
    const committedLarge = Buffer.alloc(11 * 1024 * 1024, 0x79);
    writeFileSync(binary, committedBinary);
    writeFileSync(large, committedLarge);
    r.git("add", "-A");
    r.git("commit", "-qm", "awkward files");
    writeFileSync(binary, "text\n");
    writeFileSync(large, "small\n");

    await r.repository.discardWorktree([binary, large]);

    assert.deepEqual([...readFileSync(binary)], [...committedBinary]);
    assert.equal(readFileSync(large).length, committedLarge.length);
    assert.equal(r.git("status", "--porcelain").trim(), "");
  } finally {
    r.dispose();
  }
});

test("discard leaves staged changes staged, and takes the files it is given and no others", async () => {
  const r = realRepo();
  try {
    const staged = join(r.root, "staged.txt");
    const other = join(r.root, "other.txt");
    writeFileSync(staged, "base\n");
    writeFileSync(other, "base\n");
    r.git("add", "-A");
    r.git("commit", "-qm", "base");

    // One file with a staged change and a further unstaged one; another left modified.
    writeFileSync(staged, "staged\n");
    r.git("add", "staged.txt");
    writeFileSync(staged, "staged\nand then unstaged\n");
    writeFileSync(other, "modified\n");

    await r.repository.discardWorktree([staged]);

    assert.equal(readFileSync(staged, "utf8"), "staged\n", "back to what was staged");
    assert.equal(readFileSync(other, "utf8"), "modified\n", "a file nobody named is untouched");
    // Not trimmed as a whole: the first column of a porcelain line is significant, and
    // " M" (modified, unstaged) differs from "M " (modified, staged).
    const status = r
      .git("status", "--porcelain")
      .split("\n")
      .filter((line) => line.trim())
      .map((line) => line.replace(/\r$/, ""))
      .sort();
    assert.deepEqual(status, [" M other.txt", "M  staged.txt"]);
  } finally {
    r.dispose();
  }
});

test("discard with nothing to discard refuses rather than reaching git", async () => {
  const r = realRepo();
  try {
    await assert.rejects(() => r.repository.discardWorktree([]), /Nothing/);
  } finally {
    r.dispose();
  }
});
