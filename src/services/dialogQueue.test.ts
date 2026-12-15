import assert from "node:assert/strict";
import test from "node:test";

import { createDialogQueue } from "./dialogQueue.ts";

/** A dialog, as far as the queue is concerned. */
const ask = (name: string) => ({ name });

test("FEXT-6.3 a dialog asked for while one is showing waits instead of replacing it", () => {
  const queue = createDialogQueue<{ name: string }>();
  let published = 0;
  queue.subscribe(() => void published++);

  const review = ask("permission review");
  queue.request(review);
  assert.equal(queue.showing(), review);
  assert.equal(queue.waiting(), 0);

  // A save prompt, a git confirmation, another install's review: whatever it is, the review the
  // user is reading used to be replaced by it and told it had been dismissed.
  const save = ask("save before closing");
  queue.request(save);
  assert.equal(queue.showing(), review, "the one in front is not disturbed");
  assert.equal(queue.waiting(), 1);
  assert.equal(published, 2, "and the window is told, so it can say one is waiting");

  // The user answers the review; the save prompt takes its place.
  queue.close(review);
  assert.equal(queue.showing(), save);
  assert.equal(queue.waiting(), 0);
  queue.close(save);
  assert.equal(queue.showing(), null);
});

test("FEXT-6.3 they are shown in the order they were asked for", () => {
  const queue = createDialogQueue<{ name: string }>();
  const all = ["first", "second", "third"].map(ask);
  for (const one of all) queue.request(one);
  for (const one of all) {
    assert.equal(queue.showing(), one);
    queue.close(one);
  }
  assert.equal(queue.showing(), null);
  assert.equal(queue.waiting(), 0);
});

test("FEXT-6.3 a request withdrawn while it waits is never shown", () => {
  const queue = createDialogQueue<{ name: string }>();
  const front = ask("front");
  const later = ask("an install the user then cancelled");
  queue.request(front);
  const withdraw = queue.request(later);

  assert.equal(withdraw(), true);
  assert.equal(queue.waiting(), 0);
  queue.close(front);
  assert.equal(queue.showing(), null, "a review for a cancelled install is not shown afterwards");
  assert.equal(withdraw(), false, "and withdrawing it again is nothing");
});

test("FEXT-6.3 a dialog the user is already looking at cannot be taken away", () => {
  const queue = createDialogQueue<{ name: string }>();
  const front = ask("front");
  const withdraw = queue.request(front);
  assert.equal(withdraw(), false, "it is theirs to answer");
  assert.equal(queue.showing(), front);
});

test("FEXT-6.3 a late close from a dialog that is gone does not move the queue on", () => {
  const queue = createDialogQueue<{ name: string }>();
  const first = ask("first");
  const second = ask("second");
  const third = ask("third");
  queue.request(first);
  queue.request(second);
  queue.request(third);
  queue.close(first);
  assert.equal(queue.showing(), second);

  // The element of the first dialog unmounts and reports closing, after its turn is over.
  queue.close(first);
  assert.equal(queue.showing(), second, "the one in front stays in front");
  assert.equal(queue.waiting(), 1);
});

test("FEXT-6.3 a waiting dialog that closes itself leaves the front alone", () => {
  const queue = createDialogQueue<{ name: string }>();
  const front = ask("front");
  const waiting = ask("waiting");
  queue.request(front);
  queue.request(waiting);
  queue.close(waiting);
  assert.equal(queue.showing(), front);
  assert.equal(queue.waiting(), 0);
  queue.close(front);
  assert.equal(queue.showing(), null);
});

test("FEXT-6.3 clearing takes everything, and says so once", () => {
  const queue = createDialogQueue<{ name: string }>();
  let published = 0;
  queue.subscribe(() => void published++);
  queue.request(ask("one"));
  queue.request(ask("two"));
  published = 0;
  queue.clear();
  assert.equal(queue.showing(), null);
  assert.equal(queue.waiting(), 0);
  assert.equal(published, 1);
  queue.clear();
  assert.equal(published, 1, "nothing to clear is not a change");
});

test("FEXT-6.3 one listener failing does not stop the others being told", () => {
  const queue = createDialogQueue<{ name: string }>();
  let told = 0;
  queue.subscribe(() => {
    throw new Error("a render failed");
  });
  queue.subscribe(() => void told++);
  queue.request(ask("one"));
  assert.equal(told, 1);
});
