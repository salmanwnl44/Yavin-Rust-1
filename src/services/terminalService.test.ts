import assert from "node:assert/strict";
import test from "node:test";
import { createTerminalService, createTerminalServices } from "./terminalService.ts";
import type { TerminalService, TerminalViewHandlers } from "./terminalService.ts";
import { FakeNative } from "./terminalNative.fake.ts";

type Receive = (message: unknown) => void;
import { TerminalError } from "./terminalProtocol.ts";
import { MAX_WRITE_BYTES } from "./terminalProtocol.ts";
import type { TerminalId, WorkspaceId } from "./terminalProtocol.ts";

const A = "file://c:/a" as WorkspaceId;
const B = "file://c:/b" as WorkspaceId;
/** A launch profile of one shell, as the workspace's profiles would resolve it. */
const profileOf = (executable: string) =>
  executable ? { id: "p", name: "P", executable, args: [], cwd: null, env: [] } : null;
const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

/** A view that records what it is shown, accepting each chunk at once (or never). */
function view(options: { accept?: boolean } = {}) {
  const text: string[] = [];
  const ends: string[] = [];
  const pending: (() => void)[] = [];
  const reattaches: number[] = [];
  const handlers: TerminalViewHandlers = {
    output: (chunk, accepted) => {
      text.push(Buffer.from(chunk.bytes).toString("utf8"));
      if (options.accept === false) pending.push(accepted);
      else accepted();
    },
    ended: (message, failed) => ends.push(`${failed ? "failed" : "ended"}: ${message}`),
    // As a real view does: the replay that follows redraws the screen, so clear it first.
    reattaching: (attempt) => {
      reattaches.push(attempt);
      text.length = 0;
    },
  };
  return { handlers, text, ends, pending, reattaches, shown: () => text.join("") };
}

async function running(service: TerminalService, title = "Shell") {
  const id = service.open({ title, profile: profileOf("C:/Windows/System32/cmd.exe") });
  await settle();
  return { id, generation: service.get(id)!.generation as number };
}

// --- A. Workspace isolation -------------------------------------------------------------------

test("a workspace's service holds only its own sessions, and refuses another's by name", async () => {
  const fake = new FakeNative();
  const services = createTerminalServices(fake);
  const a = services.forWorkspace(A);
  const b = services.forWorkspace(B);
  const a1 = await running(a, "A1");
  const a2 = await running(a, "A2");
  const b1 = await running(b, "B1");

  assert.deepEqual(
    a.list().map((s) => s.title),
    ["A1", "A2"],
  );
  assert.deepEqual(
    b.list().map((s) => s.title),
    ["B1"],
  );
  assert.equal(b.get(a1.id), undefined);
  for (const attempt of [
    () => b.write(a1.id, "x"),
    () => b.close(a2.id),
    async () => b.attach(a1.id, view().handlers),
  ])
    await assert.rejects(
      async () => attempt(),
      (error: TerminalError) => error.code === "InvalidWorkspace",
    );
  // An id nobody has is simply unknown.
  await assert.rejects(
    async () => b.write("terminal-nope" as TerminalId, "x"),
    (error: TerminalError) => error.code === "InvalidSession",
  );
  // A's lifecycle messages are not B's to apply, whatever the id.
  assert.equal(
    b.applyEvent({ kind: "state", sessionId: a1.id, generation: a1.generation, state: "Exiting" }),
    false,
  );
  assert.equal(a.get(a1.id)!.state, "Running");
  assert.equal(b1.id !== a1.id, true);
});

test("output of one workspace's terminal reaches only views attached to it", async () => {
  const fake = new FakeNative();
  const services = createTerminalServices(fake);
  const a = services.forWorkspace(A);
  const b = services.forWorkspace(B);
  const a1 = await running(a);
  const b1 = await running(b);
  const inA = view();
  const inB = view();
  a.attach(a1.id, inA.handlers);
  b.attach(b1.id, inB.handlers);
  await settle();
  fake.output(a1.id, a1.generation, "for A");
  fake.output(b1.id, b1.generation, "for B");
  assert.equal(inA.shown(), "for A");
  assert.equal(inB.shown(), "for B");
});

test("disposing one workspace's terminals leaves another's alone", async () => {
  const fake = new FakeNative();
  const services = createTerminalServices(fake);
  const a = services.forWorkspace(A);
  const b = services.forWorkspace(B);
  await running(a);
  const b1 = await running(b);
  await services.dispose(A);
  assert.equal(b.get(b1.id)!.state, "Running");
  assert.deepEqual(services.workspaces(), [B]);
  // A fresh service for A starts empty: nothing of the disposed one survives.
  assert.deepEqual(services.forWorkspace(A).list(), []);
});

// --- B. Lifecycle -----------------------------------------------------------------------------

test("a session goes Spawning, Running, Exiting, Exited -- and its listeners hear state, not bytes", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  let notified = 0;
  service.subscribe(() => notified++);
  fake.hold = true;
  const id = service.open({ title: "Shell", profile: profileOf("cmd.exe") });
  await settle();
  assert.equal(service.get(id)!.state, "Spawning");
  fake.release();
  await settle();
  const session = service.get(id)!;
  assert.equal(session.state, "Running");
  assert.equal(session.pid, 42);
  const before = notified;
  // Output changes no state: no notification for it.
  for (let i = 0; i < 50; i++) fake.output(id, session.generation, "x");
  assert.equal(notified, before);
  fake.end(id, session.generation, 3);
  assert.equal(service.get(id)!.state, "Exited");
  assert.equal(service.get(id)!.exitCode, 3);
});

test("a launch that cannot start fails with its reason, and attaching shows it", async () => {
  const fake = new FakeNative();
  fake.failOpen = "ShellUnavailable: That shell is not available on this system.";
  const service = createTerminalService(A, fake);
  const id = service.open({ title: "Shell", profile: profileOf("nope.exe") });
  await settle();
  assert.equal(service.get(id)!.state, "Failed");
  assert.equal(service.get(id)!.error, "That shell is not available on this system.");
  const v = view();
  service.attach(id, v.handlers);
  assert.deepEqual(v.ends, ["failed: That shell is not available on this system."]);
});

test("close and kill end the session natively and forget it", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const one = await running(service);
  const two = await running(service);
  await service.close(one.id);
  await service.kill(two.id);
  assert.deepEqual(service.list(), []);
  assert.deepEqual(
    fake.calls.filter((c) => c.command === "close" || c.command === "kill").map((c) => c.command),
    ["close", "kill"],
  );
});

test("a restart is a new generation; the old one's late messages change nothing", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation: first } = await running(service);
  fake.end(id, first, 1);
  service.restart(id);
  await settle();
  const second = service.get(id)!.generation;
  assert.ok(second > first);
  assert.equal(service.get(id)!.state, "Running");
  // The first generation's late exit is stale.
  assert.equal(
    service.applyEvent({
      kind: "exit",
      sessionId: id,
      generation: first,
      exitCode: 9,
      lastSeq: null,
    }),
    false,
  );
  assert.equal(service.get(id)!.state, "Running");
  assert.equal(service.get(id)!.exitCode, null);
});

test("the service applies only valid lifecycle steps", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation } = await running(service);
  const at = { sessionId: id, generation };
  // Output never belongs to the lifecycle path, nor does a malformed message.
  assert.equal(service.applyEvent({ kind: "output", ...at, seq: 0, bytes: "" }), false);
  assert.equal(service.applyEvent({ kind: "state", ...at, state: "Bogus" }), false);
  assert.equal(service.applyEvent({ ...at, state: "Exiting" }), false);
  // Exited cannot come before Exiting.
  assert.equal(service.applyEvent({ kind: "exit", ...at, exitCode: 0, lastSeq: null }), false);
  assert.equal(service.applyEvent({ kind: "state", ...at, state: "Exiting" }), true);
  assert.equal(service.applyEvent({ kind: "exit", ...at, exitCode: 0, lastSeq: 4 }), true);
  // Nothing after the end.
  assert.equal(service.applyEvent({ kind: "state", ...at, state: "Exiting" }), false);
});

// --- C/D/E. Attach, detach, replay, several views ---------------------------------------------

test("a view attaching later is replayed the output, then continues live, nothing twice", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation } = await running(service);
  fake.output(id, generation, "one ");
  fake.output(id, generation, "two ");
  const v = view();
  service.attach(id, v.handlers);
  await settle();
  fake.output(id, generation, "three");
  assert.equal(v.shown(), "one two three");
  // Each chunk acknowledged once, by its own subscription.
  assert.deepEqual(
    fake.calls.filter((c) => c.command === "ack").map((c) => (c.args as { seq: number }).seq),
    [0, 1, 2],
  );
});

test("detaching a view leaves the shell running, and attaching again replays it", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation } = await running(service);
  const first = view();
  const attachment = service.attach(id, first.handlers);
  await settle();
  fake.output(id, generation, "before ");
  attachment.detach();
  attachment.detach(); // harmless
  fake.output(id, generation, "while away ");
  assert.equal(first.shown(), "before ");
  assert.equal(service.get(id)!.state, "Running");
  assert.equal(fake.count("kill") + fake.count("close"), 0, "detaching ended the session");
  assert.equal(service.get(id)!.attached, 0);

  const again = view();
  service.attach(id, again.handlers);
  await settle();
  fake.output(id, generation, "after");
  assert.equal(again.shown(), "before while away after");
});

test("attaching to a session that exited shows its output and its end, and revives nothing", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation } = await running(service);
  fake.output(id, generation, "last words");
  fake.end(id, generation, 7);
  const opens = fake.count("open");
  const v = view();
  service.attach(id, v.handlers);
  await settle();
  assert.equal(v.shown(), "last words");
  assert.deepEqual(v.ends, ["ended: The shell exited with code 7."]);
  assert.equal(fake.count("open"), opens);
  assert.equal(service.get(id)!.state, "Exited");
});

test("two views each get the output; detaching one leaves the other", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation } = await running(service);
  const one = view();
  const two = view();
  const first = service.attach(id, one.handlers);
  service.attach(id, two.handlers);
  await settle();
  fake.output(id, generation, "both ");
  first.detach();
  fake.output(id, generation, "second only");
  assert.equal(one.shown(), "both ");
  assert.equal(two.shown(), "both second only");
  assert.equal(service.get(id)!.attached, 1);
});

test("duplicated, reordered or foreign output never reaches a view", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation } = await running(service);
  let receive: Receive | null = null;
  const realSubscribe = fake.subscribe.bind(fake);
  fake.subscribe = async (args) => {
    receive = (args.events as { receive: Receive }).receive;
    return realSubscribe(args);
  };
  const v = view();
  service.attach(id, v.handlers);
  await settle();
  const chunk = fake.output(id, generation, "a");
  receive!(chunk); // a duplicate
  receive!({ ...chunk, seq: 5 }); // a gap
  receive!({ ...chunk, sessionId: "terminal-other" }); // another session's
  receive!({ ...chunk, generation: generation + 99 }); // another generation's
  receive!({ id, data: "old shape" });
  fake.output(id, generation, "b");
  assert.equal(v.shown(), "ab");
});

test("a view that throws stops neither the stream nor the other views", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation } = await running(service);
  service.attach(id, {
    output: () => {
      throw new Error("view blew up");
    },
    ended: () => {
      throw new Error("view blew up");
    },
  });
  const healthy = view();
  service.attach(id, healthy.handlers);
  await settle();
  assert.doesNotThrow(() => fake.output(id, generation, "still here"));
  assert.equal(healthy.shown(), "still here");
});

// --- F. Generation ----------------------------------------------------------------------------

test("a restart lets go of the old generation's views; their late output and acks go nowhere", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation: first } = await running(service);
  const old = view({ accept: false });
  service.attach(id, old.handlers);
  await settle();
  fake.output(id, first, "old ");
  service.restart(id);
  await settle();
  const second = service.get(id)!.generation;
  // The old view's acknowledgement, after it was let go, is not sent.
  const acks = fake.count("ack");
  old.pending.forEach((accept) => accept());
  assert.equal(fake.count("ack"), acks);
  // A view of the new generation sees only it.
  const fresh = view();
  service.attach(id, fresh.handlers);
  await settle();
  fake.output(id, second, "new");
  assert.equal(fresh.shown(), "new");
  assert.equal(old.shown(), "old ");
});

// --- G. Workspace switching -------------------------------------------------------------------

test("A → B → A: A's terminals keep running while away, and its views attach again", async () => {
  const fake = new FakeNative();
  const services = createTerminalServices(fake);
  const a = services.forWorkspace(A);
  const a1 = await running(a, "A1");
  const a2 = await running(a, "A2");
  const panel = view();
  const attachment = a.attach(a1.id, panel.handlers);
  await settle();
  fake.output(a1.id, a1.generation, "A1 before ");

  // Switching to B detaches A's views; it disposes nothing of A's terminals.
  attachment.detach();
  const b = services.forWorkspace(B);
  const b1 = await running(b, "B1");
  fake.output(a1.id, a1.generation, "A1 meanwhile ");
  assert.equal(fake.count("kill") + fake.count("close"), 0, "switching ended a terminal");
  assert.equal(b.get(b1.id)!.workspaceId, B);

  // Back to A: the same service, the same sessions, replayed then live.
  const back = services.forWorkspace(A);
  assert.equal(back, a);
  assert.deepEqual(
    back.list().map((s) => [s.title, s.state]),
    [
      ["A1", "Running"],
      ["A2", "Running"],
    ],
  );
  const again = view();
  back.attach(a1.id, again.handlers);
  await settle();
  fake.output(a1.id, a1.generation, "A1 after");
  assert.equal(again.shown(), "A1 before A1 meanwhile A1 after");
  assert.equal(a2.id !== a1.id, true);
});

// --- H. Disposal ------------------------------------------------------------------------------

test("disposing a workspace's terminals ends them all and refuses everything after", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const one = await running(service);
  const two = await running(service);
  const v = view();
  service.attach(one.id, v.handlers);
  await settle();
  await service.dispose();
  assert.equal(fake.count("kill"), 2);
  assert.deepEqual(service.list(), []);
  assert.equal(service.getSnapshot().disposed, true);
  for (const attempt of [
    () => service.open({ title: "x", profile: profileOf("") }),
    () => service.attach(one.id, view().handlers),
  ])
    assert.throws(attempt, (error: TerminalError) => error.code === "InvalidWorkspace");
  await assert.rejects(
    () => service.write(two.id, "x"),
    (error: TerminalError) => error.code === "InvalidWorkspace",
  );
  // Late native messages are ignored.
  assert.equal(
    service.applyEvent({
      kind: "state",
      sessionId: one.id,
      generation: one.generation,
      state: "Exiting",
    }),
    false,
  );
  fake.output(one.id, one.generation, "late");
  assert.equal(v.shown(), "");
  await service.dispose(); // twice is harmless
});

// --- I. Races ---------------------------------------------------------------------------------

test("attaching while spawning subscribes once, after the open", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  fake.hold = true;
  const id = service.open({ title: "Shell", profile: profileOf("cmd.exe") });
  await settle();
  const v = view();
  service.attach(id, v.handlers);
  await settle();
  assert.equal(fake.count("subscribe"), 0);
  fake.release();
  await settle();
  await settle();
  assert.equal(fake.count("subscribe"), 1);
  fake.output(id, service.get(id)!.generation, "hi");
  assert.equal(v.shown(), "hi");
});

test("detaching while spawning never subscribes", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  fake.hold = true;
  const id = service.open({ title: "Shell", profile: profileOf("cmd.exe") });
  await settle();
  service.attach(id, view().handlers).detach();
  fake.release();
  await settle();
  await settle();
  assert.equal(fake.count("subscribe"), 0);
  assert.equal(service.get(id)!.state, "Running");
});

for (const how of ["close", "kill"] as const)
  test(`a ${how} while spawning ends the shell as soon as it has started`, async () => {
    const fake = new FakeNative();
    const service = createTerminalService(A, fake);
    fake.hold = true;
    const id = service.open({ title: "Shell", profile: profileOf("cmd.exe") });
    await settle();
    await service[how](id);
    assert.equal(service.get(id), undefined);
    fake.release();
    await settle();
    await settle();
    // Started after it was let go: killed, never left running.
    assert.equal(fake.count("kill"), 1);
  });

test("a restart while the old generation is exiting keeps the new one", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation: first } = await running(service);
  fake.lifecycle(id, first, { kind: "state", state: "Exiting" });
  assert.equal(service.get(id)!.state, "Exiting");
  service.restart(id);
  await settle();
  // The old generation finishes exiting after the restart.
  fake.lifecycle(id, first, { kind: "exit", exitCode: 0, lastSeq: null });
  assert.equal(service.get(id)!.state, "Running");
  assert.ok(service.get(id)!.generation > first);
});

test("disposing during output, and a subscriber disconnecting, throw nothing and leak nothing", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation } = await running(service);
  const v = view();
  const attachment = service.attach(id, v.handlers);
  await settle();
  fake.output(id, generation, "a");
  attachment.detach();
  assert.doesNotThrow(() => fake.output(id, generation, "b"));
  const late = service.attach(id, view().handlers);
  await settle();
  await service.dispose();
  assert.doesNotThrow(() => fake.output(id, generation, "c"));
  assert.doesNotThrow(() => late.detach());
  assert.equal(v.shown(), "a");
});

test("writes and resizes reach the current generation, and are refused once it has ended", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation } = await running(service);
  await service.write(id, "ls\r");
  await service.resize(id, { cols: 100, rows: 30 });
  await service.resize(id, { cols: 100, rows: 30 }); // unchanged: not sent again
  assert.deepEqual(
    fake.calls.filter((c) => c.command === "write" || c.command === "resize").map((c) => c.args),
    [
      { sessionId: id, generation, data: "ls\r", sequence: 0 },
      { sessionId: id, generation, dimensions: { cols: 100, rows: 30 } },
    ],
  );
  fake.end(id, generation, 0);
  await assert.rejects(
    () => service.write(id, "x"),
    (error: TerminalError) => error.code === "SessionEnded",
  );
});

test("TERM-4.1 a paste's pieces carry consecutive sequences, one at a time, in order", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation } = await running(service);
  // Three pieces, because `chunkInput` splits at `MAX_WRITE_BYTES`. The fake refuses anything
  // but the next sequence, as the native session does, so a fan-out that numbered its pieces
  // wrongly -- or sent them in whatever order the invokes resolved in -- fails here.
  const paste = "a".repeat(MAX_WRITE_BYTES) + "b".repeat(MAX_WRITE_BYTES) + "c";
  await service.write(id, paste);
  const writes = fake.calls
    .filter((c) => c.command === "write")
    .map((c) => c.args as { generation: number; data: string; sequence: number });
  assert.deepEqual(
    writes.map((w) => w.sequence),
    [0, 1, 2],
  );
  assert.equal(writes.map((w) => w.data).join(""), paste);
  assert.ok(writes.every((w) => w.generation === generation));
});

test("TERM-4.1 a second write continues the count, and a restart starts it again", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation } = await running(service);
  await service.write(id, "one");
  await service.write(id, "two");
  const sequencesOf = (gen: number) =>
    fake.calls
      .filter((c) => c.command === "write")
      .map((c) => c.args as { generation: number; sequence: number })
      .filter((w) => w.generation === gen)
      .map((w) => w.sequence);
  // Two separate calls, not one paste: the count belongs to the generation, not to a unit.
  assert.deepEqual(sequencesOf(generation), [0, 1]);

  service.restart(id);
  await settle();
  const next = service.get(id)!.generation as number;
  assert.notEqual(next, generation);
  // A new shell, so a count of its own -- and the fake, which keeps the count per generation
  // exactly as the native session does, would refuse this if the service carried 2 over.
  await service.write(id, "fresh");
  assert.deepEqual(sequencesOf(next), [0]);
});

test("TERM-4.1 a piece refused mid-paste stops the rest of it reaching the shell", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id, generation } = await running(service);
  // The shell stops taking input after the first piece. Nothing after a refusal is delivered:
  // a paste with a hole in its middle is worse than one that failed, because the shell cannot
  // tell the difference and may well have run what was left.
  fake.refuseWritesFrom = 1;
  await assert.rejects(
    () => service.write(id, "x".repeat(MAX_WRITE_BYTES * 3)),
    (error: TerminalError) => error.code === "WriteFailed",
  );
  const delivered = fake.calls
    .filter((c) => c.command === "write")
    .map((c) => c.args as { sequence: number });
  // Three pieces attempted at most, and only the first was taken: the second was refused and
  // the third was never sent.
  assert.deepEqual(
    delivered.map((w) => w.sequence),
    [0, 1],
  );
  assert.equal(fake.accepted(id, generation), 1);
});

// --- TERM-4.2: one ordered, back-pressured input queue per session ----------------------------

/** A service whose full-queue retries do not make a test wait seconds. */
const queueing = (fake: FakeNative, budget = 10_000) =>
  createTerminalService(A, fake, { inputRetryDelays: [0], inputRetryBudget: budget });

test("TERM-4.2 a queue of four that drains slowly takes all forty pieces, in order", async () => {
  const fake = new FakeNative();
  fake.inputCapacity = 4;
  const service = queueing(fake);
  const { id } = await running(service);
  // Each piece is its own `write`, as keystrokes are -- forty of them against a queue that
  // holds four, so most are refused at least once and have to be offered again.
  const pieces = Array.from({ length: 40 }, (_, n) => `${n};`);
  const writes = Promise.all(pieces.map((piece) => service.write(id, piece)));
  // The shell reads two pieces at a time, which is the only reason the queue ever has room.
  const reader = setInterval(() => fake.drainInput(2), 1);
  try {
    await writes;
  } finally {
    clearInterval(reader);
  }
  // All forty, in the order they were written, none skipped and none twice.
  assert.equal(fake.readInput(), pieces.join(""));
});

test("TERM-4.2 a queue that never drains fails the write as a whole, nothing after the refusal", async () => {
  const fake = new FakeNative();
  fake.inputCapacity = 2;
  // A budget of zero: the first refusal is already past it, so this is the retry giving up
  // rather than a test waiting for it to.
  const service = queueing(fake, 0);
  const { id, generation } = await running(service);
  await service.write(id, "ab");
  await service.write(id, "cd");
  // The queue is full now, and nothing reads it.
  await assert.rejects(
    () => service.write(id, "ef"),
    (error: TerminalError) => error.code === "WriteQueueFull",
  );
  // The two that fitted are there; the refused one is not, and neither is anything after it.
  assert.equal(fake.readInput(), "abcd");
  assert.equal(fake.accepted(id, generation), 2);
});

test("TERM-4.2 a paste abandoned part-way closes the bracket it opened", async () => {
  const fake = new FakeNative();
  const service = queueing(fake, 0);
  const { id, generation } = await running(service);
  // One unit of three pieces, bracketed as xterm brackets a paste. The shell stops taking
  // input after the first, so the text and the closing marker never get there by themselves.
  fake.refuseWritesFrom = 1;
  const paste = `\u001b[200~${"x".repeat(MAX_WRITE_BYTES)}y\u001b[201~`;
  await assert.rejects(
    () => service.write(id, paste),
    (error: TerminalError) => error.code === "WriteFailed",
  );
  const sent = fake.calls
    .filter((c) => c.command === "write")
    .map((c) => (c.args as { data: string }).data);
  // The opening marker went, the rest did not -- and the close was sent anyway, past the queue
  // that had just refused. Without it the shell stays in paste mode and treats everything the
  // user types next as pasted text, which looks exactly like a terminal that has stopped.
  assert.ok(sent[0]!.startsWith("\u001b[200~"));
  assert.equal(sent.at(-1), "\u001b[201~");
  // Measured, not assumed: this shell refuses *everything* from the second piece on, so it
  // refuses the marker too and only the first piece was taken. What the fix guarantees is that
  // the marker is offered past the queue that failed, not that a shell which has stopped
  // reading will take it -- there is nothing further to try in that case, and `closePaste`
  // swallows the failure rather than turning a failed paste into two errors.
  assert.equal(fake.accepted(id, generation), 1);
});

test("TERM-4.2 the closing marker waits out a full queue rather than leaving paste mode on", async () => {
  const fake = new FakeNative();
  fake.inputCapacity = 1;
  // Budget zero, so the paste gives up at its first refusal -- with the queue still full. The
  // marker is refused too at that moment, which is the case the first version of this fix got
  // wrong: it tried once, gave up, and left the shell in paste mode for good.
  const service = queueing(fake, 0);
  const { id, generation } = await running(service);
  const paste = `\u001b[200~${"x".repeat(MAX_WRITE_BYTES)}y\u001b[201~`;
  const written = assert.rejects(
    () => service.write(id, paste),
    (error: TerminalError) => error.code === "WriteQueueFull",
  );
  // The shell reads what it was given, which is what makes room for the marker.
  const reader = setInterval(() => fake.drainInput(1), 1);
  try {
    await written;
    await settle();
  } finally {
    clearInterval(reader);
  }
  // Two pieces taken: the opening one, and the close -- so the shell is out of paste mode and
  // the user's next keystroke is a keystroke.
  assert.equal(fake.accepted(id, generation), 2);
  assert.ok(fake.readInput().endsWith("\u001b[201~"));
});

test("TERM-4.2 a paste whose shell never opened a bracket is not closed on failure", async () => {
  const fake = new FakeNative();
  const service = queueing(fake, 0);
  const { id } = await running(service);
  fake.refuseWritesFrom = 1;
  await assert.rejects(
    () => service.write(id, "x".repeat(MAX_WRITE_BYTES) + "y"),
    (error: TerminalError) => error.code === "WriteFailed",
  );
  // Nothing opened paste mode, so nothing closes it: an unasked-for `ESC[201~` is text the
  // shell will act on, and typing it into a program that never asked is its own bug.
  const sent = fake.calls
    .filter((c) => c.command === "write")
    .map((c) => (c.args as { data: string }).data);
  assert.ok(!sent.includes("\u001b[201~"));
});

test("TERM-4.2 a restart between pieces drops the rest of the unit instead of writing it", async () => {
  const fake = new FakeNative();
  fake.inputCapacity = 1;
  const service = queueing(fake);
  const { id, generation } = await running(service);
  // Three pieces into a queue of one. The first is taken; the second is refused and retried,
  // which is where the restart lands.
  const paste = "a".repeat(MAX_WRITE_BYTES) + "b".repeat(MAX_WRITE_BYTES) + "c";
  // The rejection is caught before the restart, not after: `write` answers as soon as the
  // restart drops its unit, and a promise nobody is listening to yet is an unhandled rejection
  // in the test rather than anything the app does -- `send` in TerminalView attaches its
  // handlers in the same expression.
  const written = assert.rejects(
    () => service.write(id, paste),
    (error: TerminalError) => error.code === "StaleGeneration",
  );
  await settle();
  service.restart(id);
  await settle();
  await written;
  const next = service.get(id)!.generation as number;
  assert.notEqual(next, generation);
  // Nothing of the paste reached the new shell: the rest of it belonged to the one that is gone,
  // and half a command run in a fresh shell is a command the user never typed there.
  assert.equal(fake.accepted(id, next), 0);
  assert.ok(
    fake.calls
      .filter((c) => c.command === "write")
      .every((c) => (c.args as { generation: number }).generation === generation),
  );
});

test("TERM-4.2 a restart frees input queued behind a native write that never answers", async () => {
  const fake = new FakeNative();
  const service = queueing(fake);
  const { id } = await running(service);
  // The first write goes out and nothing comes back. The drain loop is awaiting that very
  // promise, so nothing the loop does can free what is queued behind it -- which is why the
  // restart empties the queue itself rather than leaving it to the loop.
  fake.hangWrites = true;
  const stuck = assert.rejects(
    () => service.write(id, "first"),
    (error: TerminalError) => error.code === "StaleGeneration",
  );
  const behind = assert.rejects(
    () => service.write(id, "second"),
    (error: TerminalError) => error.code === "StaleGeneration",
  );
  await settle();
  service.restart(id);
  await settle();
  // Both answered, not just the one behind: the restart answers the stuck unit now, and the
  // loop's own answer when the call eventually returns reaches a settled promise.
  await Promise.all([stuck, behind]);
});

test("TERM-4.2 a late answer to the old shell's write does not discard the new shell's input", async () => {
  const fake = new FakeNative();
  const service = queueing(fake);
  const { id, generation } = await running(service);
  // The old shell's write is still in flight when the restart happens, and new input is
  // written for the new shell before that call finally answers. The drain loop then resumes
  // holding a unit that is no longer in the queue -- and the unit that *is* at the head belongs
  // to the new shell. Removing by position there would drop it and never answer its caller.
  fake.hangWrites = true;
  const old = assert.rejects(
    () => service.write(id, "old"),
    (error: TerminalError) => error.code === "StaleGeneration",
  );
  await settle();
  service.restart(id);
  await settle();
  const next = service.get(id)!.generation as number;
  const fresh = service.write(id, "new");
  await settle();
  fake.releaseWrites();
  await old;
  // The new shell's input was delivered and answered, not swallowed.
  await fresh;
  assert.equal(fake.accepted(id, next), 1);
  assert.notEqual(next, generation);
});

test("TERM-4.2 input written while a restart is in flight waits for the new shell", async () => {
  const fake = new FakeNative();
  const service = queueing(fake);
  const { id, generation } = await running(service);
  service.restart(id);
  await settle();
  const next = service.get(id)!.generation as number;
  await service.write(id, "hello");
  // Written after the restart, so it is the new shell's input and starts its count again.
  const sent = fake.calls
    .filter((c) => c.command === "write")
    .map((c) => c.args as { generation: number; sequence: number });
  assert.deepEqual(sent, [
    { sessionId: id, generation: next, data: "hello", sequence: 0 },
  ] as never);
  assert.notEqual(next, generation);
});

test("a resize while the shell is starting reaches it once it runs", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  fake.hold = true;
  const id = service.open({ title: "Shell", profile: profileOf("cmd.exe") });
  await settle();
  // The view measured itself before the shell was up.
  await service.resize(id, { cols: 132, rows: 40 });
  assert.equal(fake.count("resize"), 0);
  fake.release();
  await settle();
  await settle();
  const sent = fake.calls.filter((c) => c.command === "resize").map((c) => c.args);
  assert.deepEqual(sent, [
    { sessionId: id, generation: service.get(id)!.generation, dimensions: { cols: 132, rows: 40 } },
  ]);
});

test("TERM-7.2 a resize that failed is retried by the next fit to the same size", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const { id } = await running(service);
  const size = { cols: 100, rows: 30 };

  // The native resize fails. The recorded size must stay as it was, or the next fit -- which the
  // view keeps making at the size it measured -- is deduplicated away and the shell wraps its
  // output at the old width for as long as the terminal lives.
  fake.failResize = "Io: the console could not be resized.";
  await assert.rejects(() => service.resize(id, size));
  assert.deepEqual(
    service.get(id)!.dimensions,
    { cols: 80, rows: 24 },
    "a failed resize leaves the recorded size alone",
  );

  // The same fit again: attempted, not swallowed.
  await assert.rejects(() => service.resize(id, size));
  assert.equal(fake.count("resize"), 2, "the second fit reached the native side too");

  // And once the native side accepts it, the size is recorded and the retrying stops.
  fake.failResize = null;
  await service.resize(id, size);
  assert.deepEqual(service.get(id)!.dimensions, size);
  await service.resize(id, size);
  assert.equal(fake.count("resize"), 3, "a size that was accepted is deduplicated again");
});

test("TERM-7.2 a resize the shell never saw is still recorded", async () => {
  // No native call happens while the shell is starting, so there is nothing that could have
  // failed: the size is the view's own measurement and belongs in the record either way. This is
  // the case the fix must not break -- making the record wait for a call that is never made
  // would lose the size the terminal opens at.
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  fake.hold = true;
  const id = service.open({ title: "Shell", profile: profileOf("cmd.exe") });
  await settle();
  await service.resize(id, { cols: 132, rows: 40 });
  assert.equal(fake.count("resize"), 0);
  assert.deepEqual(service.get(id)!.dimensions, { cols: 132, rows: 40 });
});

// --- K. Re-attach (TERM-1) --------------------------------------------------------------------

/** Waits for a backoff of `ms` to fire, whatever the loop does in between. */
const after = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

test("TERM-1 a view the stream detaches is subscribed again, and shown the replay", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake, { reattachDelays: [5, 5, 5] });
  const { id, generation } = await running(service);
  const v = view();
  const attachment = service.attach(id, v.handlers);
  await settle();
  fake.output(id, generation, "hello");
  await settle();
  assert.equal(v.shown(), "hello");

  const first = attachment.subscriptionId;
  assert.ok(fake.detach(id, generation, first), "the stream detaches that view");
  await settle();
  // Not an ending: its session is still running, so the view is told it is coming back.
  assert.deepEqual(v.ends, []);
  assert.deepEqual(v.reattaches, [1]);

  await after(20);
  await settle();
  assert.notEqual(attachment.subscriptionId, first, "a fresh subscription");
  assert.equal(v.shown(), "hello", "the replay redraws what was on the screen");
  assert.deepEqual(v.ends, []);
  // And it is live again: the next output arrives without another re-attach.
  fake.output(id, generation, " again");
  await settle();
  assert.equal(v.shown(), "hello again");
  assert.deepEqual(v.reattaches, [1]);
});

test("TERM-1 a view that cannot keep a subscription is told it ended, once the tries run out", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake, { reattachDelays: [5, 5] });
  const { id, generation } = await running(service);
  const v = view();
  const attachment = service.attach(id, v.handlers);
  await settle();
  for (const attempt of [1, 2]) {
    assert.ok(fake.detach(id, generation, attachment.subscriptionId), `detach ${attempt}`);
    await settle();
    assert.deepEqual(v.ends, [], `still coming back after ${attempt}`);
    await after(20);
    await settle();
  }
  assert.deepEqual(v.reattaches, [1, 2]);
  // The third time there is nothing left to try: the view says so rather than sit silent.
  assert.ok(fake.detach(id, generation, attachment.subscriptionId));
  await settle();
  assert.deepEqual(v.ends, [
    "failed: This view stopped taking the terminal's output and was detached.",
  ]);
  assert.deepEqual(v.reattaches, [1, 2]);
});

test("TERM-1 a detach of a session that has ended is the end of the view, not a re-attach", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake, { reattachDelays: [5] });
  const { id, generation } = await running(service);
  const v = view();
  const attachment = service.attach(id, v.handlers);
  await settle();
  const subscription = attachment.subscriptionId;
  fake.end(id, generation, 0);
  await settle();
  assert.deepEqual(v.ends, ["ended: The shell exited."]);
  // Nothing to come back to, and the view already knows how it ended.
  assert.equal(fake.detach(id, generation, subscription), false);
  assert.deepEqual(v.reattaches, []);
});
