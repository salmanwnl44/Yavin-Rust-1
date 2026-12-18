import assert from "node:assert/strict";
import { writeFileSync } from "node:fs";
import test from "node:test";
import { realRepo } from "./testing/realGit.ts";

/**
 * What `repo_state` reports for the three states GIT-12.2 added, driven by real Git rather than
 * by writing the files the native ladder reads.
 *
 * The Rust tests pin the *order* of the checks against hand-written files, which is where the
 * `am`-before-`rebase` bug lived. These pin something the ladder cannot be reasoned about
 * without: that real Git actually leaves the files the ladder looks for, in the situations the
 * panel will meet them. A ladder that is correctly ordered over files Git never writes is still
 * wrong.
 *
 * `repository.state()` goes through the native command, so these run only where the Tauri side
 * is reachable; `realRepo` arranges that.
 */

test("GIT-12.2 an interrupted `git am` reports `am`, not `rebase`", async () => {
  const repo = realRepo();
  try {
    const { git, repository, root } = repo;
    writeCommit(repo, "shared.txt", "base\n", "base");

    // A patch that will not apply: the branch it is applied to has different content.
    git("checkout", "-q", "-b", "patched");
    writeCommit(repo, "shared.txt", "from the patch\n", "patch commit");
    const patch = git("format-patch", "-1", "--stdout");
    git("checkout", "-q", "main");
    writeCommit(repo, "shared.txt", "diverged\n", "diverged");

    const mbox = `${root}/conflicting.patch`;
    writeFileSync(mbox, patch);
    // Fails: that is the point. `am` stops mid-apply and leaves `rebase-apply/applying`.
    try {
      git("am", "--3way", mbox);
    } catch {
      /* expected */
    }

    assert.equal(
      await repository.state(),
      "am",
      "reported as `rebase` before this, so the banner offered an Abort Rebase that fails",
    );

    // And the resolution Git offers for that state really is the one the panel now runs.
    const output = await repository.abort();
    assert.ok(typeof output === "string");
    assert.equal(await repository.state(), "", "the abort left no operation behind");
  } finally {
    repo.dispose();
  }
});

test("GIT-12.2 a running bisect reports `bisect`, and reset leaves it", async () => {
  const repo = realRepo();
  try {
    const { git, repository } = repo;
    writeCommit(repo, "a.txt", "one\n", "c1");
    writeCommit(repo, "a.txt", "two\n", "c2");
    writeCommit(repo, "a.txt", "three\n", "c3");

    git("bisect", "start");
    git("bisect", "bad", "HEAD");
    git("bisect", "good", "HEAD~2");

    assert.equal(await repository.state(), "bisect");

    // There is no continue for a bisect, and the refusal says what to do instead rather than
    // letting Git's generic argument error through.
    await assert.rejects(() => repository.continueOperation(), /mark the current commit/i);
    await assert.rejects(() => repository.skip(), /no commits to skip/i);

    // Abort is `git bisect reset`, which is what the banner's one button runs.
    await repository.abort();
    assert.equal(await repository.state(), "");
  } finally {
    repo.dispose();
  }
});

test("GIT-12.2 the gap between picks of a range reports `sequencer`", async () => {
  const repo = realRepo();
  try {
    const { git, repository } = repo;
    writeCommit(repo, "shared.txt", "a\n", "base");
    writeCommit(repo, "shared.txt", "a\nfrom c1\n", "c1");
    writeCommit(repo, "other2.txt", "o2\n", "c2");
    writeCommit(repo, "other3.txt", "o3\n", "c3");

    git("checkout", "-q", "-b", "side", "main~3");
    writeCommit(repo, "shared.txt", "a\nconflicting\n", "side");

    // The first pick of the range conflicts, so a sequence exists and has stopped.
    try {
      git("cherry-pick", "main~3..main");
    } catch {
      /* expected */
    }
    assert.equal(
      await repository.state(),
      "cherry-pick",
      "stopped *on* a pick: named as the pick, not as the sequence",
    );

    // The user resolves it and presses the panel's ordinary Commit, which is not `--continue`.
    // That clears CHERRY_PICK_HEAD while `sequencer/todo` still lists the remaining picks.
    writeFileSync(`${repo.root}/shared.txt`, repo.text("a\nresolved\n"));
    git("add", "-A");
    git("commit", "-qm", "resolved by hand");

    assert.equal(
      await repository.state(),
      "sequencer",
      "read as idle before this, so the panel offered a normal commit on a half-applied sequence",
    );

    // Nothing is mid-apply, so there is no commit to skip past -- and the message says so.
    await assert.rejects(() => repository.skip(), /no commit being applied/i);

    // Continuing resumes the remaining picks rather than starting anything new.
    await repository.continueOperation();
    assert.equal(await repository.state(), "");
    const log = git("log", "--oneline", "-4", "--format=%s").trim().split("\n");
    assert.deepEqual(
      log,
      ["c3", "c2", "resolved by hand", "side"],
      "the two picks that were still waiting landed on top of the hand-made commit",
    );
  } finally {
    repo.dispose();
  }
});

/** A file written and committed in one step, with the fixture's own line endings. */
function writeCommit(
  repo: ReturnType<typeof realRepo>,
  name: string,
  content: string,
  message: string,
): void {
  writeFileSync(`${repo.root}/${name}`, repo.text(content));
  repo.git("add", "-A");
  repo.git("commit", "-qm", message);
}
