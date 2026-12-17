/**
 * The dedicated conflict editor's view-model against **real Git** (WS10): wire a session to a real
 * conflicted repository (sides from the index stages, Result from the working tree, apply = write,
 * stage = the index-verifying `resolveFile`), resolve it, `complete()`, and confirm the **index has
 * no unmerged stages** afterward.
 *
 * Under both line-ending configurations, since every side the session shows and the Result it
 * writes come from Git's own conversion of them.
 */
import assert from "node:assert/strict";
import { existsSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { createConflictSession } from "./conflictSession.ts";
import { forEachAutocrlf, type RealRepo } from "./testing/realGit.ts";

const settle = () => new Promise((r) => setTimeout(r, 0));

forEachAutocrlf(
  "a session resolves a real both-modified conflict and leaves the index clean (real git)",
  async (r) => {
    const file = join(r.root, "a.txt");
    writeFileSync(file, r.text("line 1\nshared\nline 3\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "base");
    r.git("switch", "-qc", "feature");
    writeFileSync(file, r.text("line 1\ntheirs\nline 3\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "theirs");
    r.git("switch", "-q", "main");
    writeFileSync(file, r.text("line 1\nours\nline 3\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "ours");
    try {
      r.git("merge", "feature");
    } catch {
      /* expected conflict */
    }

    const session = createConflictSession({
      path: file,
      code: "UU",
      loadResult: async () => readFileSync(file, "utf8"),
      liveResult: async () => readFileSync(file, "utf8"),
      loadSide: async (side) =>
        side === "base"
          ? r.repository.conflictBase(file)
          : r.repository.conflictSide(file, side === "current" ? "ours" : "theirs"),
      apply: async (text) => writeFileSync(file, text),
      stageResolved: async () => r.repository.resolveFile(file),
      keepFile: async () => r.repository.resolveFile(file),
      removeFromIndex: async (fromDisk) => {
        await r.repository.removeFromIndex(file);
        if (fromDisk) rmSync(file, { force: true });
      },
    });
    await settle();

    const state = session.getState();
    assert.equal(state.classification?.type, "both-modified");
    assert.equal(state.sides.base, r.text("line 1\nshared\nline 3\n"));
    assert.equal(state.sides.current, r.text("line 1\nours\nline 3\n"));
    assert.equal(state.sides.incoming, r.text("line 1\ntheirs\nline 3\n"));
    assert.deepEqual(await r.repository.unmergedStages(file), [1, 2, 3]);

    session.choose(0, "both"); // current then incoming
    assert.equal(session.getState().ready, true);
    const ok = await session.complete();
    assert.equal(ok, true);
    assert.equal(session.getState().status, "done");

    // The working tree holds the resolved content and the index is no longer conflicted.
    assert.equal(readFileSync(file, "utf8"), r.text("line 1\nours\ntheirs\nline 3\n"));
    assert.deepEqual(await r.repository.unmergedStages(file), []);
    session.dispose();
  },
);

/**
 * GIT-11.3: a session over a real file-level conflict, resolved by its file-level action, with
 * `git ls-files -u` empty afterwards and Continue (`git commit`) actually succeeding.
 *
 * The point of doing this against real Git is that the *codes* are Git's. A rename/rename merge
 * and a modify/delete merge are the two cheap ways to produce the five states, and which code
 * each one yields is Git's decision, not something a fixture can assert into being.
 */

/** Builds `session` wired to `file` in `r`, as `App.tsx` does. */
function sessionFor(r: RealRepo, file: string, code: string) {
  const deleted: string[] = [];
  const session = createConflictSession({
    path: file,
    code,
    loadResult: async () => readFileSync(file, "utf8"),
    liveResult: async () => readFileSync(file, "utf8"),
    loadSide: async (side) =>
      side === "base"
        ? r.repository.conflictBase(file)
        : r.repository.conflictSide(file, side === "current" ? "ours" : "theirs"),
    apply: async (text) => writeFileSync(file, text),
    stageResolved: async () => r.repository.resolveFile(file),
    keepFile: async () => r.repository.resolveFile(file),
    removeFromIndex: async (fromDisk) => {
      await r.repository.removeFromIndex(file);
      if (fromDisk) {
        rmSync(file, { force: true });
        deleted.push(file);
      }
    },
  });
  return { session, deleted };
}

/** The status code Git gives for `relative`, or "" when it is not in status at all. */
async function codeOf(r: RealRepo, relative: string): Promise<string> {
  const out = await r.repository.status();
  for (const record of out.split("\0")) {
    if (record.slice(3) === relative) return record.slice(0, 2);
  }
  return "";
}

forEachAutocrlf(
  "a modify/delete merge gives UD and DU, and each resolves either way",
  async (r) => {
    // One file each side keeps, one each side deletes, so one merge produces both codes.
    const theyDelete = join(r.root, "they-delete.txt");
    const weDelete = join(r.root, "we-delete.txt");
    writeFileSync(theyDelete, r.text("original\n"));
    writeFileSync(weDelete, r.text("original\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "base");

    r.git("switch", "-qc", "feature");
    rmSync(theyDelete);
    writeFileSync(weDelete, r.text("they changed it\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "theirs");

    r.git("switch", "-q", "-");
    writeFileSync(theyDelete, r.text("we changed it\n"));
    rmSync(weDelete);
    r.git("add", "-A");
    r.git("commit", "-qm", "ours");
    try {
      r.git("merge", "feature");
    } catch {
      /* expected conflict */
    }

    // Git's own codes, not an assumption.
    assert.equal(await codeOf(r, "they-delete.txt"), "UD", "they deleted, we modified");
    assert.equal(await codeOf(r, "we-delete.txt"), "DU", "we deleted, they modified");

    // UD: keep the file. It stays on disk, staged with our content, and leaves no unmerged stage.
    const keep = sessionFor(r, theyDelete, "UD");
    await settle();
    assert.equal(keep.session.getState().ready, true, "ready with no regions");
    assert.equal(await keep.session.resolveFileLevel("keep-file"), true);
    assert.deepEqual(await r.repository.unmergedStages(theyDelete), []);
    assert.match(readFileSync(theyDelete, "utf8"), /we changed it/);
    assert.deepEqual(keep.deleted, [], "keeping a file deletes nothing");
    keep.session.dispose();

    // DU: delete the file. It goes from the index and from disk.
    const drop = sessionFor(r, weDelete, "DU");
    await settle();
    assert.equal(await drop.session.resolveFileLevel("delete-file"), true);
    assert.deepEqual(await r.repository.unmergedStages(weDelete), []);
    assert.equal(existsSync(weDelete), false, "and it is gone from disk");
    assert.deepEqual(drop.deleted, [weDelete]);
    drop.session.dispose();

    // Both resolved, so the merge can be finished -- which is what this issue is for. `git
    // commit` with an unmerged stage in the index refuses, so this succeeding *is* the assertion
    // that Continue is no longer blocked.
    //
    // Neither path is in status any more, and for this one that is not an oversight: we modified
    // it on our branch and committed it, so staging our version stages what HEAD already has.
    assert.equal(await codeOf(r, "they-delete.txt"), "", "resolved to what HEAD already holds");
    r.git("-c", "user.name=T", "-c", "user.email=t@e", "commit", "-qm", "merged");
    assert.equal(await codeOf(r, "they-delete.txt"), "", "and the merge is committed");
    assert.equal(existsSync(theyDelete), true, "the kept file is still there afterwards");
  },
);

forEachAutocrlf("a modify/delete merge resolved the other way round also commits", async (r) => {
  const file = join(r.root, "a.txt");
  writeFileSync(file, r.text("original\n"));
  r.git("add", "-A");
  r.git("commit", "-qm", "base");
  r.git("switch", "-qc", "feature");
  rmSync(file);
  r.git("add", "-A");
  r.git("commit", "-qm", "they deleted it");
  r.git("switch", "-q", "-");
  writeFileSync(file, r.text("we changed it\n"));
  r.git("add", "-A");
  r.git("commit", "-qm", "we changed it");
  try {
    r.git("merge", "feature");
  } catch {
    /* expected conflict */
  }
  assert.equal(await codeOf(r, "a.txt"), "UD");

  // The same conflict, resolved by letting the deletion stand.
  const { session, deleted } = sessionFor(r, file, "UD");
  await settle();
  assert.equal(await session.resolveFileLevel("delete-file"), true);
  assert.deepEqual(await r.repository.unmergedStages(file), []);
  assert.equal(existsSync(file), false);
  assert.deepEqual(deleted, [file]);
  r.git("-c", "user.name=T", "-c", "user.email=t@e", "commit", "-qm", "merged");
  assert.equal(await codeOf(r, "a.txt"), "", "the merge is finished");
  session.dispose();
});

forEachAutocrlf(
  "a rename/rename merge gives DD, AU and UA, and each is resolved and committed",
  async (r) => {
    // Renaming one file to two different names on two branches: Git reports the original as
    // both-deleted and each new name as added by one side.
    const original = join(r.root, "original.txt");
    writeFileSync(original, r.text("content\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "base");

    r.git("switch", "-qc", "feature");
    r.git("mv", "original.txt", "theirs.txt");
    r.git("commit", "-qm", "their name");

    r.git("switch", "-q", "-");
    r.git("mv", "original.txt", "ours.txt");
    r.git("commit", "-qm", "our name");
    try {
      r.git("merge", "feature");
    } catch {
      /* expected conflict */
    }

    // What Git actually says. If a Git version changes this, the test says so rather than passing
    // on an assumption about DD being producible this way.
    const code = await codeOf(r, "original.txt");
    assert.equal(code, "DD", `the original is both-deleted; status said ${JSON.stringify(code)}`);

    const { session, deleted } = sessionFor(r, original, "DD");
    await settle();
    const state = session.getState();
    assert.equal(state.classification?.type, "both-deleted");
    assert.equal(state.regions.length, 0, "nothing in the file to merge -- there is no file");
    assert.equal(state.ready, true, "and the session is ready anyway");

    assert.equal(await session.resolveFileLevel("confirm-deletion"), true);
    assert.deepEqual(await r.repository.unmergedStages(original), []);
    assert.deepEqual(deleted, [], "there was no file to delete, and none was asked for");
    assert.equal(await codeOf(r, "original.txt"), "", "gone from status entirely");
    session.dispose();

    // The same merge produces the added-by-one-side states for the two new names, which is the
    // cheapest way to get a real AU and UA -- so they are resolved here too rather than in a
    // merge of their own.
    const ours = join(r.root, "ours.txt");
    const theirs = join(r.root, "theirs.txt");
    assert.equal(await codeOf(r, "ours.txt"), "AU", "we added this name");
    assert.equal(await codeOf(r, "theirs.txt"), "UA", "they added that one");

    // AU: keep what we added.
    const keepOurs = sessionFor(r, ours, "AU");
    await settle();
    assert.equal(keepOurs.session.getState().classification?.type, "added-by-us");
    assert.equal(keepOurs.session.getState().ready, true);
    assert.equal(await keepOurs.session.resolveFileLevel("keep-file"), true);
    assert.deepEqual(await r.repository.unmergedStages(ours), []);
    assert.equal(existsSync(ours), true);
    keepOurs.session.dispose();

    // UA: let theirs go.
    const dropTheirs = sessionFor(r, theirs, "UA");
    await settle();
    assert.equal(dropTheirs.session.getState().classification?.type, "added-by-them");
    assert.equal(await dropTheirs.session.resolveFileLevel("delete-file"), true);
    assert.deepEqual(await r.repository.unmergedStages(theirs), []);
    assert.equal(existsSync(theirs), false);
    dropTheirs.session.dispose();

    // All three paths resolved: the merge commits, so Continue is unblocked for a rename/rename
    // conflict -- the case that could not be cleared at all before.
    r.git("-c", "user.name=T", "-c", "user.email=t@e", "commit", "-qm", "merged");
    assert.equal(await codeOf(r, "ours.txt"), "", "the merge is finished");
  },
);

forEachAutocrlf(
  "a both-added with differing text has regions, so the whole-side choices are refused",
  async (r) => {
    // An unrelated-histories merge: each side added a file of the same name with different content
    // and no common ancestor, which Git reports as added on one side where only one side has it.
    writeFileSync(join(r.root, "base.txt"), r.text("base\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "base");
    r.git("switch", "-qc", "feature");
    writeFileSync(join(r.root, "theirs-only.txt"), r.text("theirs\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "they added it");
    r.git("switch", "-q", "-");
    // We add a *different* file, so the merge is clean for that one; then we cherry-pick a change
    // that conflicts on theirs-only.txt by adding it ourselves with other content.
    writeFileSync(join(r.root, "theirs-only.txt"), r.text("ours\n"));
    r.git("add", "-A");
    r.git("commit", "-qm", "we added it too");
    try {
      r.git("merge", "feature");
    } catch {
      /* expected conflict */
    }

    const file = join(r.root, "theirs-only.txt");
    const code = await codeOf(r, "theirs-only.txt");
    // Both sides added it with no base: Git reports AA. With differing text it has markers, so it
    // is a normal merge -- which is exactly the boundary this issue draws, and worth pinning.
    assert.equal(code, "AA", `status said ${JSON.stringify(code)}`);
    const { session } = sessionFor(r, file, code);
    await settle();
    assert.ok(
      session.getState().regions.length > 0,
      "a both-added with differing text has regions, so it is not file-level",
    );
    // And the whole-side choices are refused for it, so no content is thrown away by a button that
    // looked applicable.
    assert.equal(await session.resolveFileLevel("keep-ours"), false);
    assert.deepEqual(await r.repository.unmergedStages(file), [2, 3], "still conflicted");
    session.dispose();
  },
);
