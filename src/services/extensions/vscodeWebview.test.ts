/**
 * EXT-31: VS Code webview panels -- behaviourally, on the window side: the probe extension runs
 * in Yavin's real host (`host.ts`) through the real layer (`vscode.js`), against the real webview
 * store (`webviews.ts`) over a native side that records what it is asked, and frames played as the
 * window holds them (`testing/vscodeHarness.ts`). The native side itself (the page, its policy,
 * files, ownership, navigation) is tested in Rust, and the frame's isolation in the packaged app.
 */
import assert from "node:assert/strict";
import test from "node:test";
import { ID, vscodeWorld } from "./testing/vscodeHarness.ts";
import {
  createWebviewStore,
  jsonWithin,
  MAX_MESSAGE,
  MAX_PANELS_PER_EXTENSION,
} from "./webviews.ts";

const OTHER = "acme.other";

async function ready() {
  const w = vscodeWorld();
  w.install();
  return w;
}

async function waitFor(condition: () => boolean, what: string, ms = 3000) {
  const until = Date.now() + ms;
  while (!condition()) {
    if (Date.now() > until) assert.fail(`timed out waiting: ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 2));
  }
}

/** Opens a panel in the probe (kept as `T.p`) and waits for the window to have it. */
async function panel(
  w: Awaited<ReturnType<typeof ready>>,
  options = "{ enableScripts: true }",
  from = ID,
) {
  const before = w.webviews.getSnapshot().length;
  await w.step(
    `T.p = vscode.window.createWebviewPanel("probe.view", "Probe view", vscode.ViewColumn.One, ${options});
     T.got = []; T.states = []; T.disposed = 0;
     T.p.webview.onDidReceiveMessage((m) => T.got.push(m));
     T.p.onDidChangeViewState((e) => T.states.push([e.webviewPanel.visible, e.webviewPanel.active]));
     T.p.onDidDispose(() => T.disposed++);`,
    from,
  );
  await waitFor(() => w.webviews.getSnapshot().length > before, "the panel");
  return w.webviews.getSnapshot().find((one) => one.extensionId === from)!;
}

test("a panel is a tab of its own, its page registered natively under a fresh token", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  const shown = await panel(w);
  assert.match(shown.id, new RegExp(`^${ID.replace(".", "\\.")}#webview#\\d+$`));
  assert.equal(shown.title, "Probe view");
  assert.equal(shown.viewType, "probe.view");
  assert.equal(shown.extensionName, "Probe probe");
  assert.equal(shown.scripts, true);
  const [opened] = w.webviewNative.opened;
  assert.match(opened.token, /^[0-9a-f]{32}$/);
  assert.equal(opened.extensionId, ID);
  assert.equal(opened.scripts, true);
  // Absent, not `[]`: that is how "no roots given, so the extension's whole copy" is spelled now
  // (EXT-6.2). `[]` reaching native means the opposite -- nowhere.
  assert.equal(opened.roots, undefined, "no roots given: the extension's whole copy");
  assert.equal(shown.url, `https://yavin-webview.invalid/${opened.token}/index.html`);
  // Its HTML and title go to the window; its HTML loads the page again.
  await w.step(`T.p.webview.html = "<h1>hello</h1>"; T.p.title = "Renamed";`);
  await waitFor(() => w.webviewNative.updates.some((u) => u.html === "<h1>hello</h1>"), "the HTML");
  await waitFor(() => w.webviews.getSnapshot()[0].title === "Renamed", "the title");
  assert.equal(w.webviews.getSnapshot()[0].revision, 1);
  assert.equal(await w.step("return T.p.webview.html;"), "<h1>hello</h1>");
  // Two panels never share a token.
  await w.step(`T.q = vscode.window.createWebviewPanel("probe.second", "Second", 1, {});`);
  await waitFor(() => w.webviewNative.opened.length === 2, "the second panel");
  assert.notEqual(w.webviewNative.opened[0].token, w.webviewNative.opened[1].token);
  assert.equal(w.webviewNative.opened[1].scripts, false, "scripts only when enabled");
});

test("messages pass both ways, JSON only and bounded; before the page is ready they wait", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  const shown = await panel(w);
  w.webviews.setShown(shown.key);
  // Not ready yet: the message waits for the page, and is delivered when it says it is ready.
  const frame = w.frame(shown.key, false);
  assert.equal(await w.step(`return await T.p.webview.postMessage({ hello: [1, 2] });`), true);
  assert.deepEqual(frame.received, []);
  // Nor is the frame heard before our page says it is ready (whatever it holds is not yet ours).
  frame.post("message", "too early");
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.deepEqual(await w.step("return T.got;"), [], "not heard before ready");
  // A "ready" from another revision's page (an earlier one still in the frame) is not ours.
  frame.post("ready", null);
  frame.post("ready", 99);
  assert.deepEqual(frame.received, [], "an earlier page's ready is not taken");
  frame.ready();
  assert.deepEqual(frame.received, [{ hello: [1, 2] }]);
  assert.equal(await w.step(`return await T.p.webview.postMessage("again");`), true);
  assert.deepEqual(frame.received.at(-1), "again");
  // The page's messages reach the extension's listener.
  frame.post("message", { from: "page", n: 7 });
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.deepEqual(await w.step("return T.got;"), [{ from: "page", n: 7 }]);
  // Too large either way: refused from the extension, dropped (and said) from the page.
  const big = "x".repeat(MAX_MESSAGE);
  assert.match(
    String(
      await w.step(
        `try { await T.p.webview.postMessage("${big.slice(0, 10)}".repeat(${MAX_MESSAGE / 10 + 1})); return "sent"; } catch (e) { return e.message; }`,
      ),
    ),
    // The shim's own refusal, which comes first going this way (HOST-2.4). Both limits used to
    // be exactly the frame the host protocol carries, leaving nothing for the JSON envelope or
    // the ids the host stamps on -- so a message just inside either one still produced an
    // oversized frame, and that frame was replaced on the way out.
    //
    // The two are enforced differently now, and deliberately: 338 KiB here, a third of the
    // budget counted in UTF-16 code units, because in the extension host counting bytes is per
    // character and a page-sized string costs a loop long enough to run the extension past its
    // call deadline. Yavin's side, below, is exact and in bytes, because `TextEncoder` is native
    // here. The stricter of the two binds first, which is the right way round.
    /at most 338 KiB/,
  );
  frame.post("message", big);
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal((await w.step("return T.got.length;")) as number, 1, "dropped");
  // Coming the other way it is Yavin that refuses, in bytes: 1016 KiB, the frame less its
  // envelope. A message from a page reaches the extension *as a host frame*, so this is the
  // direction the envelope allowance matters in.
  assert.match(w.webviewWarnings.join("\n"), /not JSON or was over 1016 KiB/);

  // Bytes, not UTF-16 code units: the check read `text.length`, which is the same number only
  // for ASCII, so 600 K emoji passed a 1 MiB check and were 2.4 MB on the wire.
  assert.equal(
    jsonWithin("\u{1f600}".repeat(400 * 1024), MAX_MESSAGE),
    null,
    "400 K emoji is 1.6 MB and does not fit",
  );
  assert.equal(
    typeof jsonWithin("y".repeat(600 * 1024), MAX_MESSAGE),
    "string",
    "while the same number of ASCII characters does",
  );
  // Something not of the bootstrap's shape is ignored.
  w.webviews.frameMessage(shown.key, { kind: "message", payload: "no marker" });
  w.webviews.frameMessage(shown.key, "plain string");
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal((await w.step("return T.got.length;")) as number, 1);
});

test("a page that floods the window is cut off at 500 messages a second, and said once", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  const shown = await panel(w);
  w.webviews.setShown(shown.key);
  const frame = w.frame(shown.key);
  // On the store's own clock, which the test holds still: each of these is dispatched into the
  // real host, and five hundred of those can take longer than a second on a loaded machine. Wall
  // time would make this a measurement of the machine -- and a window the clock empties mid-burst
  // would let the flood through, which is the defect below.
  for (let i = 0; i < 700; i++) frame.post("message", i);
  await waitFor(() => w.webviewWarnings.length > 0, "the warning");
  await new Promise((resolve) => setTimeout(resolve, 100));
  const got = (await w.step("return T.got.length;")) as number;
  assert.ok(got <= 500 && got >= 400, `${got} delivered`);
  assert.equal(w.webviewWarnings.filter((x) => /500 messages a second/.test(x)).length, 1);
});

test("a flood that crosses a second is still cut off: the window is the traffic's, not the clock's", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  const shown = await panel(w);
  w.webviews.setShown(shown.key);
  const frame = w.frame(shown.key);

  // Up to 200ms before a clock second, so that the 400ms below crosses it.
  w.webviewClock.advance(800);
  // Four hundred, then the clock crosses the second, then four hundred more: eight hundred
  // messages in 400ms of the store's time. Counted per clock second that was two sets of four
  // hundred, each under the cap, and the page flooded the window with nothing said.
  for (let i = 0; i < 400; i++) frame.post("message", i);
  w.webviewClock.advance(400);
  for (let i = 400; i < 800; i++) frame.post("message", i);

  await waitFor(() => w.webviewWarnings.length > 0, "the warning");
  await new Promise((resolve) => setTimeout(resolve, 100));
  const got = (await w.step("return T.got.length;")) as number;
  assert.ok(got <= 500 && got >= 400, `${got} delivered`);
  assert.equal(w.webviewWarnings.filter((x) => /500 messages a second/.test(x)).length, 1);
});

test("a page under the cap is not cut off for sending either side of a second", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  const shown = await panel(w);
  w.webviews.setShown(shown.key);
  const frame = w.frame(shown.key);

  // Four hundred a second, twice: a rate under the cap, and the window moves on with it.
  for (let i = 0; i < 400; i++) frame.post("message", i);
  w.webviewClock.advance(1100);
  for (let i = 400; i < 800; i++) frame.post("message", i);

  await new Promise((resolve) => setTimeout(resolve, 100));
  assert.deepEqual(
    w.webviewWarnings.filter((x) => /500 messages a second/.test(x)),
    [],
    "nothing was dropped, so nothing is said",
  );
  assert.equal(await w.step("return T.got.length;"), 800);
});

test("setState is kept for the page's next load, bounded and JSON", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  const shown = await panel(w);
  w.webviews.setShown(shown.key);
  const frame = w.frame(shown.key);
  frame.post("state", { scroll: 42 });
  assert.equal(w.webviews.stateOf(shown.key), '{"scroll":42}');
  await waitFor(
    () => w.webviewNative.updates.some((u) => u.setState && u.state === '{"scroll":42}'),
    "kept natively",
  );
  frame.post("state", { big: "x".repeat(300 * 1024) });
  assert.equal(w.webviews.stateOf(shown.key), '{"scroll":42}', "too large: not kept");
  assert.match(w.webviewWarnings.join("\n"), /state that was not JSON or was over 256 KiB/);
});

test("view state follows the tab in front; closing the tab disposes the panel and the extension hears it", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  const shown = await panel(w);
  w.webviews.setShown(shown.key);
  await new Promise((resolve) => setTimeout(resolve, 20));
  w.webviews.setShown(null);
  await new Promise((resolve) => setTimeout(resolve, 20));
  // Created visible and active (as in VS Code): only hiding it is a change.
  assert.deepEqual(await w.step("return [T.states, T.p.visible, T.p.active];"), [
    [[false, false]],
    false,
    false,
  ]);
  w.webviews.setShown(shown.key);
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.deepEqual(await w.step("return T.states.at(-1);"), [true, true]);
  w.webviews.setShown(null);
  // Hidden and not kept alive: a message is not delivered (as VS Code).
  assert.equal(await w.step(`return await T.p.webview.postMessage("lost");`), false);
  w.webviews.closeFromWindow(shown.key);
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal(await w.step("return T.disposed;"), 1);
  assert.equal(w.webviews.getSnapshot().length, 0);
  assert.deepEqual(w.webviewNative.closed, [w.webviewNative.opened[0].token]);
  assert.equal(
    await w.step(`return await T.p.webview.postMessage("after");`),
    false,
    "a disposed panel takes nothing",
  );
});

test("the extension disposing its panel closes it natively; reveal brings it to the front", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  const shown = await panel(w);
  const revealed = shown.revealed;
  await w.step("T.p.reveal(vscode.ViewColumn.One, true);");
  await waitFor(() => w.webviews.getSnapshot()[0].revealed === revealed + 1, "the reveal");
  assert.equal(w.webviews.getSnapshot()[0].focus, false, "preserveFocus said");
  await w.step("T.p.dispose(); T.p.dispose();");
  await waitFor(() => w.webviews.getSnapshot().length === 0, "gone");
  assert.equal(await w.step("return T.disposed;"), 1, "onDidDispose once");
  assert.equal(w.webviewNative.closed.length, 1);
});

test("one extension's panel is not another's: messages reach only the owner, and nothing of it can be touched", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  w.install(OTHER);
  // Both activated first: the in-process host shares one realm, and a probe's activation resets
  // the shared `T`.
  await w.step("return 1;", OTHER);
  await w.step("return 1;");
  const theirs = await panel(w, "{ enableScripts: true }", OTHER);
  await w.step(`T.theirGot = T.got; T.theirP = T.p;`, OTHER);
  const mine = await panel(w);
  w.webviews.setShown(mine.key);
  const frame = w.frame(mine.key);
  frame.post("message", "to the probe");
  await new Promise((resolve) => setTimeout(resolve, 30));
  assert.deepEqual(await w.step("return [T.got, T.theirGot];"), [["to the probe"], []]);
  // Not sent to the other at all (its layer would drop a message for a panel it does not own,
  // but the message must not reach it): every webview event the window sent went to its owner.
  const mineSent = w.sentEvents.filter((sent) => sent.id === mine.id);
  assert.ok(mineSent.some((sent) => sent.event === "webview.message"));
  assert.deepEqual(
    mineSent.filter((sent) => sent.extensionId !== ID),
    [],
    "nothing of my panel was sent to the other extension",
  );
  // The store refuses another owner outright (the permission checks refuse the id before it).
  for (const act of [
    () => w.webviews.postMessage(theirs.id, ID, theirs.generation, "x"),
    () => w.webviews.reveal(theirs.id, ID, theirs.generation, false),
  ])
    assert.throws(act, /No such webview panel of this extension/);
  await assert.rejects(
    w.webviews.update(theirs.id, ID, theirs.generation, { html: "<p>mine now</p>" }),
    /No such webview panel of this extension/,
  );
  assert.ok(!w.webviewNative.updates.some((u) => u.html === "<p>mine now</p>"));
  w.webviews.dispose(theirs.id, ID, theirs.generation);
  assert.ok(
    w.webviews.getSnapshot().some((one) => one.id === theirs.id),
    "not disposed by another",
  );
  // A frame of one panel cannot speak for another: its messages are its own panel's.
  w.webviews.frameMessage(theirs.key, { yavinWebview: 1, kind: "message", payload: "forged" });
  await new Promise((resolve) => setTimeout(resolve, 30));
  assert.deepEqual(
    await w.step("return T.theirGot;"),
    [],
    "no frame attached to theirs: nothing taken",
  );
});

test("an extension that stops (or crashes) takes its panels away, natively too, silently", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  await panel(w);
  await w.step(`vscode.window.createWebviewPanel("probe.b", "B", 1, {});`);
  await waitFor(() => w.webviews.getSnapshot().length === 2, "two panels");
  await w.manager.restart();
  assert.equal(w.webviews.getSnapshot().length, 0);
  assert.equal(w.webviewNative.closed.length, 2);
});

test("asWebviewUri serves the extension's own files only; roots outside it serve nothing", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  await panel(
    w,
    `{ enableScripts: true, localResourceRoots: [vscode.Uri.joinPath(T.context.extensionUri, "media"), vscode.Uri.file("C:/Windows")] }`,
  );
  const token = w.webviewNative.opened[0].token;
  assert.deepEqual(w.webviewNative.opened[0].roots, ["extension/media"], "the root inside it kept");
  const [inside, outside, csp] = (await w.step(
    `return [T.p.webview.asWebviewUri(vscode.Uri.joinPath(T.context.extensionUri, "media", "app main.js")).toString(),
             T.p.webview.asWebviewUri(vscode.Uri.file("C:/Users/me/secret.txt")).toString(),
             T.p.webview.cspSource];`,
  )) as string[];
  assert.equal(inside, `https://yavin-webview.invalid/${token}/res/extension/media/app%20main.js`);
  assert.equal(outside, `https://yavin-webview.invalid/${token}/outside`);
  assert.equal(csp, "https://yavin-webview.invalid");
  // Only roots outside: nothing served (never the whole copy).
  await w.step(
    `T.only = vscode.window.createWebviewPanel("probe.o", "O", 1, { localResourceRoots: [vscode.Uri.file("D:/elsewhere")] });`,
  );
  await waitFor(() => w.webviewNative.opened.length === 2, "the second panel");
  // An empty list, and no longer a sentinel folder name standing in for one (EXT-6.2): native
  // reads absent and empty as the two answers they are, so the shim can give the real one.
  assert.deepEqual(w.webviewNative.opened[1].roots, []);
  assert.match(
    (w.logs.get(ID) ?? []).join("\n"),
    /resource root outside the extension serves nothing/,
  );
});

test("a panel that names no roots sends none, not an empty list", async (t) => {
  // The other half of EXT-6.2, from this side: absent has to stay absent all the way to native,
  // because `[]` now means "nowhere" there and would serve the panel nothing at all.
  const w = await ready();
  t.after(() => w.manager.dispose());
  await panel(w);
  assert.equal(
    w.webviewNative.opened[0].roots,
    undefined,
    "no localResourceRoots given, so none sent",
  );
});

test("what Yavin does not do is said, not pretended; panels are bounded per extension", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  await panel(
    w,
    "{ enableScripts: true, enableCommandUris: true, portMapping: [{ webviewPort: 1, extensionHostPort: 2 }] }",
  );
  const logs = (w.logs.get(ID) ?? []).join("\n");
  assert.match(logs, /command links \(enableCommandUris\) do nothing/);
  assert.match(logs, /port mapping is not supported/);
  for (let i = 1; i < MAX_PANELS_PER_EXTENSION; i++)
    await w.step(`vscode.window.createWebviewPanel("probe.n${i}", "N", 1, {});`);
  await waitFor(() => w.webviews.getSnapshot().length === MAX_PANELS_PER_EXTENSION, "all panels");
  await w.step(
    `T.extra = vscode.window.createWebviewPanel("probe.extra", "Extra", 1, {}); T.extraGone = 0; T.extra.onDidDispose(() => T.extraGone++);`,
  );
  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.equal(w.webviews.getSnapshot().length, MAX_PANELS_PER_EXTENSION);
  assert.equal(await w.step("return T.extraGone;"), 1, "refused by the window: disposed, and said");
  assert.match(
    (w.logs.get(ID) ?? []).join("\n"),
    /could not be shown: At most 16 webview panels per extension/,
  );
});

test("telling the store which tab is in front, again and again, is news only when it changes", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  const shown = await panel(w);
  let heard = 0;
  w.webviews.subscribe(() => heard++);
  w.webviews.setShown(shown.key);
  const first = w.webviews.getSnapshot();
  w.webviews.setShown(shown.key);
  w.webviews.setShown(shown.key);
  assert.equal(heard, 1, "one change, one notice");
  assert.equal(w.webviews.getSnapshot(), first, "the same snapshot while nothing changes");
});

test("a frame that loads without our page is served the panel's page again, at most 3 times a minute", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  const shown = await panel(w);
  w.webviews.setShown(shown.key);
  const grace = () => new Promise((resolve) => setTimeout(resolve, 40));
  // Our page: it answers the window's ping after its load -- nothing to do.
  const ours = w.frame(shown.key);
  w.webviews.frameLoaded(shown.key);
  const ping = ours.received.at(-1) as { yavinPing: number };
  assert.equal(typeof ping.yavinPing, "number", "the window asks");
  ours.post("pong", ping.yavinPing);
  await grace();
  assert.equal(w.webviews.getSnapshot()[0].revision, 0);
  // A wrong answer is no answer.
  // Something else loaded (WebView2's page for a cancelled navigation): served again.
  for (let i = 1; i <= 3; i++) {
    w.frame(shown.key, false);
    w.webviews.frameLoaded(shown.key);
    await grace();
    assert.equal(w.webviews.getSnapshot()[0].revision, i, `restore ${i}`);
  }
  // A page that keeps leaving is left as it is, and said once.
  w.frame(shown.key, false);
  w.webviews.frameLoaded(shown.key);
  await grace();
  w.webviews.frameLoaded(shown.key);
  await grace();
  assert.equal(w.webviews.getSnapshot()[0].revision, 3);
  assert.equal(w.webviewWarnings.filter((x) => /keeps leaving its page/.test(x)).length, 1);
  assert.equal(w.webviewWarnings.filter((x) => /tried to leave its page/.test(x)).length, 3);
});

test("a frame that loads something else is served its page again; a load of our page, answering the ping, is not", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  const shown = await panel(w);
  w.webviews.setShown(shown.key);
  const grace = () => new Promise((resolve) => setTimeout(resolve, 40));
  const frame = w.frame(shown.key);
  // The page goes, and WebView2's own page loads in its place: it answers nothing.
  frame.post("leaving", null);
  w.webviews.frameLoaded(shown.key);
  await grace();
  assert.equal(w.webviews.getSnapshot()[0].revision, 1, "served again");
  assert.match(w.webviewWarnings.join("\n"), /tried to leave its page/);
  // Nothing is sent to a frame that is not our page.
  assert.equal(
    await w.step(`return await T.p.webview.postMessage("to nobody");`),
    true,
    "it waits",
  );
  assert.ok(!frame.received.includes("to nobody"));
  // Yavin's own reload: the new page answers the ping -- nothing more happens.
  const again = w.frame(shown.key);
  w.webviews.frameLoaded(shown.key);
  const ping = again.received.find((m) => (m as { yavinPing?: number })?.yavinPing) as {
    yavinPing: number;
  };
  again.post("pong", ping.yavinPing);
  await grace();
  assert.equal(w.webviews.getSnapshot()[0].revision, 1);
  // An answer to an older ping is no answer.
  const stale = w.frame(shown.key);
  w.webviews.frameLoaded(shown.key);
  stale.post("pong", ping.yavinPing);
  await grace();
  assert.equal(w.webviews.getSnapshot()[0].revision, 2);
});

test("a frame that keeps an earlier page after an update (its navigation dropped) is given its page again; the right page's ready ends it", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  const shown = await panel(w);
  w.webviews.setShown(shown.key);
  const revision = () => w.webviews.getSnapshot()[0].revision;
  const watch = () => new Promise((resolve) => setTimeout(resolve, 60));
  const first = w.frame(shown.key);
  // The extension sets new HTML: the frame is given the next page (as the component does on a
  // new address), but WebView2 keeps the earlier one, which says ready for its own revision.
  await w.step(`T.p.webview.html = "<p>next</p>"; return 1;`);
  await new Promise((resolve) => setTimeout(resolve, 20));
  const given = revision();
  assert.ok(given > shown.revision, "the update is a new page");
  w.webviews.attachFrame(shown.key, first.window);
  first.post("ready", given - 1);
  assert.equal(await w.step(`return await T.p.webview.postMessage("for the new page");`), true);
  assert.ok(!first.received.includes("for the new page"), "nothing sent to the earlier page");
  await watch();
  assert.equal(revision(), given + 1, "its page is given again");
  assert.match(w.webviewWarnings.join("\n"), /did not show its page; its page was shown again/);
  // The page it was given this time says ready: it is ours, and nothing more happens.
  const second = w.frame(shown.key);
  assert.ok(second.received.includes("for the new page"), "the waiting message is delivered");
  await watch();
  assert.equal(revision(), given + 1);
});

test("a page without scripts has no bootstrap to say it is ready: it is not served again for that", async (t) => {
  const w = await ready();
  t.after(() => w.manager.dispose());
  const shown = await panel(w, "{ enableScripts: false }");
  w.webviews.setShown(shown.key);
  w.frame(shown.key, false);
  await new Promise((resolve) => setTimeout(resolve, 60));
  assert.equal(w.webviews.getSnapshot()[0].revision, shown.revision);
  assert.deepEqual(
    w.webviewWarnings.filter((x) => /did not show its page/.test(x)),
    [],
  );
});

// --- Generations (FEXT-2.3) -------------------------------------------------------------------
// A host process numbers its panels from one, so the generation that replaces another names its
// first panel exactly as the first did. These drive the store itself, because the overlap is of
// two host generations and the harness has one: a generation that is going and one that has
// started, at the same time, is what a crash or a late teardown leaves.

/** A store over a native side that records what it is asked, as the harness's does. */
function store() {
  const opened: string[] = [];
  const closed: string[] = [];
  const warnings: string[] = [];
  const webviews = createWebviewStore(
    {
      open: async (request) => {
        opened.push(request.token);
        return `https://yavin-webview.invalid/${request.token}/index.html`;
      },
      update: async () => {},
      close: async (token) => void closed.push(token),
    },
    (text) => warnings.push(text),
  );
  let tokens = 0;
  const heard: string[] = [];
  /** Panel number `n` of `generation`, as a host of that generation would name it. */
  const open = (generation: number, n = 1, extensionId = ID) =>
    webviews.create(
      {
        id: `${extensionId}#webview#${n}`,
        generation,
        extensionId,
        extensionName: "Probe probe",
        token: `${++tokens}`.padStart(32, "0"),
        viewType: "probe.view",
        title: `Panel ${n} of ${generation}`,
        scripts: true,
        retain: false,
        roots: [],
        preserveFocus: false,
      },
      {
        message: () => {},
        viewState: () => {},
        disposed: () => heard.push(`${generation}:${n}`),
      },
    );
  return { webviews, open, opened, closed, warnings, heard };
}

test("two host generations each open their first panel for the same extension, and both exist", async () => {
  const s = store();
  await s.open(1);
  // The generation that replaced it names its first panel exactly as the first did. Keyed by the
  // id alone this was refused ("That webview panel already exists"), so the extension's first
  // panel after a restart never opened while the old generation's was still in the window.
  await s.open(2);
  const panels = s.webviews.getSnapshot();
  assert.equal(panels.length, 2);
  assert.deepEqual(
    panels.map((one) => one.id),
    [`${ID}#webview#1`, `${ID}#webview#1`],
    "the same id, as two hosts each name their first panel",
  );
  assert.deepEqual(
    panels.map((one) => one.key),
    [`1:${ID}#webview#1`, `2:${ID}#webview#1`],
    "two panels in the window",
  );
  assert.equal(s.opened.length, 2, "each registered natively under its own token");
});

test("a generation ending takes its own panels only: the one that replaced it keeps its panel", async () => {
  const s = store();
  await s.open(1);
  await s.open(2);
  const [old, fresh] = s.webviews.getSnapshot();
  // The old generation stops (or crashed, or the extension was disabled there).
  s.webviews.disposeExtension(ID, 1);
  const left = s.webviews.getSnapshot();
  assert.deepEqual(
    left.map((one) => one.key),
    [fresh.key],
    "only the old generation's panel went",
  );
  assert.deepEqual(s.closed, [old.url.split("/")[3]], "its page closed natively, and only its");
  assert.deepEqual(s.heard, [], "an extension is not told its panels went with its host");
  // The window still holds the live panel, and its extension can still use it.
  s.webviews.setShown(fresh.key);
  assert.equal(s.webviews.postMessage(fresh.id, ID, 2, "still here"), true);
});

test("a generation cannot dispose, reveal or speak to the panel of the one that replaced it", async () => {
  const s = store();
  await s.open(1);
  await s.open(2);
  const [, fresh] = s.webviews.getSnapshot();
  const id = `${ID}#webview#1`;
  // Each of these carries the generation that asked. The old one asking for "panel 1" must not
  // reach the new one's, which bears the same id.
  s.webviews.dispose(id, ID, 1);
  assert.deepEqual(
    s.webviews.getSnapshot().map((one) => one.key),
    [fresh.key],
    "its own went; the live one stayed",
  );
  for (const act of [
    () => s.webviews.postMessage(id, ID, 1, "x"),
    () => s.webviews.reveal(id, ID, 1, false),
  ])
    assert.throws(act, /No such webview panel of this extension/);
  await assert.rejects(
    s.webviews.update(id, ID, 1, { title: "theirs now" }),
    /No such webview panel of this extension/,
  );
  assert.equal(s.webviews.getSnapshot()[0].title, fresh.title, "untouched");
  // The generation that owns it still can.
  s.webviews.reveal(id, ID, 2, false);
  assert.equal(s.webviews.getSnapshot()[0].revealed, fresh.revealed + 1);
});
