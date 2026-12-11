import assert from "node:assert/strict";
import test from "node:test";
import { asSession, EMPTY_SESSION, lastFolder, workspaceIn } from "./session.ts";
import { asSharedStoreChange, refreshWhenWritten } from "./native.ts";
import type { SharedStore } from "./native.ts";

test("a session file that is missing or empty reads as a first run", () => {
  assert.deepEqual(asSession(null), EMPTY_SESSION);
  assert.deepEqual(asSession(undefined), EMPTY_SESSION);
  assert.deepEqual(asSession({}), EMPTY_SESSION);
});

test("entries that are not the expected shape drop out rather than reaching the UI", () => {
  // The file lives in the user's config directory and is meant to be editable by hand.
  const session = asSession({
    folders: ["/work", 7, null, "/other"],
    workspaces: [
      { folder: "/work", files: ["/work/a.ts", 3], expanded: "everything", scroll: "far" },
      { files: ["/orphan.ts"] },
      null,
    ],
  });
  assert.deepEqual(session.folders, ["/work", "/other"]);
  assert.equal(session.workspaces.length, 1, "the entry with no folder is not a workspace");
  assert.deepEqual(session.workspaces[0].files, ["/work/a.ts"]);
  assert.deepEqual(session.workspaces[0].expanded, []);
  assert.equal(session.workspaces[0].scroll, 0);
});

test("an active tab that is not open is not restored", () => {
  const session = asSession({
    workspaces: [{ folder: "/work", files: ["/work/a.ts"], active: "/work/closed.ts" }],
  });
  assert.equal(session.workspaces[0].active, null);
});

test("the folder to reopen is the most recent one, and nothing on a first run", () => {
  assert.equal(lastFolder(asSession({ folders: ["/work", "/older"] })), "/work");
  assert.equal(lastFolder(EMPTY_SESSION), null);
});

test("a folder's state is found however the path is spelled", () => {
  // The dialog hands back backslashes; a path typed into the recent list may not.
  const session = asSession({
    workspaces: [{ folder: "C:\\Work\\Project", files: ["C:\\Work\\Project\\a.ts"] }],
  });
  assert.ok(workspaceIn(session, "c:/work/project"));
  assert.equal(workspaceIn(session, "c:/work/other"), undefined);
});

test("views and the layout are read back, and damaged entries of them drop out", () => {
  const session = asSession({
    folders: ["/work"],
    workspaces: [
      {
        folder: "/work",
        workspaceId: "file:///work",
        files: ["/work/a.ts", "/work/b.ts"],
        active: "/work/a.ts",
        views: [
          { file: "/work/a.ts", line: 4, column: 2, topLine: 1, topDelta: 0, scrollLeft: 0 },
          // Not open, not a position, not even an object: each drops out alone.
          { file: "/work/closed.ts", line: 1, column: 1 },
          { file: "/work/b.ts", line: 0, column: 1 },
          "nonsense",
        ],
        layout: { sidebarView: "debug", sidebarOpen: true, panelOpen: true },
      },
      { folder: "/other", files: [], layout: { sidebarView: "<script>", sidebarOpen: false } },
      {
        folder: "/ext",
        files: [],
        layout: { sidebarView: "ext:acme.probe-view", panelOpen: true },
      },
      { folder: "/none", files: [], layout: "nonsense" },
    ],
  });
  const [work, other, ext, none] = session.workspaces;
  assert.equal(work.workspaceId, "file:///work");
  assert.deepEqual(
    work.views?.map((view) => [view.file, view.line, view.column]),
    [["/work/a.ts", 4, 2]],
  );
  assert.deepEqual(work.layout, { sidebarView: "debug", sidebarOpen: true, panelOpen: true });
  // ED-10: a view that cannot be one falls back alone; the rest of the layout is kept.
  assert.deepEqual(other.layout, { sidebarView: "explorer", sidebarOpen: false, panelOpen: false });
  // An extension's own view is a view.
  assert.deepEqual(ext.layout, {
    sidebarView: "ext:acme.probe-view",
    sidebarOpen: true,
    panelOpen: true,
  });
  assert.equal(none.layout, null);
  assert.equal(other.workspaceId, undefined);
});

test("ED-1.2 untitled tabs are read back, and a damaged entry loses that entry only", () => {
  const session = asSession({
    folders: ["/work"],
    workspaces: [
      {
        folder: "/work",
        files: ["/work/a.ts"],
        untitled: [
          { key: "untitled:1", name: "Untitled-1" },
          // No name, no key, a key that is not one, a name with a newline in it, not an
          // object at all, and the same key twice: each drops out on its own.
          { key: "untitled:2" },
          { name: "Untitled-3" },
          { key: "/work/b.ts", name: "b.ts" },
          { key: "untitled:4", name: "two\nlines" },
          "nonsense",
          { key: "untitled:5", name: "Untitled-5" },
          { key: "untitled:5", name: "a second one under the same key" },
        ],
      },
    ],
  });
  const [work] = session.workspaces;
  assert.deepEqual(work.untitled, [
    { key: "untitled:1", name: "Untitled-1" },
    { key: "untitled:5", name: "Untitled-5" },
  ]);
  assert.deepEqual(work.files, ["/work/a.ts"], "the file list is untouched by any of it");
});

test("ED-1.2 an untitled tab may be the one in front", () => {
  const open = asSession({
    workspaces: [
      {
        folder: "/work",
        files: ["/work/a.ts"],
        active: "untitled:1",
        untitled: [{ key: "untitled:1", name: "Untitled-1" }],
      },
    ],
  });
  assert.equal(open.workspaces[0].active, "untitled:1");
  // But only one that came back: an untitled tab that dropped out cannot be in front either.
  const gone = asSession({
    workspaces: [{ folder: "/work", files: ["/work/a.ts"], active: "untitled:9" }],
  });
  assert.equal(gone.workspaces[0].active, null);
});

test("ED-1.2 Markdown modes and Edit Anyway are read back for open tabs only", () => {
  const session = asSession({
    workspaces: [
      {
        folder: "/work",
        files: ["/work/r.md", "/work/a.ts"],
        untitled: [{ key: "untitled:1", name: "Untitled-1" }],
        markdown: [
          { file: "/work/r.md", mode: "preview" },
          { file: "untitled:1", mode: "split" },
          // Not open, not a mode, a mode long enough to be prose, not an object: each alone.
          { file: "/work/closed.md", mode: "preview" },
          { file: "/work/a.ts", mode: "PREVIEW!" },
          { file: "/work/a.ts", mode: "x".repeat(64) },
          null,
          // The first entry for a tab wins; a second says nothing new.
          { file: "/work/r.md", mode: "edit" },
        ],
        editAnyway: ["/work/a.ts", "/work/closed.ts", "untitled:1", 7, "/work/a.ts"],
      },
    ],
  });
  const [work] = session.workspaces;
  assert.deepEqual(work.markdown, [
    { file: "/work/r.md", mode: "preview" },
    { file: "untitled:1", mode: "split" },
  ]);
  // Only a file on disk can be read-only, so only a file can have been unlocked.
  assert.deepEqual(work.editAnyway, ["/work/a.ts"]);
});

test("ED-1.2 a session written before any of this is read as having none of it", () => {
  const session = asSession({
    workspaces: [{ folder: "/work", files: ["/work/a.ts"], active: "/work/a.ts" }],
  });
  const [work] = session.workspaces;
  assert.deepEqual(work.untitled, []);
  assert.deepEqual(work.markdown, []);
  assert.deepEqual(work.editAnyway, []);
  assert.equal(work.active, "/work/a.ts");
});

// --- WS-6.4: another window writing the session ------------------------------------------

test("a store change for the session re-reads it, and one for another store does not", async () => {
  // Standing in for the native side: `fire` is the event arriving. It starts as the failure,
  // so a helper that never subscribed is a thrown error rather than a quietly passing test.
  let fire: (store: SharedStore) => void = () => {
    throw new Error("nothing subscribed to the event");
  };
  let stopped = false;
  const subscribe = (handler: (store: SharedStore) => void) => {
    fire = handler;
    return () => {
      stopped = true;
    };
  };

  let reads = 0;
  const read = async () => {
    reads += 1;
    return { ...EMPTY_SESSION, folders: [`/work/${reads}`] };
  };
  const seen: string[][] = [];
  const stop = refreshWhenWritten(
    "session",
    read,
    (session) => seen.push(session.folders),
    subscribe,
  );
  fire("session");
  // The read is a promise, so the refresh lands on a later turn, as it does in the window.
  await Promise.resolve();
  await Promise.resolve();
  assert.deepEqual(seen, [["/work/1"]], "the recent list was read again");

  // Another store's change is not this one's business.
  fire("trust");
  fire("grants");
  await Promise.resolve();
  await Promise.resolve();
  assert.deepEqual(seen, [["/work/1"]], "and nothing else re-read it");
  assert.equal(reads, 1, "nor was the session read for them");

  stop();
  assert.ok(stopped, "and it unsubscribes");
});

test("a store name this renderer does not know is ignored", () => {
  // A newer native side may watch a store this renderer knows nothing about. The answer to
  // being told about one is to do nothing -- not to throw, and not to refresh at random.
  const kept: unknown[] = [];
  for (const payload of [
    { store: "session" },
    { store: "something-new" },
    { store: 7 },
    {},
    null,
    "session",
  ])
    kept.push(asSharedStoreChange(payload));
  assert.deepEqual(kept, ["session", null, null, null, null, null]);
});
