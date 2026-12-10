import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { realRepo } from "./testing/realGit.ts";

/**
 * `stash@{N}` names a position in the stash list, not a stash: pushing a stash from a terminal
 * or a sibling worktree puts a new entry at 0 and moves every other entry down one. The panel
 * acts on the index it read when the list was last refreshed, so Apply, Pop and Drop used to
 * reach whatever had taken that position -- "Drop" on the row the user read, confirmed by its
 * own message, deleted the stash somebody had just pushed (GIT-7). Each action now checks the
 * stash it is about to touch is still the one that was shown, and re-resolves its index or
 * refuses.
 */

/** A repository with one commit and `f.txt` tracked. */
function seeded() {
  const r = realRepo();
  writeFileSync(join(r.root, "f.txt"), "base\n");
  r.git("add", "f.txt");
  r.git("commit", "-qm", "seed");
  return r;
}

/** Stashes `content` under `message`, straight through Git as another window would. */
function stashExternally(r: ReturnType<typeof seeded>, content: string, message: string) {
  writeFileSync(join(r.root, "f.txt"), content);
  r.git("stash", "push", "-qm", message);
}

test("dropping a stash drops the one that was listed, not whatever now holds its index", async () => {
  const r = seeded();
  try {
    stashExternally(r, "first work\n", "first");
    // The panel lists "first" at stash@{0}. Another window stashes, which moves it to 1.
    stashExternally(r, "second work\n", "second");

    await r.repository.stashDrop(0, "first");

    const list = r.git("stash", "list");
    assert.doesNotMatch(list, /first/, "the stash the user chose should be gone");
    assert.match(list, /second/, "the stash pushed meanwhile must survive");
  } finally {
    r.dispose();
  }
});

test("applying a stash restores the work that was listed, not another stash's", async () => {
  const r = seeded();
  try {
    stashExternally(r, "first work\n", "first");
    stashExternally(r, "second work\n", "second");

    await r.repository.stashApply(0, "first");

    assert.equal(readFileSync(join(r.root, "f.txt"), "utf8"), "first work\n");
  } finally {
    r.dispose();
  }
});

test("a stash action is refused when the listed stash is no longer there", async () => {
  const r = seeded();
  try {
    stashExternally(r, "first work\n", "first");
    // Both happen behind the panel's back: "first" is gone and something else is at 0.
    r.git("stash", "drop", "-q", "stash@{0}");
    stashExternally(r, "second work\n", "second");

    await assert.rejects(r.repository.stashDrop(0, "first"), /stash list/i);
    assert.match(r.git("stash", "list"), /second/, "nothing else may be dropped instead");
  } finally {
    r.dispose();
  }
});
