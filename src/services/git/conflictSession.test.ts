/**
 * The dedicated conflict editor's view-model (WS10): loading sides, per-region choice (revisable),
 * progress/readiness, unavailable-side gating, the stale-resolution refusal, and the complete flow
 * (write → stage). Deterministic fakes; the real index transition is covered in the realgit test.
 */
import assert from "node:assert/strict";
import test from "node:test";
import { createConflictSession, type ConflictSessionDeps } from "./conflictSession.ts";

const settle = () => new Promise((r) => setTimeout(r, 0));
const RESULT = "a\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> f\nb\n";

function deps(over: Partial<ConflictSessionDeps> = {}): ConflictSessionDeps {
  return {
    path: "/w/a.txt",
    code: "UU",
    loadResult: async () => RESULT,
    loadSide: async (side) =>
      ({ current: "a\nours\nb\n", incoming: "a\ntheirs\nb\n", base: "a\nshared\nb\n" })[side]!,
    liveResult: async () => RESULT,
    apply: async () => {},
    stageResolved: async () => {},
    keepFile: async () => {},
    removeFromIndex: async () => {},
    ...over,
  };
}

test("loads the three sides and the regions; starts unresolved", async () => {
  const s = createConflictSession(deps());
  await settle();
  const state = s.getState();
  assert.equal(state.status, "ready");
  assert.equal(state.classification?.type, "both-modified");
  assert.deepEqual(
    [state.sides.current, state.sides.incoming, state.sides.base],
    ["a\nours\nb\n", "a\ntheirs\nb\n", "a\nshared\nb\n"],
  );
  assert.equal(state.regions.length, 1);
  assert.deepEqual(state.progress, { total: 1, resolved: 0, unresolved: 1 });
  assert.equal(state.ready, false);
  s.dispose();
});

test("choosing a side resolves a region; choices are revisable", async () => {
  const s = createConflictSession(deps());
  await settle();
  s.choose(0, "incoming");
  assert.equal(s.getState().resultText, "a\ntheirs\nb\n");
  assert.equal(s.getState().ready, true);
  // Revise the decision.
  s.choose(0, "both");
  assert.equal(s.getState().resultText, "a\nours\ntheirs\nb\n");
  s.dispose();
});

test("canAccept gates actions by which sides exist", async () => {
  const uu = createConflictSession(deps());
  await settle();
  assert.equal(uu.canAccept("base"), true, "both-modified has a base");
  uu.dispose();
  // Added-by-us (AU): only the current side exists.
  const au = createConflictSession(
    deps({
      code: "AU",
      loadSide: async (side) =>
        side === "current" ? "ours\n" : Promise.reject(new Error("no side")),
    }),
  );
  await settle();
  assert.equal(au.canAccept("current"), true);
  assert.equal(au.canAccept("incoming"), false);
  assert.equal(au.canAccept("base"), false);
  assert.equal(au.canAccept("both"), false);
  au.dispose();
});

test("complete refuses while a region is unresolved, and does not write", async () => {
  let applied = false;
  const s = createConflictSession(deps({ apply: async () => void (applied = true) }));
  await settle();
  const ok = await s.complete();
  assert.equal(ok, false);
  assert.equal(applied, false, "nothing written while unresolved");
  assert.match(s.getState().error ?? "", /Resolve every/);
  s.dispose();
});

test("complete writes the resolved Result then stages it, in order", async () => {
  const calls: string[] = [];
  let written = "";
  const s = createConflictSession(
    deps({
      apply: async (text) => {
        written = text;
        calls.push("apply");
      },
      stageResolved: async () => void calls.push("stage"),
    }),
  );
  await settle();
  s.choose(0, "current");
  const ok = await s.complete();
  assert.equal(ok, true);
  assert.equal(written, "a\nours\nb\n", "the resolved text is written");
  assert.deepEqual(calls, ["apply", "stage"], "write before stage");
  assert.equal(s.getState().status, "done");
  s.dispose();
});

test("a stale file (changed since it opened) refuses the resolution and writes nothing", async () => {
  let applied = false;
  const s = createConflictSession(
    deps({
      liveResult: async () => RESULT + "edited\n", // changed under us
      apply: async () => void (applied = true),
    }),
  );
  await settle();
  s.choose(0, "incoming");
  const ok = await s.complete();
  assert.equal(ok, false);
  assert.equal(applied, false);
  assert.match(s.getState().error ?? "", /changed since/);
  s.dispose();
});

test("a failed stage surfaces the error and does not claim success", async () => {
  const s = createConflictSession(
    deps({ stageResolved: async () => Promise.reject(new Error("Still conflicted: stage 3")) }),
  );
  await settle();
  s.choose(0, "both");
  const ok = await s.complete();
  assert.equal(ok, false);
  assert.match(s.getState().error ?? "", /Still conflicted/);
  assert.notEqual(s.getState().status, "done");
  s.dispose();
});

test("GIT-11.3 a both-deleted conflict is ready with no regions and confirms the deletion", async () => {
  // The dead end: `ready` needed at least one region, so `complete()` was unreachable for a DD
  // conflict and Continue stayed disabled for the whole merge.
  const calls: string[] = [];
  const s = createConflictSession(
    deps({
      code: "DD",
      // Both sides deleted it, so there is nothing on disk to read.
      loadResult: async () => {
        throw new Error("no such file");
      },
      liveResult: async () => {
        throw new Error("no such file");
      },
      loadSide: async () => {
        throw new Error("no such stage");
      },
      apply: async () => void calls.push("apply"),
      stageResolved: async () => void calls.push("stageResolved"),
      keepFile: async () => void calls.push("keepFile"),
      removeFromIndex: async (fromDisk) => void calls.push(`removeFromIndex:${fromDisk}`),
    }),
  );
  await settle();
  const state = s.getState();
  assert.equal(state.classification?.type, "both-deleted");
  assert.equal(state.classification?.fileLevel, true);
  assert.equal(state.regions.length, 0);
  assert.equal(state.ready, true, "ready with nothing to merge: there is only a choice to make");

  assert.equal(await s.resolveFileLevel("confirm-deletion"), true);
  // Only the index is touched, and the working tree is never written or read.
  assert.deepEqual(calls, ["removeFromIndex:false"]);
  assert.equal(s.getState().status, "done");
  s.dispose();
});

test("GIT-11.3 a deleted-by-them conflict can keep the file or delete it", async () => {
  for (const [choice, expected] of [
    ["keep-file", ["keepFile"]],
    ["delete-file", ["removeFromIndex:true"]],
  ] as const) {
    const calls: string[] = [];
    const s = createConflictSession(
      deps({
        code: "UD",
        // We kept it, so there is a file, with no markers in it.
        loadResult: async () => "ours\n",
        liveResult: async () => "ours\n",
        loadSide: async () => "ours\n",
        apply: async () => void calls.push("apply"),
        stageResolved: async () => void calls.push("stageResolved"),
        keepFile: async () => void calls.push("keepFile"),
        removeFromIndex: async (fromDisk) => void calls.push(`removeFromIndex:${fromDisk}`),
      }),
    );
    await settle();
    assert.equal(s.getState().classification?.type, "deleted-by-them");
    assert.equal(s.getState().ready, true);
    assert.equal(await s.resolveFileLevel(choice), true, choice);
    assert.deepEqual(calls, [...expected], choice);
    s.dispose();
  }
});

test("GIT-11.3 a binary both-added takes one side whole, through the apply-then-stage path", async () => {
  const calls: string[] = [];
  const s = createConflictSession(
    deps({
      code: "AA",
      // Git wrote no markers: two whole sides and nothing to merge in place.
      loadResult: async () => "binary-ish\n",
      liveResult: async () => "binary-ish\n",
      loadSide: async (side) => `${side}-content\n`,
      apply: async (text) => void calls.push(`apply:${text.trim()}`),
      stageResolved: async () => void calls.push("stageResolved"),
      keepFile: async () => void calls.push("keepFile"),
      removeFromIndex: async (fromDisk) => void calls.push(`removeFromIndex:${fromDisk}`),
    }),
  );
  await settle();
  assert.equal(s.getState().regions.length, 0);

  assert.equal(await s.resolveFileLevel("keep-theirs"), true);
  // The incoming side is written and then staged -- the same path the panel's Theirs uses, so a
  // resolution started here and one started from the row leave the same index.
  assert.deepEqual(calls, ["apply:incoming-content", "stageResolved"]);
  s.dispose();
});

test("GIT-11.3 a choice the conflict does not offer is refused, not performed", async () => {
  const calls: string[] = [];
  const s = createConflictSession(
    deps({
      code: "UU", // a real merge: no file-level action applies at all
      keepFile: async () => void calls.push("keepFile"),
      removeFromIndex: async (fromDisk) => void calls.push(`removeFromIndex:${fromDisk}`),
      apply: async () => void calls.push("apply"),
      stageResolved: async () => void calls.push("stageResolved"),
    }),
  );
  await settle();
  assert.equal(await s.resolveFileLevel("confirm-deletion"), false);
  assert.deepEqual(calls, [] as string[], "nothing was done");
  assert.match(s.getState().error ?? "", /cannot be resolved/);

  // And a both-added that *does* have markers is a merge too, so the whole-side choices are
  // refused there as well -- otherwise pressing one would throw away the other side's content.
  const withMarkers = createConflictSession(
    deps({
      code: "AA",
      apply: async () => void calls.push("apply"),
      stageResolved: async () => void calls.push("stageResolved"),
      keepFile: async () => void calls.push("keepFile"),
      removeFromIndex: async () => void calls.push("removeFromIndex"),
    }),
  );
  await settle();
  assert.ok(withMarkers.getState().regions.length > 0, "the default fixture has markers");
  assert.equal(await withMarkers.resolveFileLevel("keep-ours"), false);
  assert.deepEqual(calls, [] as string[]);
  s.dispose();
  withMarkers.dispose();
});

test("GIT-11.3 a file that changed since the editor opened refuses, except where there is no file", async () => {
  const calls: string[] = [];
  // Keeping a file whose bytes changed since it was read is staging something the user has not
  // seen, so it is refused -- the same rule `complete()` follows.
  const changed = createConflictSession(
    deps({
      code: "UD",
      loadResult: async () => "as it was\n",
      liveResult: async () => "someone else wrote this\n",
      loadSide: async () => "as it was\n",
      keepFile: async () => void calls.push("keepFile"),
      removeFromIndex: async (fromDisk) => void calls.push(`removeFromIndex:${fromDisk}`),
    }),
  );
  await settle();
  assert.equal(await changed.resolveFileLevel("keep-file"), false);
  assert.deepEqual(calls, [] as string[]);
  assert.match(changed.getState().error ?? "", /changed since/);
  changed.dispose();

  // But a both-deleted conflict has no file to have changed: reading one would fail, and
  // treating that failure as "it changed" would make the conflict unresolvable again.
  const deleted = createConflictSession(
    deps({
      code: "DD",
      loadResult: async () => {
        throw new Error("no such file");
      },
      liveResult: async () => {
        throw new Error("no such file");
      },
      loadSide: async () => {
        throw new Error("no such stage");
      },
      keepFile: async () => void calls.push("keepFile"),
      removeFromIndex: async (fromDisk) => void calls.push(`removeFromIndex:${fromDisk}`),
    }),
  );
  await settle();
  assert.equal(await deleted.resolveFileLevel("confirm-deletion"), true);
  assert.deepEqual(calls, ["removeFromIndex:false"]);
  deleted.dispose();
});

test("GIT-11.3 a failing Git operation is reported and the session stays usable", async () => {
  const s = createConflictSession(
    deps({
      code: "UD",
      loadResult: async () => "ours\n",
      liveResult: async () => "ours\n",
      loadSide: async () => "ours\n",
      keepFile: async () => {
        throw new Error("Still conflicted: the index keeps unmerged stage 2 for this file.");
      },
      removeFromIndex: async () => {},
    }),
  );
  await settle();
  assert.equal(await s.resolveFileLevel("keep-file"), false);
  assert.match(s.getState().error ?? "", /Still conflicted/);
  // Not left in "completing": the user can try the other choice.
  assert.notEqual(s.getState().status, "completing");
  assert.equal(await s.resolveFileLevel("delete-file"), true);
  s.dispose();
});
