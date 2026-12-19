import assert from "node:assert/strict";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { forEachAutocrlf } from "./testing/realGit.ts";
import type { RealRepo } from "./testing/realGit.ts";
import { parseUnifiedDiff } from "./diffHunks.ts";
import { parseGitEntries } from "./parsers/status.ts";

/**
 * Real-Git integration coverage for hunk-level staging (WS24, scope item 3).
 *
 * The patch builder is unit-tested on synthetic diffs in `diffHunks.test.ts`; this proves the
 * whole production path -- `Repository.diff()` -> `parseUnifiedDiff`/`buildPatch` ->
 * `git apply --cached` -- against the real `git` binary: selecting one hunk stages exactly that
 * hunk and leaves every other change of the same file untouched, and a patch that no longer
 * matches the file is refused rather than silently misapplied.
 *
 * Under both line-ending configurations. With `core.autocrlf=true` the working-tree file ends
 * every line in CRLF while the diff Git prints and the patch Git is handed back are in LF, so
 * the patch is applied to a file it does not textually match line for line.
 */

/** A 20-line file in this fixture's line endings; returns the absolute path. */
function seedFile(r: RealRepo, name: string): string {
  const abs = join(r.root, name);
  writeFileSync(abs, r.text(lines().join("\n") + "\n"));
  return abs;
}

function lines(): string[] {
  return Array.from({ length: 20 }, (_, i) => `L${String(i + 1).padStart(2, "0")}`);
}

/** Change the first and last line, leaving the middle untouched -> two separate hunks. */
function editTopAndBottom(r: RealRepo, abs: string): void {
  const edited = lines();
  edited[0] = "L01-top-changed";
  edited[19] = "L20-bottom-changed";
  writeFileSync(abs, r.text(edited.join("\n") + "\n"));
}

function entryFor(output: string, root: string, name: string) {
  const abs = join(root, name).replace(/\\/g, "/");
  return parseGitEntries(output, root).find((e) => e.path.replace(/\\/g, "/") === abs);
}

forEachAutocrlf(
  "staging one hunk stages exactly that change and leaves the file's other hunk unstaged",
  async (r) => {
    const abs = seedFile(r, "f.txt");
    r.git("add", "f.txt");
    r.git("commit", "-qm", "seed");
    editTopAndBottom(r, abs);

    const diff = await r.repository.diff(abs, false);
    const parsed = parseUnifiedDiff(diff);
    assert.equal(parsed.hunks.length, 2, "top and bottom edits should be two separate hunks");

    // Stage only the first hunk (the top-of-file change).
    await r.repository.stageHunks(abs, diff, [0], await r.repository.blobIds(abs));

    // The file is now partially staged: index modified AND worktree modified.
    const entry = entryFor(await r.repository.status(), r.root, "f.txt");
    assert.ok(entry, "f.txt should appear in status");
    assert.equal(entry!.index, "M");
    assert.equal(entry!.worktree, "M");

    // The staged diff holds only the top change; the bottom change stays unstaged.
    const staged = await r.repository.diff(abs, true);
    assert.match(staged, /L01-top-changed/);
    assert.doesNotMatch(staged, /L20-bottom-changed/);
    const unstaged = await r.repository.diff(abs, false);
    assert.match(unstaged, /L20-bottom-changed/);
    assert.doesNotMatch(unstaged, /L01-top-changed/);
  },
);

forEachAutocrlf(
  "unstaging one hunk returns exactly that change to the working tree, keeping the rest staged",
  async (r) => {
    const abs = seedFile(r, "f.txt");
    r.git("add", "f.txt");
    r.git("commit", "-qm", "seed");
    editTopAndBottom(r, abs);
    // Stage everything first.
    r.git("add", "f.txt");

    const staged = await r.repository.diff(abs, true);
    const parsed = parseUnifiedDiff(staged);
    assert.equal(parsed.hunks.length, 2);

    // Unstage only the bottom hunk.
    await r.repository.unstageHunks(abs, staged, [1], await r.repository.blobIds(abs));

    const entry = entryFor(await r.repository.status(), r.root, "f.txt");
    assert.equal(entry!.index, "M");
    assert.equal(entry!.worktree, "M");
    const stillStaged = await r.repository.diff(abs, true);
    assert.match(stillStaged, /L01-top-changed/);
    assert.doesNotMatch(stillStaged, /L20-bottom-changed/);
  },
);

forEachAutocrlf("discarding one hunk reverts only that region in the working tree", async (r) => {
  const abs = seedFile(r, "f.txt");
  r.git("add", "f.txt");
  r.git("commit", "-qm", "seed");
  editTopAndBottom(r, abs);

  const diff = await r.repository.diff(abs, false);
  // Discard the bottom hunk only; the top change must survive.
  await r.repository.discardHunks(abs, diff, [1], await r.repository.blobIds(abs));

  const after = await r.repository.diff(abs, false);
  assert.match(after, /L01-top-changed/, "the kept hunk must remain");
  assert.doesNotMatch(after, /L20-bottom-changed/, "the discarded hunk must be gone");

  // The patch was in LF whatever the fixture holds, so a file whose lines end in CRLF must come
  // out of `git apply` still ending them in CRLF -- every line of it, not only the patched one.
  const text = readFileSync(abs, "utf8");
  assert.deepEqual(
    { crlf: (text.match(/\r\n/g) ?? []).length, lf: (text.match(/(?<!\r)\n/g) ?? []).length },
    r.autocrlf ? { crlf: 20, lf: 0 } : { crlf: 0, lf: 20 },
    "applying a hunk leaves the file's line endings as this configuration has them",
  );
});

forEachAutocrlf(
  "a hunk patch that no longer matches the file is refused, not silently misapplied",
  async (r) => {
    const abs = seedFile(r, "f.txt");
    r.git("add", "f.txt");
    r.git("commit", "-qm", "seed");
    editTopAndBottom(r, abs);

    // Capture the diff and the ids together, as the UI does, then change the working file
    // underneath. GIT-12.4's check now refuses this before `git apply` is asked -- the message
    // below is the earlier refusal, and the test asserting `apply`'s own refusal still exists
    // below this one.
    const stale = await r.repository.diff(abs, false);
    const staleIds = await r.repository.blobIds(abs);
    writeFileSync(abs, r.text("completely different content\n"));

    await assert.rejects(
      r.repository.discardHunks(abs, stale, [0], staleIds),
      /out of date|no longer matches the file|patch does not apply/i,
    );
  },
);

forEachAutocrlf(
  "hunk staging works in a repository configured to write diffs without a/ and b/",
  async (r) => {
    // `diff.noprefix` (or `--no-prefix`) is a common personal setting: it makes `git diff`
    // write `--- f.txt` instead of `--- a/f.txt`. `git apply` does not read that setting, so
    // it cannot tell the file name from such a header and refuses the patch outright (GIT-7).
    r.git("config", "diff.noprefix", "true");
    const abs = seedFile(r, "f.txt");
    r.git("add", "f.txt");
    r.git("commit", "-qm", "seed");
    editTopAndBottom(r, abs);

    const diff = await r.repository.diff(abs, false);
    assert.match(diff, /^--- f\.txt$/m, "the configuration under test must take effect");
    await r.repository.stageHunks(abs, diff, [0], await r.repository.blobIds(abs));

    const staged = await r.repository.diff(abs, true);
    assert.match(staged, /L01-top-changed/);
    assert.doesNotMatch(staged, /L20-bottom-changed/);
  },
);

forEachAutocrlf(
  "hunk staging works in a repository configured with Git's mnemonic diff prefixes",
  async (r) => {
    // `diff.mnemonicPrefix` writes `i/` and `w/` (index and working tree) in place of `a/`
    // and `b/`; a nested path then also carries a prefix that is not the one `git apply`
    // documents. Pinned to `a/` and `b/` like every other patch this app applies.
    r.git("config", "diff.mnemonicPrefix", "true");
    const abs = seedFile(r, "f.txt");
    r.git("add", "f.txt");
    r.git("commit", "-qm", "seed");
    editTopAndBottom(r, abs);

    const diff = await r.repository.diff(abs, false);
    assert.match(diff, /^--- i\/f\.txt$/m, "the configuration under test must take effect");
    await r.repository.stageHunks(abs, diff, [0], await r.repository.blobIds(abs));

    assert.match(await r.repository.diff(abs, true), /L01-top-changed/);
  },
);

forEachAutocrlf(
  "GIT-12.4 a hunk action is refused when its diff is stale but the context still matches",
  async (r) => {
    // **The case `git apply` cannot catch.** Appending a line far from the clicked hunk leaves
    // that hunk's context lines byte-identical, so the patch applies cleanly -- against a file
    // the user never saw. Before this, the action went through and staged a hunk computed from
    // bytes that no longer existed.
    const abs = join(r.root, "f.txt");
    writeFileSync(abs, r.text(Array.from({ length: 40 }, (_v, i) => `L${i}\n`).join("")));
    r.git("add", "-A");
    r.git("commit", "-qm", "seed");
    writeFileSync(
      abs,
      r.text(
        Array.from({ length: 40 }, (_v, i) => (i === 0 ? "L0-changed\n" : `L${i}\n`)).join(""),
      ),
    );

    const diff = await r.repository.diff(abs, false);
    const expected = await r.repository.blobIds(abs);
    assert.ok(expected.worktree, "the working tree has bytes to name");

    // Far from the hunk at the top: its three context lines are untouched.
    writeFileSync(
      abs,
      r.text(
        Array.from({ length: 40 }, (_v, i) => (i === 0 ? "L0-changed\n" : `L${i}\n`)).join("") +
          "appended far away\n",
      ),
    );

    await assert.rejects(
      r.repository.stageHunks(abs, diff, [0], expected),
      /out of date/,
      "a stale diff must be refused even when its context still matches",
    );
    // And the index is untouched: refused, not half-applied.
    const entry = entryFor(await r.repository.status(), r.root, "f.txt");
    assert.equal(entry!.index, " ", "nothing was staged");

    // Proof the refusal is about staleness and not about the patch: with the ids re-read, the
    // very same patch text applies. So the guard is not simply rejecting this patch shape.
    await r.repository.stageHunks(abs, diff, [0], await r.repository.blobIds(abs));
    assert.equal(entryFor(await r.repository.status(), r.root, "f.txt")!.index, "M");
  },
);

forEachAutocrlf("GIT-12.4 unstaging is judged on the index alone", async (r) => {
  // Editing the working tree does not invalidate unstaging something already staged: the staged
  // diff is HEAD against the index, and the working tree has no part in it. Comparing a side the
  // action never reads would refuse work that is perfectly safe.
  const abs = join(r.root, "f.txt");
  writeFileSync(abs, r.text("one\ntwo\nthree\n"));
  r.git("add", "-A");
  r.git("commit", "-qm", "seed");
  writeFileSync(abs, r.text("one-changed\ntwo\nthree\n"));
  r.git("add", "-A");

  const staged = await r.repository.diff(abs, true);
  const expected = await r.repository.blobIds(abs);

  // The working tree moves on; the index does not.
  writeFileSync(abs, r.text("one-changed\ntwo\nthree\nfour\n"));

  await r.repository.unstageHunks(abs, staged, [0], expected);
  assert.equal(
    entryFor(await r.repository.status(), r.root, "f.txt")!.index,
    " ",
    "the unstage went through despite the working tree having changed",
  );

  // But an index that *has* moved does refuse, which is the side unstaging reads.
  writeFileSync(abs, r.text("something else entirely\n"));
  r.git("add", "-A");
  await assert.rejects(r.repository.unstageHunks(abs, staged, [0], expected), /out of date/);
});

forEachAutocrlf(
  "GIT-12.4 the blob ids are the ones Git holds, and absence is a value",
  async (r) => {
    const abs = join(r.root, "f.txt");
    writeFileSync(abs, r.text("one\n"));

    // Untracked: no index entry, but the working tree can still be hashed.
    const untracked = await r.repository.blobIds(abs);
    assert.equal(untracked.index, "", "an untracked path has no index blob");
    assert.match(untracked.worktree, /^[0-9a-f]{40,64}$/, "and its bytes still have an id");

    r.git("add", "-A");
    r.git("commit", "-qm", "seed");
    const committed = await r.repository.blobIds(abs);
    assert.equal(
      committed.index,
      committed.worktree,
      "unmodified: the index and the working tree name the same bytes",
    );
    // The id is Git's own, not something computed here.
    assert.equal(committed.index, r.git("rev-parse", "HEAD:f.txt").trim());

    // Deleted from the working tree but still in the index: the other asymmetry, and a state a
    // diff can go stale *into* rather than an error.
    rmSync(abs);
    const deleted = await r.repository.blobIds(abs);
    assert.equal(deleted.worktree, "", "nothing to hash");
    assert.equal(deleted.index, committed.index, "the index still holds it");
  },
);

// --- GIT-15.2: the user's diff.context cannot break Yavin's own patches -------------------------

forEachAutocrlf(
  "GIT-15.2 staging one hunk still applies in a repository configured for zero context",
  async (r) => {
    // `diff.context = 0` is a preference about *reading* diffs. It used to change what Yavin
    // *produced*: `Repository.diff()` returned a zero-context patch, and `git apply` refuses one
    // of those unless told `--unidiff-zero`, so staging a hunk failed outright. `-U3` is pinned
    // in `diff()` now, so the configuration no longer reaches the patch.
    //
    // Set on this fixture alone rather than on the shared one: every other test in this file is
    // about the patch path under Git's default, and should stay that way.
    r.git("config", "diff.context", "0");
    const abs = seedFile(r, "f.txt");
    r.git("add", "f.txt");
    r.git("commit", "-qm", "seed");
    editTopAndBottom(r, abs);

    const diff = await r.repository.diff(abs, false);
    // Three lines of context either side, whatever the repository asked for: the hunk header
    // says so, and it is the header `buildFilePatch` copies into the patch.
    assert.match(diff, /^@@ -1,4 \+1,4 @@/m);
    const parsed = parseUnifiedDiff(diff);
    assert.equal(parsed.hunks.length, 2, "still two hunks, not two zero-context ones");

    await r.repository.stageHunks(abs, diff, [1], await r.repository.blobIds(abs));

    // Exactly the hunk that was chosen, and the other left in the working tree.
    const staged = await r.repository.diff(abs, true);
    assert.match(staged, /L20-bottom-changed/);
    assert.doesNotMatch(staged, /L01-top-changed/);
    const unstaged = await r.repository.diff(abs, false);
    assert.match(unstaged, /L01-top-changed/);
    assert.doesNotMatch(unstaged, /L20-bottom-changed/);
  },
);

forEachAutocrlf(
  "GIT-15.2 discarding one hunk still reverts only that hunk with zero context configured",
  async (r) => {
    // The same patch path in the other direction (`git apply -R`).
    //
    // Measured, not assumed: this one passes with or without the `-U3` pin, so unlike the
    // staging case above it is not evidence for the fix. A reverse apply of this shape happens
    // to survive zero context where the forward apply does not. Kept anyway, because "discard
    // one hunk still discards one hunk" is a claim worth holding whatever the configuration --
    // the failure mode on the other side of this is reverting the wrong region of a file.
    r.git("config", "diff.context", "0");
    const abs = seedFile(r, "f.txt");
    r.git("add", "f.txt");
    r.git("commit", "-qm", "seed");
    editTopAndBottom(r, abs);

    const diff = await r.repository.diff(abs, false);
    await r.repository.discardHunks(abs, diff, [1], await r.repository.blobIds(abs));

    const onDisk = readFileSync(abs, "utf8");
    assert.match(onDisk, /L01-top-changed/, "the hunk that was kept is still there");
    assert.doesNotMatch(onDisk, /L20-bottom-changed/, "the discarded hunk is gone");
    assert.match(onDisk, /L20\b/, "and the line it reverted to is back");
  },
);

forEachAutocrlf(
  "GIT-15.2 a commit's file diff is cut into the same hunks as a working-tree one",
  async (r) => {
    // Both feed `parseUnifiedDiff` and the same viewer. With the context read from the
    // repository, a commit's diff and a working-tree diff of the same change disagreed about
    // hunk boundaries, so the hunks the view numbered depended on which of the two it was
    // showing.
    r.git("config", "diff.context", "0");
    const abs = seedFile(r, "f.txt");
    r.git("add", "f.txt");
    r.git("commit", "-qm", "seed");
    editTopAndBottom(r, abs);

    const working = parseUnifiedDiff(await r.repository.diff(abs, false));
    r.git("add", "f.txt");
    r.git("commit", "-qm", "edit");
    const hash = r.git("rev-parse", "HEAD").trim();
    const committed = parseUnifiedDiff(await r.repository.commitFileDiff(hash, "f.txt"));

    assert.equal(committed.hunks.length, working.hunks.length, "the same number of hunks");
    assert.deepEqual(
      committed.hunks.map((h) => h.header),
      working.hunks.map((h) => h.header),
      "and the same boundaries",
    );
  },
);
