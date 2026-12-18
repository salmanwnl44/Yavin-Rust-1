import assert from "node:assert/strict";
import test from "node:test";
import {
  cellRanges,
  editorTerminalCwd,
  findPathLinks,
  logicalLine,
  resolvePathLink,
  revealableFolder,
  revealableFolderOnDisk,
  terminalCwdFor,
  watchFinishedCommands,
  type TerminalRow,
} from "./terminalIde.ts";
import { initialShellState, reduceShell, type TerminalShellState } from "./terminalShell.ts";
import { createTerminalService, createTerminalServices } from "./terminalService.ts";
import { createTerminalUi } from "./terminalUi.ts";
import { createProfileRegistry } from "./terminalProfiles.ts";
import { FakeNative } from "./terminalNative.fake.ts";
import type { WorkspaceId } from "./terminalProtocol.ts";

const A = "file://c:/a" as WorkspaceId;
const B = "file://c:/b" as WorkspaceId;
const settle = () => new Promise((resolve) => setTimeout(resolve, 0));
const BASH = { integration: "available", pathStyle: "msys" } as const;
const WORK = ["C:/work"];

const reported = (
  uri: string,
  local = true,
  hint: Parameters<typeof initialShellState>[0] = BASH,
): TerminalShellState => reduceShell(initialShellState(hint), { signal: "cwd", uri, local });

// --- Explorer / editor -> terminal ------------------------------------------------------------

test("Explorer: a folder opens in itself, a file in its folder, the root in the root", () => {
  assert.equal(terminalCwdFor({ path: "C:/work/src", isDir: true }), "C:/work/src");
  assert.equal(terminalCwdFor({ path: "C:\\work\\src\\main.ts", isDir: false }), "C:/work/src");
  assert.equal(terminalCwdFor({ path: "C:/work", isDir: true }), "C:/work");
  assert.equal(terminalCwdFor({ path: "/home/me/a.ts", isDir: false }), "/home/me");
  // A file at a drive's root is in the root, not above it.
  assert.equal(terminalCwdFor({ path: "C:/a.ts", isDir: false }), "C:/");
  // Not a resource: nothing to start in.
  assert.equal(terminalCwdFor({ path: "relative/x", isDir: true }), null);
});

test("editor: a file on disk opens in its folder; untitled and proposed in the workspace root", () => {
  const disk = { source: { kind: "disk" }, path: "C:/work/src/main.ts" };
  assert.equal(editorTerminalCwd(disk, "C:/work"), "C:/work/src");
  assert.equal(
    editorTerminalCwd({ source: { kind: "untitled" }, path: null }, "C:/work"),
    "C:/work",
  );
  // A proposal names where a file would go; that folder may not exist yet.
  const proposed = { source: { kind: "proposed" }, path: "C:/work/new/dir/a.ts" };
  assert.equal(editorTerminalCwd(proposed, "C:/work"), "C:/work");
  assert.equal(editorTerminalCwd(undefined, null), null);
});

// --- Terminal -> Explorer ---------------------------------------------------------------------

test("reveal: only a local folder the shell reported, inside the workspace", () => {
  assert.deepEqual(revealableFolder(reported("file://BOX/c/work/src"), WORK), {
    ok: true,
    path: "C:/work/src",
  });
  const remote = revealableFolder(reported("file://far/home/ci", false), WORK);
  assert.equal(remote.ok, false);
  assert.match((remote as { reason: string }).reason, /another machine \(far\)/);
  const unmapped = revealableFolder(reported("file:///tmp"), WORK);
  assert.match((unmapped as { reason: string }).reason, /no Windows path/);
  const outside = revealableFolder(reported("file:///d/elsewhere"), WORK);
  assert.match((outside as { reason: string }).reason, /outside the workspace/);
  // Never reported (or unreadable): not where it started -- unknown.
  const unknown = revealableFolder(initialShellState(BASH), WORK);
  assert.match((unknown as { reason: string }).reason, /does not report its folder/);
  const invalid = reduceShell(initialShellState(BASH), {
    signal: "cwd",
    uri: "file:///bad%zz",
    local: true,
  });
  assert.equal(revealableFolder(invalid, WORK).ok, false);
  const active = reduceShell(initialShellState(BASH), { signal: "prompt" });
  assert.match(
    (revealableFolder(active, WORK) as { reason: string }).reason,
    /has not reported its folder yet/,
  );
});

// --- Terminal output -> editor ----------------------------------------------------------------

const texts = (line: string) => findPathLinks(line).map((link) => link.text);

test("links: absolute and separated relative file paths, with an optional line and column", () => {
  const [one] = findPathLinks("error in src/main.ts:12:5 here");
  assert.deepEqual(one, {
    start: 9,
    end: 25,
    text: "src/main.ts:12:5",
    path: "src/main.ts",
    line: 12,
    column: 5,
  });
  assert.deepEqual(texts("./src/main.ts and ../lib/a.rs:3"), ["./src/main.ts", "../lib/a.rs:3"]);
  const [drive] = findPathLinks("at C:\\project\\src\\main.ts:7.");
  assert.equal(drive.path, "C:\\project\\src\\main.ts");
  assert.equal(drive.line, 7);
  assert.deepEqual(texts("'/home/me/a.py' (x)"), ["/home/me/a.py"]);
});

test("links: ambiguous or unsafe text is left alone", () => {
  assert.deepEqual(texts("main.ts and a.b and 1.5 and v2.0.1"), []); // no separator: anything
  assert.deepEqual(texts("src/components and ./bin"), []); // no file named
  assert.deepEqual(texts("see https://example.com/a/b.ts"), []); // a URL: the web-link addon's
  assert.deepEqual(texts("\\\\server\\share\\a.ts //server/share/a.ts"), []); // UNC: remote
  assert.deepEqual(texts("src/a.ts:x"), []); // not `:line[:column]`
  // Another compiler's position form is not read: the path alone, with no line.
  const [other] = findPathLinks("src/b.ts(3,4)");
  assert.deepEqual([other.text, other.line], ["src/b.ts", undefined]);
  assert.deepEqual(texts("100/200.5"), []); // numbers, not a file
});

test("links resolve against the terminal's folder, inside the workspace only", () => {
  const link = (text: string) => findPathLinks(text)[0];
  const options = { base: "C:/work/app", folders: WORK };
  assert.deepEqual(resolvePathLink(link("src/main.ts:4:2"), options), {
    path: "C:/work/app/src/main.ts",
    line: 4,
    column: 2,
  });
  assert.deepEqual(resolvePathLink(link("../lib/a.rs"), options), { path: "C:/work/lib/a.rs" });
  assert.deepEqual(resolvePathLink(link("C:\\work\\x.ts"), options), { path: "C:/work/x.ts" });
  // Climbing out, or another drive: not this workspace's to open.
  assert.equal(resolvePathLink(link("../../etc/passwd.txt"), options), null);
  assert.equal(resolvePathLink(link("D:\\secret\\a.txt"), options), null);
  // No folder to be relative to: not offered.
  assert.equal(resolvePathLink(link("src/main.ts"), { base: null, folders: WORK }), null);
  // Git Bash prints MSYS paths.
  assert.deepEqual(resolvePathLink(link("/c/work/a.ts"), { ...options, msys: true }), {
    path: "C:/work/a.ts",
  });
  assert.equal(resolvePathLink(link("/tmp/a.ts"), { ...options, msys: true }), null);
  // Line 0 is no line.
  assert.equal(resolvePathLink(link("src/a.ts:0"), options), null);
});

// --- Terminal -> Git --------------------------------------------------------------------------

test("Git is asked to refresh once per finished command, never per output", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const id = service.open({
    title: "Bash",
    profile: null,
    integration: { integration: "available", pathStyle: "posix" },
  });
  await settle();
  const generation = service.get(id)!.generation;
  let refreshes = 0;
  const stop = watchFinishedCommands(service, () => refreshes++);
  for (let i = 0; i < 50; i++) fake.output(id, generation, `line ${i}\n`);
  fake.shell(id, generation, { signal: "prompt" });
  fake.shell(id, generation, { signal: "executing" });
  assert.equal(refreshes, 0);
  fake.shell(id, generation, { signal: "finished", exitCode: 1 });
  assert.equal(refreshes, 1);
  // A D with nothing running finishes nothing.
  fake.shell(id, generation, { signal: "finished", exitCode: 0 });
  assert.equal(refreshes, 1);
  // After a restart, the next command still counts.
  service.restart(id);
  await settle();
  const next = service.get(id)!.generation;
  fake.shell(id, next, { signal: "executing" });
  fake.shell(id, next, { signal: "finished", exitCode: 0 });
  assert.equal(refreshes, 2);
  stop();
  fake.shell(id, next, { signal: "executing" });
  fake.shell(id, next, { signal: "finished", exitCode: 0 });
  assert.equal(refreshes, 2);
});

// --- Terminal reuse, focus and workspaces -----------------------------------------------------

const SHELLS = [
  { name: "Git Bash", path: "C:/Program Files/Git/bin/bash.exe", kind: "bash", isDefault: true },
];

async function uiFor(service: ReturnType<typeof createTerminalService>, workspace = A) {
  const ui = createTerminalUi(
    service,
    createProfileRegistry(async () => SHELLS).forWorkspace(workspace),
  );
  ui.loadProfiles();
  await settle();
  return ui;
}

test("an IDE action reuses a terminal only when its shell reported being in that folder", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const ui = await uiFor(service);
  // Nothing there: a new terminal, started in the folder.
  const first = ui.openIn("C:/work/src");
  await settle();
  assert.equal(service.get(first)!.cwd, "C:/work/src");
  // It has not said where it is: never assumed, so asking again starts another.
  const second = ui.openIn("C:/work/src");
  await settle();
  assert.notEqual(second, first);
  // Once a shell reports the folder, it is the one shown again.
  fake.shell(second, service.get(second)!.generation, {
    signal: "cwd",
    uri: "file:///c/work/src",
    local: true,
  });
  assert.equal(ui.openIn("C:\\work\\src"), second);
  assert.equal(ui.focusedId(), second);
  // Busy with a command: not interrupted, another starts.
  fake.shell(second, service.get(second)!.generation, { signal: "executing" });
  const third = ui.openIn("C:/work/src");
  assert.notEqual(third, second);
  assert.equal(service.list().length, 3);
});

test("keyboard focus is the TerminalUi's, separate from the pane in front", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const ui = await uiFor(service);
  const one = ui.newTerminal();
  await settle();
  assert.equal(ui.focusedId(), one);
  assert.equal(ui.getSnapshot().keyboard, null); // shown, not typed into
  ui.setKeyboard(one, true);
  assert.equal(ui.getSnapshot().keyboard, one);
  const two = ui.newTerminal();
  await settle();
  // Another terminal's blur does not take the keyboard from the one that has it.
  ui.setKeyboard(two, false);
  assert.equal(ui.getSnapshot().keyboard, one);
  ui.setKeyboard(one, false);
  assert.equal(ui.getSnapshot().keyboard, null);
  ui.setKeyboard(two, true);
  // A terminal that goes away no longer has the keyboard.
  ui.close(two);
  await settle();
  assert.equal(ui.getSnapshot().keyboard, null);
  const before = ui.getSnapshot().focusRequest;
  ui.requestFocus();
  assert.equal(ui.getSnapshot().focusRequest, before + 1);
});

test("Kill ends the process natively; Close ends it gently", async () => {
  const fake = new FakeNative();
  const service = createTerminalService(A, fake);
  const ui = await uiFor(service);
  const one = ui.newTerminal();
  const two = ui.newTerminal();
  await settle();
  ui.kill(one);
  ui.close(two);
  await settle();
  assert.equal(fake.count("kill"), 1);
  assert.equal(fake.count("close"), 1);
  assert.equal(service.list().length, 0);
});

test("one workspace's IDE actions never reach another's terminals", async () => {
  const fake = new FakeNative();
  const services = createTerminalServices(fake);
  const a = await uiFor(services.forWorkspace(A), A);
  const b = await uiFor(services.forWorkspace(B), B);
  const inA = a.openIn("C:/a");
  await settle();
  fake.shell(inA, services.forWorkspace(A).get(inA)!.generation, {
    signal: "cwd",
    uri: "file:///c/shared",
    local: true,
  });
  // B asks for the same folder: A's terminal there is not B's to reuse.
  const inB = b.openIn("C:/shared");
  assert.notEqual(inB, inA);
  assert.equal(services.forWorkspace(B).get(inA), undefined);
  assert.throws(() => b.restart(inA), /another workspace/);
  // Disposing A ends A's terminals only.
  await services.dispose(A);
  assert.equal(fake.count("kill"), 1);
  assert.equal(services.forWorkspace(B).list().length, 1);
});

// --- TERM-5.3: a reported folder is a hint ------------------------------------------------------

test("TERM-5.3 reveal: a reported folder that has gone is not offered, and says so", async () => {
  const shell = reported("file://BOX/c/work/src");
  const gone = async () => false;
  const there = async () => true;

  // It passed every shape check -- local, mapped, inside the workspace -- and is still not
  // somewhere a reveal can go. Before this, the Explorer failed with "could not be shown",
  // which describes the Explorer's trouble rather than the folder's.
  const missing = await revealableFolderOnDisk(shell, WORK, gone);
  assert.equal(missing.ok, false);
  assert.match((missing as { reason: string }).reason, /C:\/work\/src is where the terminal/);
  assert.match((missing as { reason: string }).reason, /gone/);

  // One that is still there is offered, unchanged.
  assert.deepEqual(await revealableFolderOnDisk(shell, WORK, there), {
    ok: true,
    path: "C:/work/src",
  });
});

test("TERM-5.3 reveal: the shape checks still come first, without touching the disk", async () => {
  // A remote or out-of-workspace folder is refused for what it is, not for being missing --
  // and no probe runs, because there is no local path to ask the disk about.
  let probes = 0;
  const count = async () => {
    probes += 1;
    return true;
  };
  const remote = await revealableFolderOnDisk(reported("file://far/home/ci", false), WORK, count);
  assert.match((remote as { reason: string }).reason, /another machine \(far\)/);
  const outside = await revealableFolderOnDisk(reported("file:///d/elsewhere"), WORK, count);
  assert.match((outside as { reason: string }).reason, /outside the workspace/);
  assert.equal(probes, 0, "a folder refused on its shape is not also asked about on disk");
});

test("TERM-5.3 reveal: a probe that fails is reported as that, not as a missing folder", async () => {
  // A transient error is not evidence the folder is gone, and saying it is would be a wrong
  // statement about the disk.
  const broke = await revealableFolderOnDisk(reported("file://BOX/c/work/src"), WORK, async () => {
    throw new Error("the drive did not answer");
  });
  assert.equal(broke.ok, false);
  const reason = (broke as { reason: string }).reason;
  assert.match(reason, /could not be checked/);
  assert.match(reason, /the drive did not answer/);
  assert.doesNotMatch(reason, /gone/, "an unanswered probe must not be reported as a gone folder");
});

// --- TERM-8.2: path links across wrapped rows, at real cell columns -----------------------------

/** A row of plain text, one cell per character. */
const row = (text: string, isWrapped = false): TerminalRow => ({
  text,
  widths: [...text].map(() => 1),
  isWrapped,
});

/** A row where every character in `wide` takes two cells and every one in `zero` takes none. */
const mixedRow = (text: string, wide: string, zero = "", isWrapped = false): TerminalRow => ({
  text,
  widths: [...text].map((char) => (zero.includes(char) ? 0 : wide.includes(char) ? 2 : 1)),
  isWrapped,
});

/** Every cell range a match in the joined text maps to. */
const rangesFor = (rows: readonly TerminalRow[], needle: string): ReturnType<typeof cellRanges> => {
  const line = logicalLine(rows);
  assert.ok(line, "the first row starts a logical line");
  const start = line.text.indexOf(needle);
  assert.notEqual(start, -1, `${needle} is in the joined text`);
  return cellRanges(line.spans, start, start + needle.length);
};

test("TERM-8.2 a path wrapped across two rows is one link spanning both", () => {
  // 80 columns, and a path longer than that. Reading one row at a time split it in two, and the
  // tail -- `components/App.tsx` out of `C:/work/src/very/long/.../components/App.tsx` -- passed
  // the shape test on its own, so a click opened a file that does not exist.
  const path = `C:/work/src/${"deeply/".repeat(10)}components/App.tsx`;
  assert.ok(path.length > 80, "the path is longer than the row");
  const head = `see ${path}`.slice(0, 80);
  const tail = `see ${path}`.slice(80);
  const rows = [row(head), row(tail, true)];

  const line = logicalLine(rows);
  assert.ok(line);
  assert.equal(line.text, `see ${path}`, "the rows are joined into the line that was printed");

  // One link, found in the joined text, not two fragments.
  const links = findPathLinks(line.text);
  assert.equal(links.length, 1);
  assert.equal(links[0]!.path, path);

  // Its range crosses both rows: the first from where the path starts to the row's end, the
  // second from column 1 to where the path ends.
  const ranges = cellRanges(line.spans, links[0]!.start, links[0]!.end);
  assert.deepEqual(ranges, [
    { row: 0, startColumn: 5, endColumn: 80 },
    { row: 1, startColumn: 1, endColumn: tail.length },
  ]);
});

test("TERM-8.2 wide characters shift cell columns away from string offsets", () => {
  // A CJK character occupies two cells. Using the string offset as a column put the underline
  // and the click target one cell to the left for every wide character before the path -- most
  // of a line, in a locale that prints them.
  const text = "エラー src/main.ts";
  const rows = [mixedRow(text, "エラー")];
  const offset = text.indexOf("src/main.ts");
  assert.equal(offset, 4, "four characters before the path");

  assert.deepEqual(rangesFor(rows, "src/main.ts"), [
    // Three wide characters (6 cells) and a space: the path begins at cell 8, not cell 5.
    { row: 0, startColumn: 8, endColumn: 18 },
  ]);

  // A combining mark takes no cells of its own, so it must not advance the column either.
  const combining = "e\u0301 src/main.ts";
  assert.deepEqual(rangesFor([mixedRow(combining, "", "\u0301")], "src/main.ts"), [
    { row: 0, startColumn: 3, endColumn: 13 },
  ]);
});

test("TERM-8.2 only the wrapped rows join, and a match inside the last row maps to it", () => {
  // Three rows where only the middle one continues the first: the third is a line of its own and
  // must not be joined, or a path in it would be attributed to the wrong row.
  const rows = [row("first "), row("part src/a.ts", true), row("second src/b.ts")];
  const line = logicalLine(rows);
  assert.ok(line);
  assert.equal(line.text, "first part src/a.ts", "the third row is not part of this line");

  assert.deepEqual(rangesFor(rows, "src/a.ts"), [{ row: 1, startColumn: 6, endColumn: 13 }]);
  // `src/b.ts` is not in this logical line at all.
  assert.equal(line.text.includes("src/b.ts"), false);

  // A row that is itself a continuation starts no line: the provider is asked about every row
  // the pointer touches, and only the first should answer with the line's links.
  assert.equal(logicalLine([row("part src/a.ts", true), row("second")]), null);
  assert.equal(logicalLine([]), null);

  // A match entirely inside the last joined row maps to that row alone.
  const three = [row("a"), row("b", true), row("src/c.ts", true)];
  assert.deepEqual(rangesFor(three, "src/c.ts"), [{ row: 2, startColumn: 1, endColumn: 8 }]);
});

test("TERM-8.2 a match ending exactly at a row's edge does not reach into the next", () => {
  // Half-open against half-open. Off by one here would underline the first cell of the next row,
  // which is a different character entirely.
  const rows = [row("see src/a.ts"), row("more text", true)];
  assert.deepEqual(rangesFor(rows, "src/a.ts"), [{ row: 0, startColumn: 5, endColumn: 12 }]);

  // And a match starting exactly at a row's edge belongs to that row, not the one before.
  const split = [row("see "), row("src/a.ts", true)];
  assert.deepEqual(rangesFor(split, "src/a.ts"), [{ row: 1, startColumn: 1, endColumn: 8 }]);
});
