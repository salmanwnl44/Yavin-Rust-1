import assert from "node:assert/strict";
import { existsSync, lstatSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { forEachAutocrlf } from "./testing/realGit.ts";
import { parseGitEntries } from "./parsers/status.ts";
import { isDiscardable } from "./changeGroups.ts";

/**
 * Real Git, real `Repository`: Discard restores the bytes the index holds (GIT-04).
 *
 * It used to be a text replacement -- read the file as text, read the index version as text,
 * write one over the other -- and a file whose bytes are not UTF-8 lost them to that decode.
 * These tests are about bytes, so they write and read bytes.
 *
 * Under both line-ending configurations. Discard is `git restore --worktree`, a checkout of the
 * index into the working tree, so with `core.autocrlf=true` the bytes it writes are Git's
 * conversion of the blob rather than the blob -- which is exactly why it is worth proving the
 * file a developer with that configuration ends up with is the one they had.
 */

forEachAutocrlf(
  "discard restores bytes that are not UTF-8, exactly as they were committed",
  async (r) => {
    // "café" in Windows-1252, a CRLF, and a byte that is valid in no UTF-8 sequence.
    const committed = Buffer.from([0x63, 0x61, 0x66, 0xe9, 0x0d, 0x0a, 0x80, 0x0a]);
    const file = join(r.root, "bytes.bin");
    writeFileSync(file, committed);
    r.git("add", "-A");
    r.git("commit", "-qm", "bytes");
    writeFileSync(file, "edited as UTF-8\n");

    await r.repository.discardWorktree([file]);

    // No NUL, so Git calls this text: with conversion on it stored the blob with the CRLF
    // normalised away and writes every line ending back as CRLF on the way out. The bytes
    // Discard has to put back are therefore Git's own conversion of what went in, and only
    // with conversion off are they byte for byte what went in.
    const expected = r.autocrlf
      ? Buffer.from(committed.toString("latin1").replace(/\r?\n/g, "\r\n"), "latin1")
      : committed;
    assert.deepEqual(
      [...readFileSync(file)],
      [...expected],
      "every byte came back, not a decoding of it",
    );
    assert.equal(r.git("status", "--porcelain").trim(), "");
  },
);

forEachAutocrlf(
  "discard restores a file holding a NUL, and one larger than the text reader takes",
  async (r) => {
    const binary = join(r.root, "binary.bin");
    const large = join(r.root, "large.txt");
    const committedBinary = Buffer.from([0x61, 0x00, 0x62, 0xff]);
    // Over the 10 MB the text reader refuses, so the old path could not discard it at all.
    const committedLarge = Buffer.alloc(11 * 1024 * 1024, 0x79);
    writeFileSync(binary, committedBinary);
    writeFileSync(large, committedLarge);
    r.git("add", "-A");
    r.git("commit", "-qm", "awkward files");
    writeFileSync(binary, r.text("text\n"));
    writeFileSync(large, r.text("small\n"));

    await r.repository.discardWorktree([binary, large]);

    // The NUL makes Git treat this one as binary, so no conversion applies to it under either
    // configuration; the large file has no line ending in it to convert.
    assert.deepEqual([...readFileSync(binary)], [...committedBinary]);
    assert.equal(readFileSync(large).length, committedLarge.length);
    assert.equal(r.git("status", "--porcelain").trim(), "");
  },
);

forEachAutocrlf(
  "discard leaves staged changes staged, and takes the files it is given and no others",
  async (r) => {
    const staged = join(r.root, "staged.txt");
    const other = join(r.root, "other.txt");
    writeFileSync(staged, r.text("base\n"));
    writeFileSync(other, r.text("base\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "base");

    // One file with a staged change and a further unstaged one; another left modified.
    writeFileSync(staged, r.text("staged\n"));
    r.git("add", "staged.txt");
    writeFileSync(staged, r.text("staged\nand then unstaged\n"));
    writeFileSync(other, r.text("modified\n"));

    await r.repository.discardWorktree([staged]);

    assert.equal(readFileSync(staged, "utf8"), r.text("staged\n"), "back to what was staged");
    assert.equal(
      readFileSync(other, "utf8"),
      r.text("modified\n"),
      "a file nobody named is untouched",
    );
    // Not trimmed as a whole: the first column of a porcelain line is significant, and
    // " M" (modified, unstaged) differs from "M " (modified, staged).
    const status = r
      .git("status", "--porcelain")
      .split("\n")
      .filter((line) => line.trim())
      .map((line) => line.replace(/\r$/, ""))
      .sort();
    assert.deepEqual(status, [" M other.txt", "M  staged.txt"]);
  },
);

forEachAutocrlf("discard with nothing to discard refuses rather than reaching git", async (r) => {
  await assert.rejects(() => r.repository.discardWorktree([]), /Nothing/);
});

/**
 * The states Discard covers (GIT-11.1). `git restore --worktree` puts the index's version of a
 * path back whatever the working tree did to it, so a file deleted on disk comes back and a
 * file that changed type is a file again -- the same one command, no special case per state.
 */

forEachAutocrlf(
  "discard brings back a tracked file deleted from disk, byte for byte",
  async (r) => {
    // Bytes that are not UTF-8, so this also proves the restore is not a text round trip.
    const committed = Buffer.from(r.text("caf\xe9\n"), "latin1");
    const file = join(r.root, "gone.bin");
    writeFileSync(file, committed);
    r.git("add", "-A");
    r.git("commit", "-qm", "a file to delete");
    rmSync(file);
    assert.match(r.git("status", "--porcelain"), /^ D gone.bin/m, "deleted, not staged");

    await r.repository.discardWorktree([file]);

    assert.ok(existsSync(file), "the file is back on disk");
    assert.deepEqual([...readFileSync(file)], [...committed]);
    assert.equal(r.git("status", "--porcelain").trim(), "", "nothing left to report for it");
  },
);

forEachAutocrlf(
  "discard turns a tracked file that became a symlink back into the file",
  async (r, t) => {
    const file = join(r.root, "config.txt");
    writeFileSync(join(r.root, "elsewhere.txt"), r.text("somewhere else\n"));
    writeFileSync(file, r.text("the committed file\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "a file to retype");
    rmSync(file);
    try {
      symlinkSync("elsewhere.txt", file);
    } catch {
      // Making a symlink on Windows needs a privilege this machine may not grant. The state
      // itself is what is under test, so without one there is nothing to assert.
      t.skip("this machine does not allow creating a symlink");
      return;
    }
    assert.match(r.git("status", "--porcelain"), /^ T config.txt/m, "a type change, unstaged");

    await r.repository.discardWorktree([file]);

    assert.ok(!lstatSync(file).isSymbolicLink(), "a regular file again, not a link");
    assert.equal(readFileSync(file, "utf8"), r.text("the committed file\n"));
    assert.equal(r.git("status", "--porcelain").trim(), "");
  },
);

forEachAutocrlf(
  "what Discard All selects restores every tracked change and leaves an untracked file alone",
  async (r) => {
    const modified = join(r.root, "modified.txt");
    const deleted = join(r.root, "deleted.txt");
    const untracked = join(r.root, "mine.txt");
    writeFileSync(modified, r.text("committed\n"));
    writeFileSync(deleted, r.text("committed too\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "two tracked files");
    writeFileSync(modified, r.text("edited\n"));
    rmSync(deleted);
    writeFileSync(untracked, r.text("work nobody asked Git about\n"));

    // The panel's own selection, over real status output: the tracked changes and no others.
    const entries = parseGitEntries(await r.repository.status(), r.root);
    const chosen = entries.filter(isDiscardable).map((entry) => entry.path);
    // Git spells the root with forward slashes, `join` with the platform's own separator.
    const slashed = (path: string) => path.replace(/\\/g, "/");
    assert.deepEqual(chosen.map(slashed).sort(), [deleted, modified].map(slashed).sort());

    await r.repository.discardWorktree(chosen);

    assert.equal(readFileSync(modified, "utf8"), r.text("committed\n"));
    assert.equal(readFileSync(deleted, "utf8"), r.text("committed too\n"));
    assert.equal(
      readFileSync(untracked, "utf8"),
      r.text("work nobody asked Git about\n"),
      "the untracked file is exactly where it was",
    );
    assert.equal(r.git("status", "--porcelain").trim(), "?? mine.txt");
  },
);
