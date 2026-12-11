import { test, expect } from "@playwright/test";
import type { Page } from "@playwright/test";
import { expectText, fillEditor } from "./editor-harness";

/**
 * Hot exit (ED-1): unsaved work is never the only copy. The window is killed the way a crash,
 * a power cut or Task Manager kills it -- a reload, with nothing saved and no prompt -- and
 * the text has to be there afterwards, still unsaved, with the file itself untouched.
 *
 * The native store is a fake kept in `localStorage`, which survives the reload exactly as the
 * records under the settings folder survive the process.
 */

async function menu(page: Page, name: string, action: string) {
  await page.getByRole("menubar").getByRole("menuitem", { name, exact: true }).click();
  await page
    .getByRole("menu", { name, exact: true })
    .getByRole("menuitem", { name: action, exact: true })
    .click();
}

async function fixture(page: Page, files: Record<string, string>) {
  await page.addInitScript((initial) => {
    const disk: Record<string, string> = { ...initial };
    const callbacks: Record<number, (event: unknown) => void> = {};
    const listeners: Record<string, number[]> = {};
    let nextId = 1;
    let operation = 0;
    interface Record_ {
      workspace: string;
      key: string;
      name: string;
      text: string;
      base: string | null;
      encoding: string;
      lineEnding: string;
      written: number;
    }
    // The backup store: one record per (workspace, document), outliving the window.
    const read = (): Record_[] => JSON.parse(localStorage.getItem("__backups") ?? "[]");
    const keep = (records: Record_[]) => localStorage.setItem("__backups", JSON.stringify(records));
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
            if (!(path in disk)) throw "The system cannot find the file specified.";
            return disk[path];
          }
          if (command === "write_file_guarded") {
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
            if (path in disk) throw `File already exists: ${path}`;
            disk[path] = args.content as string;
            return ++operation;
          }
          if (command === "backup_write") {
            const backup = args.backup as Record_;
            const rest = read().filter(
              (one) => !(one.workspace === backup.workspace && one.key === backup.key),
            );
            keep([...rest, { ...backup, written: Date.now() }]);
            return null;
          }
          if (command === "backup_list")
            return read().filter((one) => one.workspace === args.workspace);
          if (command === "backup_clear") {
            keep(
              read().filter((one) => !(one.workspace === args.workspace && one.key === args.key)),
            );
            return null;
          }
          if (command === "save_file_dialog")
            return (window as unknown as { __saveTarget: string | null }).__saveTarget;
          return null;
        },
      },
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
    });
  }, files);
  await page.goto("/");
  await expect(page.getByText("work", { exact: true }).first()).toBeVisible();
}

const disk = (page: Page, path: string) =>
  page.evaluate(
    (file) => (window as unknown as { __disk: Record<string, string | undefined> }).__disk[file],
    path,
  );
const backups = (page: Page) =>
  page.evaluate(() => JSON.parse(localStorage.getItem("__backups") ?? "[]").length as number);

const open = async (page: Page, name: string) => {
  await page.getByLabel(name, { exact: true }).click();
  return page.getByRole("textbox", { name, exact: true });
};

test("unsaved changes to a file survive the window dying, and the file does not change", async ({
  page,
}) => {
  await fixture(page, { "/work/a.ts": "one" });
  await open(page, "a.ts");
  await fillEditor(page, "one, and more that was never saved");
  // Kept a second behind, not on every keystroke.
  await expect.poll(() => backups(page)).toBe(1);

  // The window dies with the text unsaved: no prompt, no save, no chance to answer one.
  await page.reload();

  await expect(page.getByRole("tab", { name: /a\.ts/ })).toBeVisible();
  await expectText(page, "one, and more that was never saved");
  await expect(page.getByTitle("Unsaved changes (Ctrl+S to save)")).toBeVisible();
  // Nothing was written behind the user's back: the file still holds what it held.
  expect(await disk(page, "/work/a.ts")).toBe("one");

  // Saving it is the ordinary save, and the copy is let go once there is nothing to rescue.
  await menu(page, "File", "Save");
  await expect.poll(() => disk(page, "/work/a.ts")).toBe("one, and more that was never saved");
  await expect.poll(() => backups(page)).toBe(0);
});

test("an untitled document that was never saved anywhere comes back too", async ({ page }) => {
  await fixture(page, { "/work/a.ts": "one" });
  await menu(page, "File", "New Text File");
  await fillEditor(page, "# a thought I had\n");
  await expect.poll(() => backups(page)).toBe(1);

  await page.reload();

  await expect(page.getByRole("tab", { name: /Untitled-1/ })).toBeVisible();
  await expectText(page, "# a thought I had\n");
  // An untitled document has nowhere to be saved to yet, which is what its marker says.
  await expect(page.getByTitle("Not saved yet (Ctrl+S to choose where)")).toBeVisible();
});

test("work the user chose to throw away does not come back", async ({ page }) => {
  await fixture(page, { "/work/a.ts": "one" });
  await open(page, "a.ts");
  await fillEditor(page, "a mistake");
  await expect.poll(() => backups(page)).toBe(1);
  // Reverted on purpose: the file's version wins, and there is nothing to rescue.
  page.once("dialog", (dialog) => void dialog.accept());
  await menu(page, "File", "Revert File");
  await expectText(page, "one");
  await expect.poll(() => backups(page)).toBe(0);

  await page.reload();
  // Nothing to bring back, so nothing is opened: the window comes up as it would have anyway.
  await expect(page.getByRole("tab", { name: /a\.ts/ })).toHaveCount(0);
  await expect(page.getByTitle("Unsaved changes (Ctrl+S to save)")).toHaveCount(0);
  expect(await disk(page, "/work/a.ts")).toBe("one");
});
