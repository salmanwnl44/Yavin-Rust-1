import assert from "node:assert/strict";
import test from "node:test";
import { orderedSender } from "./orderedSend.ts";

const tick = () => new Promise<void>((resolve) => setImmediate(resolve));

test("LANG-1 messages are handed over in the order sent, however long each takes", async () => {
  const arrived: string[] = [];
  const started: string[] = [];
  // The first message is slow to be accepted (it is large); the second is instant.
  const send = orderedSender(async (message: string) => {
    started.push(message);
    if (message === "didOpen") await new Promise((resolve) => setTimeout(resolve, 20));
    arrived.push(message);
  });
  const all = Promise.all([send("didOpen"), send("completion"), send("didChange")]);
  await tick();
  // Nothing overtakes: the second is not even started while the first is on its way.
  assert.deepEqual(started, ["didOpen"]);
  await all;
  assert.deepEqual(arrived, ["didOpen", "completion", "didChange"]);
});

test("LANG-1 a message that fails rejects alone; the ones after it are still sent", async () => {
  const arrived: string[] = [];
  const send = orderedSender(async (message: string) => {
    if (message === "bad") throw new Error("the server has gone");
    arrived.push(message);
  });
  const results = await Promise.allSettled([send("a"), send("bad"), send("b")]);
  assert.deepEqual(
    results.map((result) => result.status),
    ["fulfilled", "rejected", "fulfilled"],
  );
  assert.deepEqual(arrived, ["a", "b"]);
  // A later send, made after everything settled, still goes through.
  await send("c");
  assert.deepEqual(arrived, ["a", "b", "c"]);
});
