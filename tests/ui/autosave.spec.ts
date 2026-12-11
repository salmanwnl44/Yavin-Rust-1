import { test, expect } from "@playwright/test";
import type { Page } from "@playwright/test";
import { openApp } from "./app-harness";
import { fillEditor } from "./editor-harness";

/**
 * Autosave (ED-1.1): with the setting on, what is typed reaches the file without being asked
 * for, so the editor's memory is never the only copy of it. Off, nothing is written -- which
 * is how Yavin behaves for a user who never touches the setting.
 *
 * The delay is set to its smallest value here so that the tests wait on the file changing
 * rather than on a clock; the service's own timing is covered in `src/services/autosave.test.ts`.
 */

type Mode = "off" | "afterDelay" | "onFocusChange";

async function fixture(page: Page, files: Record<string, string>, mode: Mode) {
  await page.addInitScript(
    ([initial, chosen]: [Record<string, string>, Mode]) => {
      localStorage.setItem(
        "yavin.settings.user",
        JSON.stringify({
          version: 1,
          values: chosen === "off" ? {} : { "files.autoSave": chosen, "files.autoSaveDelay": 100 },
        }),
      );
      const disk: Record<string, string> = { ...initial };
      const callbacks: Record<number, (event: unknown) => void> = {};
      const listeners: Record<string, number[]> = {};
      let nextId = 1;
      let operation = 0;
      const writes: string[] = [];
      Object.assign(window, {
        __disk: disk,
        __writes: writes,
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
            if (command === "window_focused") return true;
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
              writes.push(path);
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
            return null;
          },
        },
        __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
      });
    },
    [files, mode] as [Record<string, string>, Mode],
  );
  await openApp(page);
  await expect(page.getByText("work", { exact: true }).first()).toBeVisible();
}

const disk = (page: Page, path: string) =>
  page.evaluate(
    (file) => (window as unknown as { __disk: Record<string, string | undefined> }).__disk[file],
    path,
  );

const writes = (page: Page) =>
  page.evaluate(() => (window as unknown as { __writes: string[] }).__writes.length);

const openFile = async (page: Page, name: string) => {
  await page.getByLabel(name, { exact: true }).click();
  await expect(page.getByRole("textbox", { name, exact: true })).toBeAttached();
};

test("with autosave on, what is typed reaches the file without being asked", async ({ page }) => {
  await fixture(page, { "/work/a.ts": "one" }, "afterDelay");
  await openFile(page, "a.ts");
  await fillEditor(page, "one, written back on its own");

  await expect.poll(() => disk(page, "/work/a.ts")).toBe("one, written back on its own");
  // Nothing is left for the user to save, so the tab stops saying there is.
  await expect(page.getByTitle("Unsaved changes (Ctrl+S to save)")).toHaveCount(0);
  expect(await writes(page)).toBe(1);
});

test("with autosave off -- as it is for anyone who never set it -- the file is untouched", async ({
  page,
}) => {
  await fixture(page, { "/work/a.ts": "one" }, "off");
  await openFile(page, "a.ts");
  await fillEditor(page, "one, and this is the user's to save");

  await expect(page.getByTitle("Unsaved changes (Ctrl+S to save)")).toBeVisible();
  // Long enough that any delay shorter than a second would have fired.
  await page.waitForTimeout(1200);
  expect(await disk(page, "/work/a.ts")).toBe("one");
  expect(await writes(page)).toBe(0);
});

test("on focus change, the file is written when the window loses the user", async ({ page }) => {
  await fixture(page, { "/work/a.ts": "one" }, "onFocusChange");
  await openFile(page, "a.ts");
  await fillEditor(page, "one, written when I looked away");
  // No timer drives this mode: nothing is written while the window still has the user.
  await page.evaluate(() =>
    (window as unknown as { __emit(event: string, payload: unknown): void }).__emit(
      "yavin://window-focus",
      true,
    ),
  );
  await page.waitForTimeout(1200);
  expect(await disk(page, "/work/a.ts")).toBe("one");

  await page.evaluate(() =>
    (window as unknown as { __emit(event: string, payload: unknown): void }).__emit(
      "yavin://window-focus",
      false,
    ),
  );
  await expect.poll(() => disk(page, "/work/a.ts")).toBe("one, written when I looked away");
});
