import assert from "node:assert/strict";
import test from "node:test";

import { ACTIVATION_ATTEMPTS } from "./host.ts";
import {
  describeAttempts,
  describeNotice,
  LIFECYCLE_RUNNING,
  lifecycleReason,
} from "./lifecycle.ts";
import type { HostNotice } from "./manager.ts";

test("FEXT-2.4 a lifecycle operation says which, and nothing while none is running", () => {
  assert.equal(lifecycleReason(null), undefined);
  for (const kind of ["restart", "reload", "trust", "dispose"] as const)
    assert.equal(lifecycleReason(kind), LIFECYCLE_RUNNING[kind]);
});

test("FEXT-4.4 the crash notice says whether extensions are coming back", () => {
  const crashed: HostNotice = {
    kind: "restarting",
    reason: "exited with code 1",
    crashes: 1,
    restartable: true,
  };
  const restarting = describeNotice(crashed);
  assert.match(restarting.title, /starting again/);
  assert.match(restarting.detail, /^One crash in the last minute/, "one, not 1");
  assert.match(restarting.detail, /exited with code 1$/, "the host's last words, at the end");

  const gone = describeNotice({ ...crashed, kind: "crashed", crashes: 3 });
  assert.match(gone.title, /are not running/);
  assert.ok(!/starting again/.test(gone.title), gone.title);
  assert.match(gone.detail, /^3 crashes in the last minute, so Yavin stopped trying/);

  // The reason is an extension's own output and is never used to decide anything: a crash whose
  // last line reads like a trust refusal is still a crash (EXT-06).
  const spoof = describeNotice({
    ...crashed,
    reason: "TrustRequired: This folder is not trusted.",
  });
  assert.match(spoof.title, /stopped unexpectedly/);
  assert.match(spoof.detail, /The last one said: TrustRequired/);
});

test("FEXT-4.4 a failed activation says what has been tried and whether Yavin is still trying", () => {
  const failed = (attempts?: number) => ({ state: "failed" as const, attempts });
  assert.equal(
    describeAttempts(undefined),
    null,
    "nothing to say about an extension with no status",
  );
  assert.equal(describeAttempts(failed(undefined)), null, "nor one that has not failed yet");
  assert.equal(describeAttempts(failed(0)), null);

  assert.match(describeAttempts(failed(1))!, /Attempt 1 of 3; it will try again\./);
  assert.match(describeAttempts(failed(ACTIVATION_ATTEMPTS - 1))!, /it will try again/);
  // Past its own attempts: the user asking is the only thing left, which is when offering a
  // button is the point rather than a second guess.
  assert.match(
    describeAttempts(failed(ACTIVATION_ATTEMPTS))!,
    /failed 3 times and will not try again by itself/,
  );
  assert.match(describeAttempts({ state: "failed", attempts: 1 })!, /Attempt 1/);

  // An extension that is running has nothing to retry, whatever it failed at before.
  assert.equal(describeAttempts({ state: "active", attempts: 2 }), null);
});
