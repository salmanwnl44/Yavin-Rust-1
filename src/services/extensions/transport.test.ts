/**
 * FEXT-1.2: the transport's routing, on its own.
 *
 * `openChannel` is the half of `createNativeHostTransport` that has nothing to do with Tauri: it
 * installs the routes for a session and fans events out to whoever is listening. That is the half
 * where events were being lost, so it is driven here directly -- `deliverForTests` puts an event
 * in exactly as `ensureListening` does when the native side sends one.
 */
import assert from "node:assert/strict";
import test from "node:test";
import { deliverForTests, openChannel, transportClock } from "./transport.ts";

/** A session number of its own per test: sessions are never reused, and the module knows it. */
let next = 1000;
const session = () => ++next;

const io = () => {
  const sent: string[] = [];
  let stops = 0;
  return {
    sent,
    stops: () => stops,
    send: async (message: string) => void sent.push(message),
    stop: async () => void stops++,
  };
};

test("FEXT-1.2 an exit that arrives before onExit is attached still reaches it", () => {
  const id = session();
  const channel = openChannel(id, io());

  // The host died while `start()` was still resolving: the caller has not attached anything yet.
  deliverForTests(id, { kind: "exit", code: 101, error: null });

  const ends: { reason: string; crashed: boolean }[] = [];
  channel.onExit((end) => ends.push(end));

  assert.equal(ends.length, 1, "the exit was held for the first listener, not dropped");
  assert.equal(ends[0]!.crashed, true, "and Yavin did not stop it, so it crashed");
  assert.match(ends[0]!.reason, /code 101/);
});

test("FEXT-1.2 an exit held and then delivered takes the routes down with it, once", () => {
  const id = session();
  const channel = openChannel(id, io());
  deliverForTests(id, { kind: "exit", code: 0, error: null });

  let ends = 0;
  channel.onExit(() => ends++);
  assert.equal(ends, 1);

  // The routes are gone now, so a second exit for the same session reaches nobody -- and does
  // not sit in `early` either, because this session has been started and is over.
  deliverForTests(id, { kind: "exit", code: 0, error: null });
  assert.equal(ends, 1, "not delivered twice");

  // A late listener gets nothing: there is nothing left to hand over.
  let later = 0;
  channel.onExit(() => later++);
  assert.equal(later, 0);
});

test("FEXT-1.2 logs that arrive before onLog are delivered in the order they arrived", () => {
  const id = session();
  const channel = openChannel(id, io());

  deliverForTests(id, { kind: "log", line: "first" });
  deliverForTests(id, { kind: "log", line: "second" });
  deliverForTests(id, { kind: "message", message: "a message too" });

  const lines: string[] = [];
  channel.onLog!((line) => lines.push(line));
  assert.deepEqual(lines, ["first", "second"], "both, in order");

  // And the message is still waiting for its own listener: flushing one kind leaves the rest.
  const messages: string[] = [];
  channel.onMessage((text) => messages.push(text));
  assert.deepEqual(messages, ["a message too"]);
});

test("FEXT-1.2 a refusal that arrives early reaches onDenied", () => {
  const id = session();
  const channel = openChannel(id, io());
  const denied = {
    extensionId: "acme.hello",
    method: "commands.execute",
    capability: null,
    code: "PermissionDenied",
    message: "no",
  };
  deliverForTests(id, { kind: "denied", denied });

  const refusals: unknown[] = [];
  channel.onDenied!((one) => refusals.push(one));
  assert.deepEqual(refusals, [denied]);
});

test("FEXT-1.2 stop() does not stop a host that has already ended", async () => {
  const id = session();
  const channel = openChannel(id, io());
  const quiet = io();
  const other = openChannel(session(), quiet);

  // One that ended: its exit was held, and ending is known from the moment it arrives, not from
  // the moment somebody listens -- so there is nothing to stop.
  deliverForTests(id, { kind: "exit", code: 0, error: null });
  await channel.stop();

  // And one that has not: stopping it reaches the native side.
  await other.stop();
  assert.equal(quiet.stops(), 1, "the live one was stopped");
});

test("FEXT-1.2 an event for a session that was never started is dropped after the grace window", () => {
  const id = session();
  const real = transportClock.now;
  let now = 1_000_000;
  transportClock.now = () => now;
  try {
    // Nothing has started this session, so its event waits for a start that may be coming.
    deliverForTests(id, { kind: "log", line: "early" });
    const soon = openChannel(id, io());
    const lines: string[] = [];
    soon.onLog!((line) => lines.push(line));
    assert.deepEqual(lines, ["early"], "a start that comes gets it");

    // One that never does: its event is let go of when the next event prunes it.
    const orphan = session();
    deliverForTests(orphan, { kind: "log", line: "nobody's" });
    now += 60_000;
    deliverForTests(session(), { kind: "log", line: "someone else's" });

    const late = openChannel(orphan, io());
    const nothing: string[] = [];
    late.onLog!((line) => nothing.push(line));
    assert.deepEqual(nothing, [], "the orphaned event is gone");
  } finally {
    transportClock.now = real;
  }
});

test("FEXT-1.2 an event for a session that has been and gone is not kept", () => {
  const id = session();
  const channel = openChannel(id, io());
  channel.onExit(() => {});
  deliverForTests(id, { kind: "exit", code: 0, error: null });

  // Its routes are down. Anything more for it is for a session that is over, and keeping it
  // would be keeping it for ever: nothing will ever start this number again.
  deliverForTests(id, { kind: "log", line: "after the end" });
  const again = openChannel(id, io());
  const lines: string[] = [];
  again.onLog!((line) => lines.push(line));
  assert.deepEqual(lines, [], "nothing was kept for a session that had ended");
});
