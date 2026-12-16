import { test, expect } from "@playwright/test";
import type { Page } from "@playwright/test";
import { openApp } from "./app-harness";
import { appAlert, expectText, fillEditor, menuCommand as menu, openMenu } from "./editor-harness";

/**
 * The Document Model as the window uses it: formats kept through a save, external changes
 * followed or held as conflicts, untitled documents saved as files. The native side is a
 * fake whose guarded write refuses exactly as `write_file_guarded` does.
 */

async function fixture(page: Page, files: Record<string, string>) {
  await page.addInitScript((initial) => {
    const disk: Record<string, string> = { ...initial };
    const callbacks: Record<number, (event: unknown) => void> = {};
    const listeners: Record<string, number[]> = {};
    let nextId = 1;
    let operation = 0;
    // As the native side decides what a file command may touch (ED-2): the workspace, plus
    // any file the user picked in a dialog. Nothing else, however it is named.
    const granted = new Set<string>();
    const reachable = (file: string) => {
      if (file.startsWith("/work/") || granted.has(file)) return;
      throw `Outside this folder: ${file}`;
    };
    Object.assign(window, {
      __disk: disk,
      __saveTarget: null as string | null,
      __emit: (event: string, payload: unknown) => {
        for (const id of listeners[event] ?? []) callbacks[id]?.({ event, id, payload });
      },
      isTauri: true,
      __TAURI_INTERNALS__: {
        metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
        transformCallback: (callback: (event: unknown) => void) => {
          const id = nextId++;
          callbacks[id] = callback;
          return id;
        },
        unregisterCallback: (id: number) => delete callbacks[id],
        invoke: async (command: string, args: Record<string, unknown> = {}) => {
          const path = args.path as string;
          if (command === "plugin:event|listen") {
            (listeners[args.event as string] ??= []).push(args.handler as number);
            return nextId++;
          }
          if (command === "get_default_workspace") return "/work";
          if (command === "list_workspace_files")
            return {
              path: "/work",
              name: "work",
              is_dir: true,
              children: Object.keys(disk).map((file) => ({
                path: file,
                name: file.split("/").pop(),
                is_dir: false,
              })),
            };
          if (command === "read_file_content") {
            reachable(path);
            if (!(path in disk)) throw "The system cannot find the file specified.";
            return disk[path];
          }
          if (command === "write_file_guarded") {
            reachable(path);
            // A save names the file it expects by a fingerprint of the bytes it read (WS-2.3);
            // only the applier of a workspace edit sends the whole previous text.
            const expected = args.expected as { text?: string; fingerprint?: string };
            const digest = await crypto.subtle.digest(
              "SHA-256",
              new TextEncoder().encode(disk[path] ?? ""),
            );
            const holds =
              expected.text !== undefined
                ? disk[path] === expected.text
                : path in disk &&
                  expected.fingerprint ===
                    [...new Uint8Array(digest)]
                      .map((b) => b.toString(16).padStart(2, "0"))
                      .join("");
            if (!holds)
              throw "File changed on disk. Reopen or review its current contents before saving.";
            disk[path] = args.content as string;
            return ++operation;
          }
          if (command === "create_file_with_content") {
            reachable(path);
            if (path in disk) throw `File already exists: ${path}`;
            disk[path] = args.content as string;
            return ++operation;
          }
          if (command === "save_workspace_session") {
            const w = window as unknown as { __sessionWrites: number; __sessionRecords: string[] };
            w.__sessionWrites = (w.__sessionWrites ?? 0) + 1;
            // The record too, not only the count: a count cannot say what a write was for, and
            // telling the writes of opening apart from a write typing caused needs that.
            (w.__sessionRecords ??= []).push(JSON.stringify(args.state));
            return null;
          }
          if (command === "save_file_dialog") {
            const target = (window as unknown as { __saveTarget: string | null }).__saveTarget;
            // The dialog is what grants a file outside the workspace.
            if (target) granted.add(target);
            return target;
          }
          return null;
        },
      },
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
    });
  }, files);
  await openApp(page);
  await expect(page.getByText("work", { exact: true }).first()).toBeVisible();
}

const disk = (page: Page, path: string) =>
  page.evaluate(
    (file) => (window as unknown as { __disk: Record<string, string> }).__disk[file],
    path,
  );
const setDisk = (page: Page, path: string, text: string) =>
  page.evaluate(
    ([file, content]) => {
      (window as unknown as { __disk: Record<string, string> }).__disk[file] = content;
    },
    [path, text] as const,
  );
const changed = (page: Page, path: string) =>
  page.evaluate(
    (file) =>
      (window as unknown as { __emit: (e: string, p: unknown) => void }).__emit(
        "resource-changes",
        { generation: 1, root: "/work", changes: [{ kind: "modified", path: file }], rescan: [] },
      ),
    path,
  );
const open = async (page: Page, name: string) => {
  await page.getByLabel(name, { exact: true }).click();
  return page.getByRole("textbox", { name, exact: true });
};

test("a file keeps its byte order mark and CRLF line endings through an edit and save", async ({
  page,
}) => {
  await fixture(page, { "/work/crlf.ts": "﻿one\r\ntwo\r\n" });
  await open(page, "crlf.ts");
  await expectText(page, "one\ntwo\n");
  const status = page.getByRole("contentinfo");
  await expect(status).toContainText("UTF-8 with BOM");
  await expect(status).toContainText("CRLF");
  await expect(status).toContainText("TypeScript");
  await fillEditor(page, "one\ntwo\nthree\n");
  await menu(page, "File", "Save");
  await expect.poll(() => disk(page, "/work/crlf.ts")).toBe("﻿one\r\ntwo\r\nthree\r\n");
});

test("an editor without unsaved changes follows the file when it changes on disk", async ({
  page,
}) => {
  await fixture(page, { "/work/a.ts": "before" });
  await open(page, "a.ts");
  await expectText(page, "before");
  await setDisk(page, "/work/a.ts", "after");
  await changed(page, "/work/a.ts");
  await expectText(page, "after");
  await expect(appAlert(page)).toHaveCount(0);
});

test("unsaved edits are never overwritten by a change on disk; keeping them is a choice", async ({
  page,
}) => {
  await fixture(page, { "/work/a.ts": "base" });
  await open(page, "a.ts");
  await fillEditor(page, "mine");
  await setDisk(page, "/work/a.ts", "theirs");
  await changed(page, "/work/a.ts");
  await expect(appAlert(page)).toContainText("changed on disk");
  await expectText(page, "mine");
  expect(await disk(page, "/work/a.ts")).toBe("theirs");
  await expect(page.getByTitle(/Changed on disk while it had unsaved changes/)).toBeVisible();

  // Saving is refused until the conflict is resolved.
  await page.getByRole("button", { name: "Dismiss" }).click();
  await menu(page, "File", "Save");
  await expect(appAlert(page)).toContainText("Revert it, or keep your version");
  expect(await disk(page, "/work/a.ts")).toBe("theirs");

  await page.getByRole("button", { name: "Dismiss" }).click();
  await menu(page, "File", "Keep My Version");
  await menu(page, "File", "Save");
  await expect.poll(() => disk(page, "/work/a.ts")).toBe("mine");
});

test("Revert File takes the disk's version, after asking", async ({ page }) => {
  await fixture(page, { "/work/a.ts": "base" });
  await open(page, "a.ts");
  await fillEditor(page, "mine");
  await setDisk(page, "/work/a.ts", "theirs");
  await changed(page, "/work/a.ts");
  await expect(appAlert(page)).toContainText("changed on disk");
  await menu(page, "File", "Revert File");
  // ED-4.3: the app's own dialog, not the platform's, so the question can say what is lost
  // and open on Cancel -- a reflexive Enter must not throw the only copy of the edit away.
  const dialog = page.getByRole("dialog", { name: "Revert File" });
  await expect(dialog).toContainText("cannot be got back");
  await expect(dialog.getByRole("button", { name: "Cancel" })).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(dialog).toHaveCount(0);
  await expectText(page, "mine");
  // Asked for deliberately, it takes the disk's version.
  await menu(page, "File", "Revert File");
  await dialog.getByRole("button", { name: "Revert File" }).click();
  await expectText(page, "theirs");
  await openMenu(page, "File");
  await expect(page.getByRole("menuitem", { name: "Save", exact: true })).toHaveAttribute(
    "aria-disabled",
    "true",
  );
});

test("an untitled file becomes a file on disk with Save As", async ({ page }) => {
  await fixture(page, { "/work/a.ts": "a" });
  await menu(page, "File", "New Text File");
  const untitled = page.getByRole("textbox", { name: "Untitled-1", exact: true });
  await expect(untitled).toBeFocused();
  await fillEditor(page, "# Notes\n");
  await page.evaluate(() => {
    (window as unknown as { __saveTarget: string }).__saveTarget = "/work/notes.md";
  });
  // Save on a document that has never been saved asks where it goes.
  await menu(page, "File", "Save");
  await expect(page.getByRole("textbox", { name: "notes.md", exact: true })).toBeAttached();
  await expectText(page, "# Notes\n");
  expect(await disk(page, "/work/notes.md")).toBe("# Notes\n");
  await expect(page.getByRole("tab", { name: /Untitled-1/ })).toHaveCount(0);
  await expect(page.getByRole("contentinfo")).toContainText("Markdown");
  // The undo history came with it: undoing the typing is an edit of the saved file.
  await menu(page, "Edit", "Undo");
  await expectText(page, "");
  await expect(page.getByTitle("Unsaved changes (Ctrl+S to save)")).toBeVisible();
  await menu(page, "Edit", "Redo");
  await expectText(page, "# Notes\n");
  await expect(page.getByTitle("Unsaved changes (Ctrl+S to save)")).toHaveCount(0);
});

test("ED-2 an untitled file is saved to a folder outside the workspace", async ({ page }) => {
  await fixture(page, { "/work/a.ts": "a" });
  await menu(page, "File", "New Text File");
  await fillEditor(page, "away\n");
  await page.evaluate(() => {
    (window as unknown as { __saveTarget: string }).__saveTarget = "/elsewhere/notes.txt";
  });
  // This used to fail with "Open a workspace first": the text could only be thrown away.
  await menu(page, "File", "Save");
  await expect(page.getByRole("textbox", { name: "notes.txt", exact: true })).toBeAttached();
  expect(await disk(page, "/elsewhere/notes.txt")).toBe("away\n");
  await expect(page.getByTitle("Unsaved changes (Ctrl+S to save)")).toHaveCount(0);
  // It is an ordinary file on disk now: saving again goes back to the same place, through the
  // guarded write, with no dialog.
  await fillEditor(page, "away again\n");
  await menu(page, "File", "Save");
  expect(await disk(page, "/elsewhere/notes.txt")).toBe("away again\n");
  await expect(page.getByTitle("Unsaved changes (Ctrl+S to save)")).toHaveCount(0);
});

test("typing does not rewrite the session", async ({ page }) => {
  await fixture(page, { "/work/a.ts": "a" });
  const editor = await open(page, "a.ts");
  const writes = () =>
    page.evaluate(() => (window as unknown as { __sessionWrites?: number }).__sessionWrites ?? 0);
  // Opening the file is a change to the session; let every write it leads to be written.
  await expect.poll(writes).toBeGreaterThan(0);
  // Opening a file is not done when its first session write lands. The editor reports its view
  // state -- cursor, scroll -- separately, and the write carrying that comes later; under load,
  // after anything this test would otherwise do. Measured, rather than reasoned about: the
  // second write differs from the first in exactly one thing, `views[0]` for a.ts appearing,
  // with the cursor still at line 1 column 1. It is the opening's own write, not typing's.
  //
  // So the barrier is that write itself. Waiting for it is also what stops this test passing
  // for the wrong reason: with only a quiet window to go on, it passed whenever that write had
  // simply not arrived yet, and typing was never given anything to disturb.
  const viewOnDisk = () =>
    page.evaluate(() =>
      ((window as unknown as { __sessionRecords?: string[] }).__sessionRecords ?? []).some((r) =>
        r.includes('"file":"/work/a.ts"'),
      ),
    );
  await expect.poll(viewOnDisk).toBe(true);
  // Then drain whatever else the opening still owes, and wait for the drain:
  // `__yavinFlushSession` is the window's own hide-time drain as a promise (development builds
  // only), and it resolves when the session has nothing pending. Dispatching `visibilitychange`
  // only starts that drain, since the handler returns before the write it begins.
  await page.evaluate(() =>
    (window as unknown as { __yavinFlushSession: () => Promise<void> }).__yavinFlushSession(),
  );
  const before = await writes();
  await editor.pressSequentially("typing");
  await page.waitForTimeout(600);
  // Nothing was owed, so a write here is one typing caused -- and one is correct. Typing moves
  // the cursor, the cursor is part of the session (`views`), and `snapshotSession` takes it
  // fresh, so any marker that fires after the typing writes a record carrying the new cursor.
  //
  // What must not happen is the session being *rewritten*: more than one write, or a write that
  // changes anything but the cursor. Demanding no write at all was the wrong invariant, and it
  // failed whenever a marker landed on the far side of the typing (#696) -- a flake, because
  // whether one did is a matter of scheduling and not of behaviour.
  const after = await writes();
  expect(after).toBeLessThanOrEqual(before + 1);
  if (after > before) {
    const [last, previous] = await page.evaluate(() => {
      const records = (window as unknown as { __sessionRecords: string[] }).__sessionRecords;
      return [records[records.length - 1], records[records.length - 2]];
    });
    const exceptTheCursor = (record: string) => {
      const state = JSON.parse(record) as Record<string, unknown>;
      delete state.views;
      return state;
    };
    expect(exceptTheCursor(last)).toEqual(exceptTheCursor(previous));
  }
});
