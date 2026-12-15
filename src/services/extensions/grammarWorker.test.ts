import assert from "node:assert/strict";
import test from "node:test";

import type { GrammarDefinition } from "./declarative.ts";
import {
  createGrammarWorker,
  QUEUE_TIMEOUT_MS,
  TIMEOUT_STRIKES,
  TOKENIZE_TIMEOUT_MS,
  type GrammarWorkerPort,
} from "./grammarWorker.ts";

const grammar = (scopeName: string, extensionId = "acme.lang"): GrammarDefinition =>
  ({
    scopeName,
    extensionId,
    path: `syntaxes/${scopeName}.json`,
    text: "{}",
    language: scopeName.replace("source.", ""),
  }) as unknown as GrammarDefinition;

/** A worker the test drives: it records what it was sent and answers when told to. */
function fakeWorker() {
  const sent: { type: string; id?: number; scopeName?: string; text?: string }[] = [];
  const spawned: { terminated: boolean }[] = [];
  let live: { port: GrammarWorkerPort; terminated: boolean } | null = null;
  const deliver = (data: unknown) => live?.port.onmessage?.({ data });
  const spawn = (): GrammarWorkerPort => {
    const made = { terminated: false };
    spawned.push(made);
    const port: GrammarWorkerPort = {
      onmessage: null,
      postMessage: (message) => void sent.push(message as { type: string }),
      terminate: () => {
        made.terminated = true;
        if (live?.port === port) live = null;
      },
    };
    live = { port, terminated: false };
    return port;
  };
  return {
    spawn,
    sent,
    spawned,
    /** What was asked of the worker, newest last. */
    jobs: () => sent.filter((one) => one.type === "tokenize"),
    /** The worker says it has begun work on a job, as it does before doing any. */
    started: (id: number) => deliver({ type: "started", id }),
    /** The worker answers a job. */
    tokens: (id: number, lines: number[][] = [[0, 1, 0]]) => deliver({ type: "tokens", id, lines }),
    failed: (id: number, error = "no such grammar") => deliver({ type: "tokens", id, error }),
    problems: (problems: string[]) => deliver({ type: "problems", problems }),
  };
}

/**
 * Lets queued promise work run. Microtasks only: the tests that mock timers would wait forever
 * on a `setTimeout` nobody ticks.
 */
const tick = async (times = 6) => {
  for (let i = 0; i < times; i++) await Promise.resolve();
};

/** A cancellation token the test controls, in Monaco's shape. */
function cancellation() {
  const listeners = new Set<() => void>();
  const token = {
    isCancellationRequested: false,
    onCancellationRequested(listener: () => void) {
      listeners.add(listener);
      return { dispose: () => void listeners.delete(listener) };
    },
  };
  return {
    token,
    cancel() {
      token.isCancellationRequested = true;
      for (const listener of [...listeners]) listener();
    },
  };
}

test("FEXT-5.1 jobs waiting behind a slow one are not timed as if they were running", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const fake = fakeWorker();
  const struck: string[] = [];
  const worker = createGrammarWorker({
    spawn: fake.spawn,
    onStruckOut: (scopeName) => void struck.push(scopeName),
  });
  worker.setGrammars([grammar("source.slow"), grammar("source.quick")]);

  // One slow job, then three that would each be long past 4 s if the clock had started when
  // they were asked for -- which is what a timer armed at `postMessage` used to do.
  const slow = worker.tokenize("source.slow", "file:///a.slow", "x".repeat(200_000));
  const rest = [1, 2, 3].map((n) => worker.tokenize("source.quick", `file:///${n}.quick`, "small"));
  await tick();
  assert.equal(fake.jobs().length, 1, "one at the worker at a time");

  // The slow one runs for three seconds and answers: inside its budget.
  fake.started(1);
  t.mock.timers.tick(3_000);
  fake.tokens(1);
  assert.deepEqual(await slow, { lines: [[0, 1, 0]] });

  // Each of the three then waits ten seconds for its turn in the worker's own event loop before
  // it begins -- and finishes the moment it does. A clock armed at `postMessage` would have
  // taken all three for runaways.
  for (const id of [2, 3, 4]) {
    await tick();
    assert.equal(fake.jobs().length, id, `job ${id} was sent`);
    t.mock.timers.tick(10_000);
    assert.equal(worker.running(), null, "waiting, not running");
    fake.started(id);
    assert.equal(worker.running(), "source.quick");
    fake.tokens(id);
  }
  assert.deepEqual(await Promise.all(rest), [
    { lines: [[0, 1, 0]] },
    { lines: [[0, 1, 0]] },
    { lines: [[0, 1, 0]] },
  ]);
  assert.deepEqual(struck, [], "nothing was blamed");
  assert.equal(worker.strikesOf("source.quick"), 0);
  worker.dispose();
});

test("FEXT-5.1 the grammar that was running is the one blamed, after three strikes", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const fake = fakeWorker();
  const struck: [string, number][] = [];
  const worker = createGrammarWorker({
    spawn: fake.spawn,
    onStruckOut: (scopeName, length) => void struck.push([scopeName, length]),
  });
  worker.setGrammars([grammar("source.runaway"), grammar("source.quick")]);

  for (let strike = 1; strike <= TIMEOUT_STRIKES; strike++) {
    // The runaway one starts, and a job for another grammar waits behind it.
    const runaway = worker.tokenize("source.runaway", `file:///${strike}.rw`, "x".repeat(10));
    const waiting = worker.tokenize("source.quick", `file:///${strike}.q`, "small");
    await tick();
    const id = fake.jobs().at(-1)!.id!;
    fake.started(id);
    assert.equal(worker.running(), "source.runaway");

    t.mock.timers.tick(TOKENIZE_TIMEOUT_MS);
    assert.equal(await runaway, null);
    assert.equal(worker.strikesOf("source.runaway"), strike);
    assert.equal(
      worker.strikesOf("source.quick"),
      0,
      "the one that was merely waiting is not blamed",
    );
    // The worker was ended and a fresh one took the job that was waiting behind it.
    assert.equal(fake.spawned.at(-2)?.terminated, true);
    await tick();
    const next = fake.jobs().at(-1)!;
    assert.equal(next.scopeName, "source.quick");
    fake.started(next.id!);
    fake.tokens(next.id!);
    assert.deepEqual(await waiting, { lines: [[0, 1, 0]] });
  }

  assert.deepEqual(struck, [["source.runaway", 10]], "said once, at the end of its chances");
  assert.equal(worker.isDropped("source.runaway"), true);
  assert.equal(worker.isDropped("source.quick"), false);
  // Dropped: no further job for it reaches the worker at all.
  const before = fake.jobs().length;
  assert.equal(await worker.tokenize("source.runaway", "file:///z.rw", "x"), null);
  assert.equal(fake.jobs().length, before);
  worker.dispose();
});

test("FEXT-5.1 a newer request for the same document replaces the one not yet sent", async () => {
  const fake = fakeWorker();
  const worker = createGrammarWorker({ spawn: fake.spawn });
  worker.setGrammars([grammar("source.x")]);

  const first = worker.tokenize("source.x", "file:///a.x", "one");
  const blocking = fake.jobs().length;
  void blocking;
  await tick();
  // The first is at the worker; the next two are asked for while it is still running.
  const second = worker.tokenize("source.x", "file:///b.x", "two");
  const third = worker.tokenize("source.x", "file:///b.x", "three");
  await tick();
  assert.equal(fake.jobs().length, 1, "still only the first was sent");
  assert.equal(await second, null, "superseded before it was ever sent");

  fake.started(1);
  fake.tokens(1);
  assert.deepEqual(await first, { lines: [[0, 1, 0]] });
  await tick();
  const sent = fake.jobs();
  assert.equal(sent.length, 2, "one job for the second document, not two");
  assert.equal(sent[1].text, "three", "and it is the newest text");
  fake.started(sent[1].id!);
  fake.tokens(sent[1].id!);
  assert.deepEqual(await third, { lines: [[0, 1, 0]] });
  worker.dispose();
});

test("FEXT-5.1 a request already at the worker is superseded by discarding its answer", async () => {
  const fake = fakeWorker();
  const worker = createGrammarWorker({ spawn: fake.spawn });
  worker.setGrammars([grammar("source.x")]);

  const stale = worker.tokenize("source.x", "file:///a.x", "old");
  await tick();
  fake.started(1);
  const fresh = worker.tokenize("source.x", "file:///a.x", "new");
  // It cannot be unsent, so it is left to finish -- and its tokens are not this document's.
  fake.tokens(1, [[0, 9, 9]]);
  assert.equal(await stale, null);
  await tick();
  const second = fake.jobs().at(-1)!;
  assert.equal(second.text, "new");
  fake.started(second.id!);
  fake.tokens(second.id!);
  assert.deepEqual(await fresh, { lines: [[0, 1, 0]] });
  worker.dispose();
});

test("FEXT-5.1 a cancelled request answers null, and a queued one is never sent", async () => {
  const fake = fakeWorker();
  const worker = createGrammarWorker({ spawn: fake.spawn });
  worker.setGrammars([grammar("source.x")]);

  const running = cancellation();
  const queued = cancellation();
  const first = worker.tokenize("source.x", "file:///a.x", "a", running.token);
  const second = worker.tokenize("source.x", "file:///b.x", "b", queued.token);
  await tick();
  fake.started(1);

  queued.cancel();
  assert.equal(await second, null, "a cancelled job that was waiting is dropped");
  running.cancel();
  assert.equal(await first, null, "and the running one answers at once");

  // The cancelled running job still finishes in the worker; its tokens go nowhere.
  fake.tokens(1);
  await tick();
  assert.equal(fake.jobs().length, 1, "the cancelled queued job was never sent");

  // A token already cancelled is not even a job.
  const gone = cancellation();
  gone.cancel();
  assert.equal(await worker.tokenize("source.x", "file:///c.x", "c", gone.token), null);
  assert.equal(fake.jobs().length, 1);
  worker.dispose();
});

test("FEXT-5.1 a worker that never says it started is ended, and no grammar is blamed", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const fake = fakeWorker();
  let unresponsive = 0;
  const struck: string[] = [];
  const worker = createGrammarWorker({
    spawn: fake.spawn,
    onUnresponsive: () => void unresponsive++,
    onStruckOut: (scopeName) => void struck.push(scopeName),
  });
  worker.setGrammars([grammar("source.x")]);
  const job = worker.tokenize("source.x", "file:///a.x", "a");
  await tick();

  // Four seconds is nothing here: the grammar has not been told to start.
  t.mock.timers.tick(TOKENIZE_TIMEOUT_MS);
  assert.equal(unresponsive, 0);
  assert.equal(worker.strikesOf("source.x"), 0);

  t.mock.timers.tick(QUEUE_TIMEOUT_MS - TOKENIZE_TIMEOUT_MS);
  assert.equal(await job, null);
  assert.equal(unresponsive, 1, "the worker was ended for it");
  assert.deepEqual(struck, [], "the grammar is not blamed for a worker that did not run it");
  assert.equal(worker.strikesOf("source.x"), 0);
  assert.equal(worker.isDropped("source.x"), false);
  worker.dispose();
});

test("FEXT-5.1 what the worker says about the grammars it was given reaches the window", async () => {
  const fake = fakeWorker();
  const problems: string[][] = [];
  const worker = createGrammarWorker({
    spawn: fake.spawn,
    onProblems: (list) => void problems.push([...list]),
  });
  worker.setGrammars([grammar("source.x")]);
  assert.deepEqual(fake.sent[0], {
    type: "grammars",
    grammars: [{ scopeName: "source.x", path: "syntaxes/source.x.json", text: "{}" }],
  });
  fake.problems(["source.x: include not found"]);
  assert.deepEqual(problems, [["source.x: include not found"]]);

  // A failure the worker reports for a job is not a timeout and costs no strike.
  const job = worker.tokenize("source.x", "file:///a.x", "a");
  await tick();
  fake.started(1);
  fake.failed(1);
  assert.equal(await job, null);
  assert.equal(worker.strikesOf("source.x"), 0);
  worker.dispose();
});

test("FEXT-5.1 with no grammars there is no worker, and nothing is asked of one", async () => {
  const fake = fakeWorker();
  const worker = createGrammarWorker({ spawn: fake.spawn });
  assert.equal(await worker.tokenize("source.x", "file:///a.x", "a"), null);
  assert.equal(fake.spawned.length, 0);
  worker.setGrammars([]);
  assert.equal(fake.spawned.length, 0, "an empty list starts nothing");
  worker.setGrammars([grammar("source.x")]);
  assert.equal(fake.spawned.length, 1);
  // Replacing the grammars ends the worker, and anything in flight with it.
  const job = worker.tokenize("source.x", "file:///a.x", "a");
  await tick();
  worker.setGrammars([grammar("source.y")]);
  assert.equal(await job, null, "a job the ended worker was holding answers null");
  assert.equal(fake.spawned[0].terminated, true);
  assert.equal(fake.spawned.length, 2);
  worker.dispose();
  assert.equal(fake.spawned[1].terminated, true);
});
