import assert from "node:assert/strict";
import test from "node:test";

import {
  fallbackInterval,
  fieldsToRefresh,
  UNUSABLE_RETRY,
  WATCHER_DOWN_POLL,
  type RefreshTarget,
} from "./refreshPolicy.ts";

/** A watched, usable repository: the ordinary case, from which each test varies one thing. */
const watched = (overrides: Partial<RefreshTarget> = {}): RefreshTarget => ({
  active: false,
  watcherDown: false,
  unusable: false,
  ...overrides,
});

test("GIT-8.3 a watched repository is not polled, and the active one is refreshed in full", () => {
  // The finding. A healthy watcher already reports everything a background repository could
  // change, so the timer has nothing to ask for -- `null`, which was not an answer the panel
  // could give before.
  assert.equal(fieldsToRefresh("fallback", watched()), null);
  // Nor the active one: its working tree is reported by the workspace watcher (`revision`).
  assert.equal(fieldsToRefresh("fallback", watched({ active: true })), null);

  // On focus the active repository is caught up completely -- `undefined` is RepoStore's own
  // spelling of "every field".
  assert.equal(fieldsToRefresh("focus", watched({ active: true })), undefined);
});

test("GIT-8.3 a focus regain asks a background repository only for what its watcher misses", () => {
  // `entries` is the one field no watcher covers for a repository nobody is looking at. This is
  // what takes a focus across 13 worktrees from 78 git calls to 6 + 12.
  assert.deepEqual(fieldsToRefresh("focus", watched()), ["entries"]);
});

test("GIT-8.3 a repository whose watcher failed to start is polled in full, whatever the reason", () => {
  // The case the fallback exists for: nothing else reports its branch, refs, stashes or
  // operation state, so narrowing the poll to `entries` would leave five fields frozen.
  for (const reason of ["focus", "fallback"] as const) {
    assert.equal(
      fieldsToRefresh(reason, watched({ watcherDown: true })),
      undefined,
      `${reason} with the watcher down`,
    );
    assert.equal(
      fieldsToRefresh(reason, watched({ active: true, watcherDown: true })),
      undefined,
      `${reason}, active, with the watcher down`,
    );
  }
});

test("GIT-8.3 a worktree whose folder is gone keeps being retried, so its return is noticed", () => {
  // A watcher cannot watch a folder that does not exist, and the registry does not record the
  // watcher as down here -- it started fine, before the folder vanished. So without this the
  // worktree would sit in its error state until the user happened to change window focus.
  for (const reason of ["focus", "fallback"] as const) {
    assert.equal(
      fieldsToRefresh(reason, watched({ unusable: true })),
      undefined,
      `${reason} with the folder gone`,
    );
  }
  // And quickly, because the user restoring the folder is watching the panel for it.
  assert.equal(fallbackInterval([watched({ unusable: true })]), UNUSABLE_RETRY);
});

test("GIT-8.3 the fallback timer exists only while something is unreported, at the interval that case needs", () => {
  assert.equal(fallbackInterval([]), null, "no repositories, no timer");
  assert.equal(
    fallbackInterval([watched({ active: true }), watched()]),
    null,
    "every watcher healthy: an interval that wakes to find no work is still an interval",
  );
  assert.equal(
    fallbackInterval([watched({ active: true }), watched({ watcherDown: true })]),
    WATCHER_DOWN_POLL,
    "one repository with no watcher is enough to need the timer",
  );
  // The shorter wins: there is one timer, and a visible error is what someone is waiting on.
  assert.equal(
    fallbackInterval([watched({ watcherDown: true }), watched({ unusable: true })]),
    UNUSABLE_RETRY,
    "a missing folder sets the pace when both cases are present",
  );
  assert.ok(UNUSABLE_RETRY < WATCHER_DOWN_POLL, "the error case is the more urgent of the two");
});
