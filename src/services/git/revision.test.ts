import assert from "node:assert/strict";
import test from "node:test";

import {
  bumpGitRevision,
  COALESCE_MS,
  flushGitRevision,
  gitRevision,
  resetGitRevision,
  subscribeGitRevision,
} from "./revision.ts";

/** Counts notifications, and cleans up after itself so one test cannot leak into the next. */
const watcher = () => {
  resetGitRevision();
  let calls = 0;
  const stop = subscribeGitRevision(() => {
    calls += 1;
  });
  return {
    get calls() {
      return calls;
    },
    stop: () => {
      stop();
      resetGitRevision();
    },
  };
};

const after = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

test("TERM-5.2 a burst of a thousand bumps is two notifications, not a thousand", async () => {
  const seen = watcher();
  try {
    // The flood: a shell's command-end path fires one of these per finished command. Every one
    // of them used to walk every listener, and every listener answers a bump by asking Git.
    for (let i = 0; i < 1_000; i++) bumpGitRevision();

    // The leading edge answered the first one at once -- nothing is gained by making the UI
    // wait when the answer is already being computed.
    assert.equal(seen.calls, 1, "the first bump of a burst is answered immediately");
    assert.equal(gitRevision(), 1);

    // And the other 999 are one trailing notification between them, for whatever they did.
    await after(COALESCE_MS + 80);
    assert.equal(seen.calls, 2, "a thousand bumps are two refreshes");
    assert.equal(gitRevision(), 2, "and two revisions, so a cache token moves twice, not 1000x");
  } finally {
    seen.stop();
  }
});

test("TERM-5.2 a lone bump is answered at once and costs nothing more", async () => {
  const seen = watcher();
  try {
    // The common case, and the one trailing-only coalescing made worse: a save, a watcher
    // event, a focus. There is nothing following it, so there is nothing to wait for.
    bumpGitRevision();
    assert.equal(seen.calls, 1, "no delay added to the ordinary path");

    // The window opened by it closes with nothing collected, so no second refresh follows.
    await after(COALESCE_MS + 80);
    assert.equal(seen.calls, 1, "an empty window must not produce a refresh of its own");
    assert.equal(gitRevision(), 1);
  } finally {
    seen.stop();
  }
});

test("TERM-5.2 a bump after the window is its own notification", async () => {
  const seen = watcher();
  try {
    bumpGitRevision();
    await after(COALESCE_MS + 80);
    assert.equal(seen.calls, 1);

    // The coalescing must not be a rate limit that swallows a later, genuine change.
    bumpGitRevision();
    assert.equal(seen.calls, 2, "a change after the window is answered at once, like the first");
    assert.equal(gitRevision(), 2);
  } finally {
    seen.stop();
  }
});

test("TERM-5.2 an unbroken stream is refreshed as it runs, not postponed until it stops", async () => {
  const seen = watcher();
  try {
    // The window is reopened from the notification, not slid forward by each bump. A sliding
    // window would let the #50 command-end flood -- unbroken while it runs -- put the refresh
    // off for as long as it lasted.
    const stream = setInterval(bumpGitRevision, 10);
    await after(COALESCE_MS * 3 + 80);
    clearInterval(stream);
    const duringStream = seen.calls;
    assert.ok(
      duringStream >= 3,
      `a running stream is refreshed along the way, got ${duringStream}`,
    );
    // But at the window's pace, not the stream's: ~90 bumps went in.
    assert.ok(duringStream <= 8, `and not once per bump, got ${duringStream}`);
  } finally {
    seen.stop();
  }
});

test("TERM-5.2 a flush delivers the collected notification, and costs nothing when there is none", async () => {
  const seen = watcher();
  try {
    bumpGitRevision(); // leading edge: delivered
    bumpGitRevision(); // collected, waiting on the window
    assert.equal(seen.calls, 1);

    flushGitRevision();
    assert.equal(seen.calls, 2, "a flush delivers without waiting out the window");
    assert.equal(gitRevision(), 2);

    // Idempotent: a caller that flushes "just in case" must not advance the revision, because a
    // consumer using it as a cache token would throw away a cache with nothing to replace it.
    flushGitRevision();
    flushGitRevision();
    assert.equal(seen.calls, 2, "a flush with nothing collected notifies nobody");
    assert.equal(gitRevision(), 2, "and does not move the token");

    // And the flushed window does not also fire later.
    await after(COALESCE_MS + 80);
    assert.equal(seen.calls, 2, "a window delivered early must not deliver again");
  } finally {
    seen.stop();
  }
});

test("TERM-5.2 a listener that bumps from inside a notification is refreshed again, not re-entered", () => {
  resetGitRevision();
  let calls = 0;
  const stop = subscribeGitRevision(() => {
    calls += 1;
    // A consumer whose refresh itself touches the repository. This must be collected for the
    // window, not recurse into this notification.
    if (calls === 1) bumpGitRevision();
  });
  try {
    bumpGitRevision();
    assert.equal(calls, 1, "the bump from inside is collected, not delivered to itself");
    flushGitRevision();
    assert.equal(calls, 2, "and the window delivers it");
    assert.equal(gitRevision(), 2);
  } finally {
    stop();
    resetGitRevision();
  }
});
