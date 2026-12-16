import assert from "node:assert/strict";
import test from "node:test";
import { fileUri, resourceId } from "./resource.ts";
import type { Session, WorkspaceSession } from "./session.ts";
import { workspaceIdOf, type WorkspaceId } from "./workspaceManager.ts";
import {
  canMoveSession,
  createSessionCoordinator,
  fileViewOf,
  savedFor,
  SessionError,
  snapshotSession,
  viewStateOf,
  type SessionParts,
} from "./workspaceSession.ts";

const A = workspaceIdOf(["C:/work/a"]);
const B = workspaceIdOf(["C:/work/b"]);
const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

/** What the window holds, as plain values a test changes between snapshots. */
function window() {
  const now = {
    tabs: [] as { key: string; path: string; name: string; disk: boolean; untitled: boolean }[],
    active: null as string | null,
    expanded: [] as string[],
    views: new Map<string, unknown>(),
    layout: { sidebarView: "explorer", sidebarOpen: true, panelOpen: false },
    markdown: [] as { key: string; mode: string }[],
    editAnyway: [] as string[],
  };
  const parts = (): SessionParts => ({
    tabs: now.tabs,
    active: now.active,
    explorer: { expanded: now.expanded, scroll: 0, selected: [], focused: null },
    viewState: (key) => now.views.get(key) ?? null,
    layout: now.layout,
    markdown: now.markdown,
    editAnyway: now.editAnyway,
  });
  return { now, parts };
}

/** A tab for a file on disk, as the window would offer it. */
const fileTab = (path: string, key = path) => ({
  key,
  path,
  name: path.slice(path.replace(/\\/g, "/").lastIndexOf("/") + 1),
  disk: true,
  untitled: false,
});
/** A tab for a document that was never saved anywhere. */
const untitledTab = (key: string, name: string) => ({
  key,
  path: key,
  name,
  disk: false,
  untitled: true,
});

function coordinator(delay = 5) {
  const ui = window();
  const written: WorkspaceSession[] = [];
  const records: WorkspaceSession[] = [];
  let failWrites = false;
  const sessions = createSessionCoordinator({
    write: async (state) => {
      if (failWrites) throw new Error("no config directory");
      written.push(state);
    },
    snapshot: (owner) => snapshotSession(owner, ui.parts()),
    written: (state) => records.push(state),
    delay,
  });
  return { sessions, ui, written, records, failWrites: () => (failWrites = true) };
}

const engineState = (line: number, column: number, top = line) => ({
  cursorState: [
    {
      inSelectionMode: false,
      selectionStart: { lineNumber: line, column },
      position: { lineNumber: line, column },
    },
  ],
  viewState: {
    scrollLeft: 0,
    firstPosition: { lineNumber: top, column: 1 },
    firstPositionDeltaTop: 3,
  },
  contributionsState: { "editor.contrib.folding": { collapsedRegions: [] } },
});

// --- Lifecycle ---------------------------------------------------------------------------------

test("a session moves created → restoring → active ⇄ saving → disposing → disposed, and no other way", () => {
  assert.ok(canMoveSession("created", "restoring"));
  assert.ok(canMoveSession("restoring", "active"));
  assert.ok(canMoveSession("active", "saving"));
  assert.ok(canMoveSession("saving", "active"));
  assert.ok(canMoveSession("restoring", "disposing"));
  assert.ok(canMoveSession("disposing", "disposed"));
  for (const [from, to] of [
    ["created", "active"],
    ["restoring", "saving"],
    ["disposed", "active"],
    ["disposing", "active"],
    ["active", "restoring"],
  ] as const)
    assert.equal(canMoveSession(from, to), false, `${from} -> ${to}`);
});

test("create, restore, active, save, dispose -- and a session is restored only once", async () => {
  const t = coordinator();
  const session = t.sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  assert.equal(session.state(), "created");
  const states: string[] = [];
  const done = await session.restore(async () => {
    states.push(session.state());
  });
  assert.equal(done, true);
  assert.deepEqual(states, ["restoring"]);
  assert.equal(session.state(), "active");
  await assert.rejects(
    session.restore(async () => {}),
    SessionError,
  );

  t.ui.now.tabs = [fileTab("C:/work/a/x.py")];
  session.markDirty();
  await wait(20);
  assert.equal(t.written.length, 1);
  assert.equal(session.state(), "active");

  await session.dispose();
  assert.equal(session.state(), "disposed");
  assert.equal(t.sessions.current(), null);
  // Ending the session asks for a last record of the window as it stood -- and here it stands
  // as it was already written, so there is nothing to write. The record that only ending the
  // session can catch is the one further down, where the cursor moved.
  assert.equal(t.written.length, 1);
  // Nothing of a disposed session is saved.
  session.markDirty();
  await session.flush();
  assert.equal(t.written.length, 1);
});

test("nothing is saved while a session restores: the half-built window never replaces the record", async () => {
  const t = coordinator();
  const session = t.sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  await session.restore(async () => {
    // The window passes through "no tabs" on its way to reopening them.
    session.markDirty();
    await wait(20);
  });
  assert.equal(t.written.length, 0);
  session.markDirty();
  await session.flush();
  assert.equal(t.written.length, 1);
});

test("a burst of changes is written once, with the last state; a later one is written too", async () => {
  const t = coordinator(10);
  const session = t.sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  await session.restore(async () => {});
  for (const name of ["x", "y", "z"]) {
    t.ui.now.tabs = [...t.ui.now.tabs, fileTab(`C:/work/a/${name}.py`, name)];
    session.markDirty();
  }
  assert.equal(t.written.length, 0, "nothing while the changes are still arriving");
  await wait(40);
  assert.equal(t.written.length, 1);
  assert.equal(t.written[0].files.length, 3);
  // A change after the burst is written too. It has to be a change: a record the same as the
  // one already written is not written again.
  t.ui.now.tabs = [...t.ui.now.tabs, fileTab("C:/work/a/w.py", "w")];
  session.markDirty();
  await wait(40);
  assert.equal(t.written.length, 2);
  assert.equal(t.written[1].files.length, 4);
});

test("flushing writes what is pending at once, nothing when nothing is; a failed save rejects nowhere", async () => {
  const t = coordinator(10_000);
  const session = t.sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  await session.restore(async () => {});
  await session.flush();
  assert.equal(t.written.length, 0);
  session.markDirty();
  await session.flush();
  assert.equal(t.written.length, 1);
  t.failWrites();
  session.markDirty();
  await session.flush();
  assert.equal(session.state(), "active");
});

// --- Workspace isolation and stale restores -----------------------------------------------------

test("switching A → B saves A as it was and ends it; A's late restore result is not applied to B", async () => {
  const t = coordinator();
  const a = t.sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  await a.restore(async () => {});
  t.ui.now.tabs = [fileTab("C:/work/a/x.py")];
  t.ui.now.active = "C:/work/a/x.py";
  a.markDirty();

  const b = t.sessions.begin({ folder: "C:/work/b", workspaceId: B, saved: null });
  // A was snapshotted as the switch began -- before the window was cleared for B.
  assert.equal(t.records.at(-1)?.folder, "C:/work/a");
  assert.deepEqual(t.records.at(-1)?.files, ["C:/work/a/x.py"]);
  assert.equal(a.isCurrent(), false);
  assert.equal(b.isCurrent(), true);
  assert.equal(t.sessions.current(), b);
  await wait(10);
  assert.equal(a.state(), "disposed");
  assert.equal(t.written.filter((one) => one.folder === "C:/work/a").length, 1);
});

test("a restore overtaken by another workspace applies nothing and never becomes active", async () => {
  const t = coordinator();
  const a = t.sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  let applied = false;
  let release!: () => void;
  const slow = a.restore(async (live) => {
    await new Promise<void>((resolve) => (release = resolve));
    // The delayed answer arrives after B was opened.
    if (live()) applied = true;
  });
  const b = t.sessions.begin({ folder: "C:/work/b", workspaceId: B, saved: null });
  release();
  assert.equal(await slow, false);
  assert.equal(applied, false);
  assert.equal(a.state(), "disposed");
  assert.equal(b.state(), "created");
  // A never finished restoring, so its half-built state was not written either.
  await wait(10);
  assert.equal(t.written.length, 0);
});

test("a session disposed during its restore applies nothing", async () => {
  const t = coordinator();
  const a = t.sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  let release!: () => void;
  let applied = false;
  const restoring = a.restore(async (live) => {
    await new Promise<void>((resolve) => (release = resolve));
    if (live()) applied = true;
  });
  await a.dispose();
  release();
  assert.equal(await restoring, false);
  assert.equal(applied, false);
  assert.equal(a.state(), "disposed");
});

test("two quick switches: the first switch finishing cannot unlock saving while the second restores", async () => {
  // The race the old shared `restoring` flag had: B's restore ending cleared it while C was
  // still restoring, and a save in between wrote C with no tabs over C's real ones.
  const t = coordinator();
  const b = t.sessions.begin({ folder: "C:/work/b", workspaceId: B, saved: null });
  let releaseB!: () => void;
  const restoringB = b.restore(() => new Promise<void>((resolve) => (releaseB = resolve)));
  const C = workspaceIdOf(["C:/work/c"]);
  const c = t.sessions.begin({ folder: "C:/work/c", workspaceId: C, saved: null });
  let releaseC!: () => void;
  const restoringC = c.restore(() => new Promise<void>((resolve) => (releaseC = resolve)));
  releaseB();
  await restoringB;
  // C is still restoring: the window holds nothing of C yet, and nothing may be saved.
  c.markDirty();
  await wait(20);
  assert.equal(t.written.filter((one) => one.folder === "C:/work/c").length, 0);
  releaseC();
  assert.equal(await restoringC, true);
  assert.equal(c.state(), "active");
});

test("a saved record is restored only into its own workspace", () => {
  const session: Session = {
    folders: ["C:/work/a"],
    workspaces: [
      { folder: "C:/Work/A", workspaceId: A, files: [], active: null, expanded: [], scroll: 0 },
    ],
  };
  // However the folder is spelled.
  assert.ok(savedFor(session, "c:\\work\\a", A));
  // A record written for another workspace id (a hand-edited or moved file) is not this one's.
  assert.equal(savedFor(session, "C:/work/a", B), null);
  // Written before IDE-06: no id, matched by folder.
  const old: Session = {
    folders: ["C:/work/a"],
    workspaces: [{ folder: "C:/work/a", files: [], active: null, expanded: [], scroll: 0 }],
  };
  assert.ok(savedFor(old, "C:/work/a", A));
  const t = coordinator();
  const wrong = t.sessions.begin({
    folder: "C:/work/a",
    workspaceId: A,
    saved: { ...old.workspaces[0], workspaceId: B },
  });
  assert.equal(wrong.saved, null);
});

// --- Snapshots ---------------------------------------------------------------------------------

test("a snapshot holds serializable references only: files by resource, the active one, views, layout", () => {
  const ui = window();
  ui.now.tabs = [
    fileTab("C:/work/a/x.py"),
    // The same file spelled another way: one entry.
    fileTab("c:\\work\\A\\X.py"),
    // Untitled and proposed documents have nothing on disk: DocumentService's alone.
    untitledTab("untitled:1", "Untitled-1"),
    fileTab("C:/work/a/y.py"),
  ];
  ui.now.active = "c:\\work\\A\\X.py";
  ui.now.views.set("C:/work/a/x.py", engineState(40, 7, 30));
  ui.now.views.set("untitled:1", engineState(2, 2));
  ui.now.layout = { sidebarView: "debug", sidebarOpen: false, panelOpen: true };
  const record = snapshotSession({ folder: "C:/work/a", workspaceId: A }, ui.parts());
  assert.deepEqual(record.files, ["C:/work/a/x.py", "C:/work/a/y.py"]);
  assert.equal(record.active, "C:/work/a/x.py", "the active tab, by resource identity");
  assert.equal(record.workspaceId, A);
  assert.deepEqual(record.views, [
    { file: "C:/work/a/x.py", line: 40, column: 7, topLine: 30, topDelta: 3, scrollLeft: 0 },
  ]);
  assert.deepEqual(record.layout, { sidebarView: "debug", sidebarOpen: false, panelOpen: true });
  // Plain data that survives JSON unchanged; nothing of a terminal, task, debug session,
  // document content or the engine's own object (its contributions) is in it.
  assert.deepEqual(JSON.parse(JSON.stringify(record)), record);
  const text = JSON.stringify(record);
  for (const forbidden of [
    "contributionsState",
    "cursorState",
    "pid",
    "terminal",
    "task",
    'debug":',
    "content",
  ])
    assert.ok(!text.includes(forbidden), forbidden);
  assert.ok(resourceId(fileUri(record.files[0])));
  // An untitled tab is remembered as a key and a name, never as text (ED-1.2).
  assert.deepEqual(record.untitled, [{ key: "untitled:1", name: "Untitled-1" }]);
});

test("ED-1.2 a snapshot keeps untitled tabs in order beside the files, by key and name only", () => {
  const ui = window();
  ui.now.tabs = [
    untitledTab("untitled:2", "Untitled-2"),
    fileTab("C:/work/a/x.py"),
    untitledTab("untitled:1", "notes.md"),
    // A proposal is a suggestion about a file, not a document of the user's: not kept at all.
    {
      key: "proposed:1",
      path: "proposed:1",
      name: "x.py (proposed)",
      disk: false,
      untitled: false,
    },
  ];
  const record = snapshotSession({ folder: "C:/work/a", workspaceId: A }, ui.parts());
  assert.deepEqual(record.files, ["C:/work/a/x.py"]);
  assert.deepEqual(record.untitled, [
    { key: "untitled:2", name: "Untitled-2" },
    { key: "untitled:1", name: "notes.md" },
  ]);
  assert.ok(!JSON.stringify(record).includes("proposed"));
});

test("ED-1.2 an untitled tab can be the one in front, and says so by its key", () => {
  const ui = window();
  ui.now.tabs = [fileTab("C:/work/a/x.py"), untitledTab("untitled:3", "Untitled-3")];
  ui.now.active = "untitled:3";
  const record = snapshotSession({ folder: "C:/work/a", workspaceId: A }, ui.parts());
  assert.equal(record.active, "untitled:3");

  // And an active tab that was not kept is nobody: a proposal in front leaves no active tab.
  ui.now.tabs = [
    fileTab("C:/work/a/x.py"),
    { key: "proposed:1", path: "proposed:1", name: "p", disk: false, untitled: false },
  ];
  ui.now.active = "proposed:1";
  assert.equal(snapshotSession({ folder: "C:/work/a", workspaceId: A }, ui.parts()).active, null);
});

test("ED-1.2 Markdown modes and Edit Anyway are kept for the tabs that came back, and no others", () => {
  const ui = window();
  ui.now.tabs = [fileTab("C:/work/a/r.md"), untitledTab("untitled:1", "Untitled-1")];
  ui.now.markdown = [
    { key: "C:/work/a/r.md", mode: "preview" },
    { key: "untitled:1", mode: "split" },
    // A tab that has since been closed: there is nothing to set it on.
    { key: "C:/work/a/gone.md", mode: "preview" },
  ];
  ui.now.editAnyway = [
    "C:/work/a/r.md",
    "C:/work/a/r.md",
    "C:/work/a/gone.md",
    // Read-only is a property of a file: an untitled document was never one.
    "untitled:1",
  ];
  const record = snapshotSession({ folder: "C:/work/a", workspaceId: A }, ui.parts());
  assert.deepEqual(record.markdown, [
    { file: "C:/work/a/r.md", mode: "preview" },
    { file: "untitled:1", mode: "split" },
  ]);
  assert.deepEqual(record.editAnyway, ["C:/work/a/r.md"]);
});

test("a view round-trips to the engine's shape; a selection keeps its anchor; junk is no view", () => {
  const selecting = {
    cursorState: [
      {
        inSelectionMode: true,
        selectionStart: { lineNumber: 3, column: 1 },
        position: { lineNumber: 5, column: 9 },
      },
    ],
    viewState: {
      scrollLeft: 12,
      firstPosition: { lineNumber: 2, column: 1 },
      firstPositionDeltaTop: -4,
    },
  };
  const view = fileViewOf("C:/work/a/x.py", selecting)!;
  assert.deepEqual(view, {
    file: "C:/work/a/x.py",
    line: 5,
    column: 9,
    topLine: 2,
    topDelta: -4,
    scrollLeft: 12,
    anchorLine: 3,
    anchorColumn: 1,
  });
  assert.deepEqual(fileViewOf("C:/work/a/x.py", viewStateOf(view)), view);
  for (const junk of [
    null,
    undefined,
    3,
    {},
    { cursorState: [{ position: { lineNumber: 0, column: 1 } }] },
  ])
    assert.equal(fileViewOf("f", junk), null);
});

test("large working sets are bounded: 50 files, and 20 untitled tabs on a cap of their own", () => {
  const ui = window();
  ui.now.tabs = [
    ...Array.from({ length: 80 }, (_, i) => fileTab(`C:/work/a/f${i}.py`, `k${i}`)),
    // Behind the 80 files, where a single shared cap would have lost every one of them.
    ...Array.from({ length: 30 }, (_, i) => untitledTab(`untitled:${i}`, `Untitled-${i}`)),
  ];
  const record = snapshotSession(
    { folder: "C:/work/a", workspaceId: A as WorkspaceId },
    ui.parts(),
  );
  assert.equal(record.files.length, 50);
  assert.equal(record.untitled?.length, 20);
  assert.equal(record.untitled?.[0]?.key, "untitled:0", "the first scratch tabs, in order");
});

test("ED-10 a change made while a save is on its way is saved when that save ends", async () => {
  const ui = window();
  const written: WorkspaceSession[] = [];
  let release: (() => void) | null = null;
  const sessions = createSessionCoordinator({
    // The first write is held open; later ones finish at once.
    write: (state) =>
      new Promise<void>((resolve) => {
        const done = () => {
          written.push(state);
          resolve();
        };
        if (written.length === 0 && !release) release = done;
        else done();
      }),
    snapshot: (owner) => snapshotSession(owner, ui.parts()),
    delay: 5,
  });
  const a = sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  await a.restore(async () => {});

  a.markDirty();
  await wait(15);
  assert.equal(a.state(), "saving");

  // Changed during the save: the timer for it fires while the save is still out.
  ui.now.layout = { sidebarView: "search", sidebarOpen: true, panelOpen: true };
  a.markDirty();
  await wait(20);
  assert.equal(written.length, 0);

  release!();
  await wait(30);
  // Before, this change stayed unwritten until something else changed.
  assert.equal(written.length, 2);
  assert.equal(written[1].layout?.sidebarView, "search");
  assert.equal(a.state(), "active");
});

test("ED-10 the workspace being left is saved as it stands, though only the cursor had moved", async () => {
  const t = coordinator();
  const session = t.sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  await session.restore(async () => {});
  t.ui.now.tabs = [fileTab("C:/work/a/x.py", "x")];
  t.ui.now.views.set("x", engineState(42, 3));
  session.markDirty();
  await wait(20);
  assert.equal(t.written.length, 1);

  // Moving the cursor and scrolling mark nothing: where the editor is is read when the
  // snapshot is taken. Leaving the folder is the last chance to take it.
  t.ui.now.views.set("x", engineState(118, 5, 100));
  await session.dispose();
  assert.equal(t.written.length, 2, "leaving the workspace takes a last record of it");
  assert.deepEqual(
    t.written[1].views?.map((view) => [view.line, view.topLine]),
    [[118, 100]],
  );
});

test("ED-10 a flush with a save already on its way writes what was pending before it resolves", async () => {
  // The window closing flushes once and cannot wait for a debounce: a change made while the
  // previous save was out has to be written by the time the flush resolves.
  const ui = window();
  const written: WorkspaceSession[] = [];
  let release: (() => void) | null = null;
  const sessions = createSessionCoordinator({
    // The first write is held open; later ones finish at once.
    write: (state) =>
      new Promise<void>((resolve) => {
        const done = () => {
          written.push(state);
          resolve();
        };
        if (written.length === 0 && !release) release = done;
        else done();
      }),
    snapshot: (owner) => snapshotSession(owner, ui.parts()),
    delay: 10_000,
  });
  const a = sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  await a.restore(async () => {});

  a.markDirty();
  const saving = a.flush();
  await wait(0);
  assert.equal(a.state(), "saving");
  assert.equal(written.length, 0, "that save is still out");
  ui.now.layout = { sidebarView: "search", sidebarOpen: true, panelOpen: true };
  a.markDirty();

  const closing = a.flush();
  release!();
  await closing;
  assert.equal(written.length, 2);
  assert.equal(written[1].layout?.sidebarView, "search");
  await saving;
});

test("WS-6.2 a write that fails is reported, and does not fail what the user was doing", async () => {
  const ui = window();
  const said: unknown[] = [];
  let refuse = true;
  const sessions = createSessionCoordinator({
    write: () => (refuse ? Promise.reject(new Error("NotWritable")) : Promise.resolve()),
    onWriteFailed: (error) => said.push(error),
    snapshot: (owner) => snapshotSession(owner, ui.parts()),
    delay: 5,
  });
  const a = sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  await a.restore(async () => {});

  a.markDirty();
  // The failure reaches nobody as a rejection: `flush` is what the window waits on as it
  // closes, and a session file that cannot be written must not stop it closing.
  await a.flush();
  assert.equal(said.length, 1, "reported");
  assert.equal((said[0] as Error).message, "NotWritable");
  assert.equal(a.state(), "active", "and the session is usable again, not stuck saving");

  // The record was not written, so the next one is written whatever it says -- the same
  // snapshot would otherwise be skipped as already on disk and the folder would never be
  // recorded at all once the file became writable again.
  refuse = false;
  a.markDirty();
  await a.flush();
  assert.equal(said.length, 1, "nothing new to report");
  const after = ui.parts();
  assert.ok(after, "the window is still working");
});

test("ED-10 a flush resolves with nothing armed, however late the change arrives", async () => {
  // The race behind an intermittent `ui` failure (`typing does not rewrite the session` saw two
  // writes where it had drained to one), seen from the inside.
  //
  // `write`'s `finally` re-arms the debounce when something changed *during* the write -- which
  // is right, or the change would sit unsaved with nothing to write it. But a `flush` of a fixed
  // number of rounds can have its last round settle exactly that way, and then resolves with a
  // timer armed. On a window that is closing, that write never fires: the change is not late,
  // it is gone.
  const ui = window();
  const written: WorkspaceSession[] = [];
  let dirtyDuringWrite: (() => void) | null = null;
  const sessions = createSessionCoordinator({
    write: async (state) => {
      written.push(state);
      // Something changes while this write is on its way, every time, for as many writes as the
      // flush cares to make. A fixed round count cannot win against this; stopping when the
      // session is actually quiet can.
      dirtyDuringWrite?.();
    },
    snapshot: (owner) => snapshotSession(owner, ui.parts()),
    // Long, so a timer that is armed when the flush resolves has visibly not fired yet.
    delay: 10_000,
  });
  const a = sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  await a.restore(async () => {});

  let changes = 0;
  dirtyDuringWrite = () => {
    // A bounded number, so the session does become quiet: an unbounded one is the case the
    // round limit exists for, and is the test below.
    if (changes >= 3) return;
    changes += 1;
    ui.now.layout = {
      sidebarView: changes % 2 === 0 ? "search" : "explorer",
      sidebarOpen: true,
      panelOpen: true,
    };
    a.markDirty();
  };

  a.markDirty();
  await a.flush();

  // The flush has resolved. Nothing may be left waiting on a ten-second debounce, so waiting
  // that long must change nothing at all.
  const after = written.length;
  await wait(50);
  assert.equal(
    written.length,
    after,
    "a change was still armed when the flush resolved; on a closing window it would be lost",
  );
  // And the last thing written is the last thing that changed, not an earlier snapshot.
  assert.equal(
    written[written.length - 1].layout?.sidebarView,
    changes % 2 === 0 ? "search" : "explorer",
    "the final record is the final state",
  );
});

test("ED-10 a session dirtier than the flush's bound still ends it, and loses nothing", async () => {
  // The bound. `flush` runs on the path that closes a window, so a session marking itself dirty
  // faster than a write completes must not hold the window open indefinitely.
  //
  // What the bound costs is that the last change can be left to the debounce rather than written
  // by the flush -- which is correct and is why the re-arm in `write`'s `finally` exists. This
  // asserts both halves: the flush gives up, and the change is not dropped on the way.
  const ui = window();
  const written: WorkspaceSession[] = [];
  let changes = 0;
  const sessions = createSessionCoordinator({
    write: async (state) => {
      written.push(state);
      // Dirty again on every write, for more rounds than the flush will run -- then quiet, so
      // the session can finish and the test can say what the final record was.
      if (changes >= 8) return;
      changes += 1;
      ui.now.layout = { sidebarView: `view-${changes}`, sidebarOpen: true, panelOpen: true };
      a.markDirty();
    },
    snapshot: (owner) => snapshotSession(owner, ui.parts()),
    delay: 5,
  });
  const a = sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  await a.restore(async () => {});

  a.markDirty();
  // It resolves rather than spinning. A test that hung here would be the bug it guards against.
  await a.flush();
  const atTheBound = written.length;
  assert.ok(atTheBound > 1, "it did try more than once");
  assert.ok(
    atTheBound <= 8,
    `it stopped instead of chasing a session that keeps changing: ${atTheBound} writes`,
  );

  // The change still on the floor when the flush gave up is carried by the re-armed debounce,
  // not dropped. This is the part that makes giving up safe.
  await wait(80);
  assert.ok(written.length > atTheBound, "the re-armed write carried on after the flush returned");
  assert.equal(
    written[written.length - 1].layout?.sidebarView,
    `view-${changes}`,
    "and the record on disk ends up as the final state",
  );
});

test("ED-10 a change made while a save was out is written by dispose, not lost with the window", async () => {
  // The disposal path's own version of the race. Nothing re-arms the debounce for a session that
  // is disposing, so a change still pending when the window closes has nothing to carry it: if
  // the disposal's write does not pick it up, it is gone rather than late.
  //
  // Note what this does *not* test. `markDirty` refuses once disposal has begun, so a change made
  // during the disposal write itself is deliberately ignored -- a window that is going away is not
  // meant to be producing session state. The change that matters is one marked while the session
  // was still saving, which is the ordinary close-while-busy case.
  const ui = window();
  const written: WorkspaceSession[] = [];
  let release: (() => void) | null = null;
  const sessions = createSessionCoordinator({
    write: (state) =>
      new Promise<void>((resolve) => {
        const done = () => {
          written.push(state);
          resolve();
        };
        if (written.length === 0 && !release) release = done;
        else done();
      }),
    snapshot: (owner) => snapshotSession(owner, ui.parts()),
    // Long enough that nothing here can be explained by a debounce firing.
    delay: 10_000,
  });
  const a = sessions.begin({ folder: "C:/work/a", workspaceId: A, saved: null });
  await a.restore(async () => {});

  a.markDirty();
  const saving = a.flush();
  await wait(0);
  assert.equal(written.length, 0, "the first save is still out");

  // The change that must not be lost, made while that save is on its way.
  ui.now.layout = { sidebarView: "search", sidebarOpen: true, panelOpen: true };
  a.markDirty();

  const closing = a.dispose();
  release!();
  await closing;
  await saving;

  assert.equal(
    written[written.length - 1].layout?.sidebarView,
    "search",
    "the pending change went to disk as the session ended",
  );
  // And once disposed, nothing further arrives: there is no timer left to fire.
  const final = written.length;
  await wait(50);
  assert.equal(written.length, final, "a disposed session writes nothing more");
});
