import assert from "node:assert/strict";
import { writeFileSync, readFileSync } from "node:fs";
import { forEachAutocrlf } from "./testing/realGit.ts";
import type { RealRepo } from "./testing/realGit.ts";

/**
 * Real Git, real `Repository`: reading one side of a conflicted file, which is how
 * "Accept Ours"/"Accept Theirs" is implemented. Deliberately NOT `git restore --ours`:
 * see the Rust-side test `restore_ours_would_silently_discard_an_edit_which_is_why_it_stays_refused`.
 *
 * Under both line-ending configurations: a side is read with `cat-file --filters`, which applies
 * the same conversion a checkout would, so what the editor receives differs between them.
 */

/** Leaves the repository mid-merge with `a.txt` conflicted. */
function conflicted(r: RealRepo): string {
  const file = `${r.root}/a.txt`;
  writeFileSync(file, r.text("base\n"));
  r.git("add", "-A");
  r.git("commit", "-qm", "base");

  r.git("switch", "-qc", "incoming");
  writeFileSync(file, r.text("from the other branch\n"));
  r.git("commit", "-qam", "theirs");

  r.git("switch", "-q", "main");
  writeFileSync(file, r.text("from my branch\n"));
  r.git("commit", "-qam", "ours");

  // Expected to fail: that is the point.
  try {
    r.git("merge", "incoming");
  } catch {
    /* conflict */
  }
  return file;
}

forEachAutocrlf("each side of a conflicted file can be read back exactly", async (r) => {
  const file = conflicted(r);

  // The working tree holds conflict markers at this point, not either side.
  assert.match(readFileSync(file, "utf8"), /<<<<<<</);

  assert.equal(await r.repository.conflictSide(file, "ours"), r.text("from my branch\n"));
  assert.equal(await r.repository.conflictSide(file, "theirs"), r.text("from the other branch\n"));
});

forEachAutocrlf(
  "reading a side of a file that is not conflicted fails loudly instead of returning the index copy",
  async (r) => {
    // The failure mode that ruled out `git restore --ours`: there, a non-conflicted path is
    // silently overwritten from the index. Reading stage 2 of a path with no stages must
    // instead be an error the caller sees, so nothing is ever written over a live edit.
    const file = `${r.root}/b.txt`;
    writeFileSync(file, r.text("committed\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "b");
    writeFileSync(file, r.text("uncommitted edit\n"));

    await assert.rejects(() => r.repository.conflictSide(file, "ours"));
    assert.equal(readFileSync(file, "utf8"), r.text("uncommitted edit\n"), "the edit is untouched");
  },
);

forEachAutocrlf(
  "a conflicted side keeps content that looks like conflict markers or is non-ASCII",
  async (r) => {
    const file = `${r.root}/tricky.md`;
    writeFileSync(file, r.text("base\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "base");

    r.git("switch", "-qc", "incoming");
    writeFileSync(file, r.text("documentation: <<<<<<< is how a conflict starts — café\n"));
    r.git("commit", "-qam", "theirs");

    r.git("switch", "-q", "main");
    writeFileSync(file, r.text("mine\n"));
    r.git("commit", "-qam", "ours");
    try {
      r.git("merge", "incoming");
    } catch {
      /* conflict */
    }

    assert.equal(
      await r.repository.conflictSide(file, "theirs"),
      r.text("documentation: <<<<<<< is how a conflict starts — café\n"),
    );
  },
);
