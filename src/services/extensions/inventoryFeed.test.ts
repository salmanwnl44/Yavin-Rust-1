/** FEXT-3.3: what this window does when another window changes the installed extensions. */
import assert from "node:assert/strict";
import test from "node:test";

import { attachInventoryFeed, INVENTORY_CHANGED, type Listen } from "./inventoryFeed.ts";

/** A call recorder: how many times, and what it was given. */
const spy = <T>(answer: () => Promise<T>) => {
  const calls: unknown[][] = [];
  const fn = (...given: unknown[]) => {
    calls.push(given);
    return answer();
  };
  return Object.assign(fn, { calls });
};

const resolves = () => spy(() => Promise.resolve(undefined));
const rejects = (why: string) => spy(() => Promise.reject(new Error(why)));

/** A `listen` a test drives: it records what was subscribed and hands back a way to fire it. */
const fakeListen = () => {
  const handlers = new Map<string, (event: { payload: unknown }) => void>();
  let stops = 0;
  const listen: Listen = (event, handler) => {
    handlers.set(event, handler as (event: { payload: unknown }) => void);
    return Promise.resolve(() => {
      stops += 1;
    });
  };
  return {
    listen,
    fire: (event = INVENTORY_CHANGED, payload: unknown = { store: "extensions" }) =>
      handlers.get(event)?.({ payload }),
    subscribed: () => [...handlers.keys()],
    stops: () => stops,
  };
};

/** Lets every pending promise settle, which is all these need: nothing here uses a timer. */
const settled = () => new Promise((resolve) => setTimeout(resolve, 0));

test("FEXT-3.3 the inventory and the profiles are taken on when another window writes", async () => {
  const window = fakeListen();
  const refreshInventory = resolves();
  const refreshProfiles = resolves();
  attachInventoryFeed({ listen: window.listen, refreshInventory, refreshProfiles });
  await settled();

  assert.deepEqual(window.subscribed(), [INVENTORY_CHANGED]);
  assert.equal(refreshInventory.calls.length, 0, "nothing is asked before an event");

  window.fire();
  await settled();
  assert.equal(refreshInventory.calls.length, 1);
  assert.equal(refreshProfiles.calls.length, 1);
});

test("FEXT-3.3 one ask per event: the manager's queue is what coalesces a burst", async () => {
  // The feed deliberately does not debounce. `refreshInventory` goes through the manager's
  // lifecycle queue, which already turns a second request of the same kind into the one already
  // waiting, so a window installing several extensions costs one pass there however many events
  // arrive here. Debouncing again in this module would answer a question already answered, and
  // answer it worse: it would delay the first event too.
  const window = fakeListen();
  const refreshInventory = resolves();
  attachInventoryFeed({ listen: window.listen, refreshInventory });
  await settled();

  window.fire();
  window.fire();
  window.fire();
  await settled();
  assert.equal(refreshInventory.calls.length, 3);
});

test("FEXT-3.3 the profiles are read even when the inventory read fails, and it is said", async () => {
  const window = fakeListen();
  const refreshInventory = rejects("inventory is being written");
  const refreshProfiles = resolves();
  const report = spy(() => Promise.resolve(undefined));
  attachInventoryFeed({
    listen: window.listen,
    refreshInventory,
    refreshProfiles,
    report: (problem) => void report(problem),
  });
  await settled();

  window.fire();
  await settled();
  // The two read different things; one failing is not a reason to skip the other.
  assert.equal(refreshProfiles.calls.length, 1);
  assert.equal(report.calls.length, 1);
  assert.match(String(report.calls[0][0]), /inventory is being written/);
});

test("FEXT-3.3 a window with no profiles to refresh works and says nothing", async () => {
  const window = fakeListen();
  const refreshInventory = resolves();
  const report = spy(() => Promise.resolve(undefined));
  attachInventoryFeed({
    listen: window.listen,
    refreshInventory,
    report: (problem) => void report(problem),
  });
  await settled();

  window.fire();
  await settled();
  assert.equal(refreshInventory.calls.length, 1);
  assert.equal(report.calls.length, 0);
});

test("FEXT-3.3 tearing the window down stops listening, and twice is once", async () => {
  const window = fakeListen();
  const stop = attachInventoryFeed({ listen: window.listen, refreshInventory: resolves() });
  await settled();

  stop();
  await settled();
  assert.equal(window.stops(), 1);

  // A window is torn down from more than one place.
  stop();
  await settled();
  assert.equal(window.stops(), 1);
});

test("FEXT-3.3 a subscription that could not be made is said, and stopping is still safe", async () => {
  const report = spy(() => Promise.resolve(undefined));
  const stop = attachInventoryFeed({
    listen: () => Promise.reject(new Error("no window here")),
    refreshInventory: resolves(),
    report: (problem) => void report(problem),
  });
  await settled();

  assert.equal(report.calls.length, 1);
  assert.match(String(report.calls[0][0]), /no window here/);
  // Nothing to stop, and asking must not throw: `workspaces.ts` calls this in its teardown
  // whatever happened at startup.
  assert.doesNotThrow(() => stop());
  await settled();
});
