import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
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
    await r.repository.stageHunks(diff, [0]);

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
    await r.repository.unstageHunks(staged, [1]);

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
  await r.repository.discardHunks(diff, [1]);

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

    // Capture the diff, then change the working file underneath so the reverse patch's
    // context no longer matches.
    const stale = await r.repository.diff(abs, false);
    writeFileSync(abs, r.text("completely different content\n"));

    await assert.rejects(
      r.repository.discardHunks(stale, [0]),
      /no longer matches the file|patch does not apply/i,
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
    await r.repository.stageHunks(diff, [0]);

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
    await r.repository.stageHunks(diff, [0]);

    assert.match(await r.repository.diff(abs, true), /L01-top-changed/);
  },
);
