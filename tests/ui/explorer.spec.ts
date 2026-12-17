import { test, expect } from "@playwright/test";
import type { Page } from "@playwright/test";
import { openApp } from "./app-harness";
import { appAlert } from "./editor-harness";

const deep = "/work/a/b/c/d/e/f/g";

async function explorer(page: Page, status = "") {
  await page.addInitScript((gitStatus) => {
    type Link = { kind: "file" | "directory" | "missing"; insideWorkspace: boolean };
    const entries: Record<
      string,
      { dir: boolean; content?: string; locked?: boolean; link?: Link }
    > = {
      "/work": { dir: true },
      "/work/locked": { dir: true, locked: true },
      "/work/conflict.ts": { dir: false, content: "conflict" },
      "/work/file.ts": { dir: false, content: "original" },
      "/work/new.ts": { dir: false, content: "renamed" },
      // WS-7.2: the four link states the Explorer has to tell apart. A directory link inside the
      // workspace behaves like a folder; one that leaves it is listed but never followed; a
      // dangling link is shown as broken; a file link is just a file with a badge.
      //
      // Named to sort *after* every entry above, in both the folder and the file group: the
      // range-selection and type-to-find tests below assert on the rows between two names, and a
      // fixture entry landing inside one of those ranges breaks a test about something else.
      "/work/zlink-inside": { dir: true, link: { kind: "directory", insideWorkspace: true } },
      "/work/zlink-inside/within.ts": { dir: false, content: "within" },
      "/work/zlink-outside": { dir: true, link: { kind: "directory", insideWorkspace: false } },
      "/work/zlink-broken": { dir: false, link: { kind: "missing", insideWorkspace: true } },
      "/work/zlink-file": {
        dir: false,
        content: "aliased",
        link: { kind: "file", insideWorkspace: true },
      },
    };
    for (const [index, path] of [
      "/work/a",
      "/work/a/b",
      "/work/a/b/c",
      "/work/a/b/c/d",
      "/work/a/b/c/d/e",
      "/work/a/b/c/d/e/f",
      "/work/a/b/c/d/e/f/g",
    ].entries())
      entries[path] = { dir: true, content: String(index) };
    entries["/work/a/b/c/d/e/f/g/deep.ts"] = { dir: false, content: "deep" };

    const calls: { command: string; args: Record<string, string> }[] = [];
    // How many listings were ever in flight at once, so a refresh that issues them together
    // can be told from one that waits for each in turn.
    const concurrency = { now: 0, peak: 0 };
    const node = (path: string) => ({
      path,
      name: path.slice(path.lastIndexOf("/") + 1),
      is_dir: entries[path].dir,
      children: null as unknown,
      // As the native listing reports it (WS-7.2): `kind` is what the entry *is*, while `is_dir`
      // stays what it *behaves like*, so a directory link has both.
      kind: entries[path].link ? "link" : entries[path].dir ? "directory" : "file",
      ...(entries[path].link ? { linkTarget: entries[path].link } : {}),
    });
    Object.assign(window, {
      __calls: calls,
      __concurrency: concurrency,
      isTauri: true,
      __TAURI_INTERNALS__: {
        metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
        transformCallback: () => 1,
        unregisterCallback: () => {},
        invoke: async (command: string, args: Record<string, string> = {}) => {
          calls.push({ command, args });
          if (command === "get_default_workspace") return "/work";
          if (command === "list_workspace_files") {
            const entry = entries[args.path];
            if (!entry?.dir) throw `Cannot read ${args.path}`;
            if (entry.link && !entry.link.insideWorkspace)
              throw `Cannot read ${args.path}: it is outside this folder`;
            if (entry.locked) throw `Cannot read ${args.path}: permission denied`;
            concurrency.now++;
            concurrency.peak = Math.max(concurrency.peak, concurrency.now);
            await new Promise((resolve) => setTimeout(resolve, 20));
            concurrency.now--;
            const children = Object.keys(entries)
              .filter(
                (path) => path !== args.path && path.slice(0, path.lastIndexOf("/")) === args.path,
              )
              .sort((a, b) => Number(entries[b].dir) - Number(entries[a].dir) || a.localeCompare(b))
              .map(node);
            return { ...node(args.path), children };
          }
          if (command === "read_file_content") return entries[args.path]?.content ?? "";
          if (command === "create_file") {
            entries[args.path] = { dir: false, content: "" };
            return null;
          }
          if (command === "create_directory") {
            entries[args.path] = { dir: true };
            return null;
          }
          if (command === "delete_path") {
            for (const path of Object.keys(entries))
              if (path === args.path || path.startsWith(args.path + "/")) delete entries[path];
            return null;
          }
          if (command === "rename_path") {
            for (const path of Object.keys(entries))
              if (path === args.oldPath || path.startsWith(args.oldPath + "/")) {
                entries[args.newPath + path.slice(args.oldPath.length)] = entries[path];
                delete entries[path];
              }
            return null;
          }
          if (command === "copy_path") {
            entries[args.dest] = { ...entries[args.src] };
            return null;
          }
          if (command === "git_open_repo") return { repoId: "/work", root: "/work" };
          if (command === "git_repo_state") return "";
          if (command === "git_exec") {
            const gitArgs = (args as unknown as { args: string[] }).args;
            const isStatus = gitArgs[0] === "status";
            const stdout = isStatus && !gitArgs.includes("--porcelain=v2") ? gitStatus : "";
            return { stdout, stderr: "", code: 0, truncated: false };
          }
          if (command === "search_project")
            return {
              stdout: Object.keys(entries)
                .filter((path) => !entries[path].dir)
                .map((path) => path.slice("/work/".length))
                .join("\0"),
              stderr: "",
              code: 0,
              truncated: false,
            };
          return null;
        },
      },
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
    });
  }, status);
  await openApp(page);
  await expect(page.getByLabel("file.ts", { exact: true })).toBeVisible();
}

const calls = (page: Page, command: string) =>
  page.evaluate(
    (name) =>
      (
        window as unknown as { __calls: { command: string; args: Record<string, string> }[] }
      ).__calls.filter((call) => call.command === name),
    command,
  );

test("folders load on expand, including files deeper than six levels", async ({ page }) => {
  await explorer(page);
  for (const name of ["a", "b", "c", "d", "e", "f", "g"])
    await page.getByLabel(name, { exact: true }).click();
  await expect(page.getByLabel("deep.ts", { exact: true })).toBeVisible();
  const listed = await calls(page, "list_workspace_files");
  expect(listed.every((call) => String(call.args.maxDepth) === "1")).toBe(true);
  expect(listed.map((call) => call.args.path)).toContain(deep);
});

test("expanded folders survive switching to Search and back", async ({ page }) => {
  await explorer(page);
  await page.getByLabel("a", { exact: true }).click();
  await expect(page.getByLabel("b", { exact: true })).toBeVisible();
  await page.getByTitle("Search (Ctrl+Shift+F)").click();
  await expect(page.getByLabel("b", { exact: true })).toBeHidden();
  await page.getByTitle("Explorer (Ctrl+Shift+E)").click();
  await expect(page.getByLabel("b", { exact: true })).toBeVisible();
});

test("a folder that cannot be read reports the error and can be retried", async ({ page }) => {
  await explorer(page);
  await page.getByLabel("locked", { exact: true }).click();
  await expect(appAlert(page)).toContainText("permission denied");
  await expect(page.getByRole("button", { name: "Retry" })).toBeVisible();
});

test("deleting asks once; Escape cancels and Enter confirms", async ({ page }) => {
  await explorer(page);
  const remove = async () => {
    await page.getByLabel("file.ts", { exact: true }).focus();
    await page.keyboard.press("Shift+F10");
    await page.getByRole("menuitem", { name: "Delete File...", exact: true }).click();
  };
  await remove();
  const dialog = page.getByRole("dialog", { name: "Delete file" });
  await expect(dialog).toContainText("Recycle Bin");
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
  expect(await calls(page, "delete_path")).toHaveLength(0);

  await remove();
  await page.keyboard.press("Enter");
  await expect(page.getByLabel("file.ts", { exact: true })).toBeHidden();
  expect(await calls(page, "delete_path")).toHaveLength(1);
});

test("inline names are validated before a file is created", async ({ page }) => {
  await explorer(page);
  await page.getByTitle("New File", { exact: true }).click();
  const input = page.getByPlaceholder("new file...");
  await input.fill("bad:name.ts");
  await expect(appAlert(page)).toContainText("cannot contain");
  await input.press("Enter");
  expect(await calls(page, "create_file")).toHaveLength(0);
  await input.fill("good.ts");
  await input.press("Enter");
  await expect(page.getByRole("textbox", { name: "good.ts", exact: true })).toBeFocused();
  expect((await calls(page, "create_file")).map((call) => call.args.path)).toEqual([
    "/work/good.ts",
  ]);
});

test("Git badges cover modified, renamed and conflicted files", async ({ page }) => {
  await explorer(page, " M file.ts\0R  new.ts\0old.ts\0UU conflict.ts\0");
  await expect(page.getByLabel("Git: Modified")).toBeVisible();
  await expect(page.getByLabel("Git: Renamed")).toBeVisible();
  await expect(page.getByLabel("Git: Conflict")).toBeVisible();
});

test("without a workspace the Explorer offers to open a folder", async ({ page }) => {
  await openApp(page);
  await expect(page.getByText("You have not yet opened a folder.")).toBeVisible();
  await expect(page.getByTitle("New Folder", { exact: true })).toHaveCount(0);
});

test("arrow keys walk the tree and type-to-find jumps by name", async ({ page }) => {
  await explorer(page);
  await page.getByLabel("a", { exact: true }).focus();
  await page.keyboard.press("ArrowRight");
  await expect(page.getByLabel("b", { exact: true })).toBeVisible();
  await page.keyboard.press("ArrowDown");
  await expect(page.getByLabel("b", { exact: true })).toBeFocused();
  await page.keyboard.press("ArrowLeft");
  await expect(page.getByLabel("a", { exact: true })).toBeFocused();
  await page.keyboard.press("f");
  await expect(page.getByLabel("file.ts", { exact: true })).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page.getByRole("textbox", { name: "file.ts", exact: true })).toBeFocused();
});

test("F2 renames the focused entry", async ({ page }) => {
  await explorer(page);
  await page.getByLabel("file.ts", { exact: true }).focus();
  await page.keyboard.press("F2");
  const input = page.getByRole("textbox", { name: "Rename file.ts" });
  await expect(input).toBeFocused();
  await input.fill("moved.ts");
  await input.press("Enter");
  await expect(page.getByLabel("moved.ts", { exact: true })).toBeVisible();
  expect((await calls(page, "rename_path")).map((call) => call.args.newPath)).toEqual([
    "/work/moved.ts",
  ]);
});

test("Delete removes the focused entry after one confirmation", async ({ page }) => {
  await explorer(page);
  await page.getByLabel("new.ts", { exact: true }).focus();
  await page.keyboard.press("Delete");
  await expect(page.getByRole("dialog", { name: "Delete file" })).toContainText("new.ts");
  await page.keyboard.press("Enter");
  await expect(page.getByLabel("new.ts", { exact: true })).toBeHidden();
  expect(await calls(page, "delete_path")).toHaveLength(1);
});

test("Ctrl+C and Ctrl+V copy into the focused folder, not the editor", async ({ page }) => {
  await explorer(page);
  await page.getByLabel("file.ts", { exact: true }).focus();
  await page.keyboard.press("Control+c");
  await page.getByLabel("a", { exact: true }).click();
  await expect(page.getByLabel("b", { exact: true })).toBeVisible();
  await page.keyboard.press("Control+v");
  expect((await calls(page, "copy_path")).map((call) => call.args.dest)).toEqual([
    "/work/a/file.ts",
  ]);
});

test("Ctrl+N creates in the focused folder", async ({ page }) => {
  await explorer(page);
  await page.getByLabel("a", { exact: true }).focus();
  await page.keyboard.press("Control+n");
  const input = page.getByPlaceholder("new file...");
  await input.fill("inside.ts");
  await input.press("Enter");
  expect((await calls(page, "create_file")).map((call) => call.args.path)).toEqual([
    "/work/a/inside.ts",
  ]);
});

/** ED-4.1: which act each delete_path call asked for, in order. */
const deletes = (page: Page) =>
  page.evaluate(() =>
    (
      window as unknown as {
        __calls: { command: string; args: { path: string; permanent: boolean } }[];
      }
    ).__calls
      .filter((call) => call.command === "delete_path")
      .map((call) => ({ path: call.args.path, permanent: call.args.permanent })),
  );

test("ED-4.1 Delete offers the Recycle Bin, and says so in the button", async ({ page }) => {
  await explorer(page);
  await page.getByLabel("new.ts", { exact: true }).focus();
  await page.keyboard.press("Delete");
  const dialog = page.getByRole("dialog", { name: "Delete file" });
  await expect(dialog).toContainText("Move “new.ts” to the Recycle Bin?");
  const confirm = dialog.getByRole("button", { name: "Move to Recycle Bin" });
  // Recoverable, so Enter may still confirm it: the button is the one focus starts on.
  await expect(confirm).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page.getByLabel("new.ts", { exact: true })).toBeHidden();
  expect(await deletes(page)).toEqual([{ path: "/work/new.ts", permanent: false }]);
});

test("ED-4.1 Shift+Delete is a permanent delete, and a reflexive Enter does not do it", async ({
  page,
}) => {
  await explorer(page);
  await page.getByLabel("new.ts", { exact: true }).focus();
  await page.keyboard.press("Shift+Delete");
  const dialog = page.getByRole("dialog", { name: "Permanently delete file" });
  await expect(dialog).toContainText("Permanently delete “new.ts”? This cannot be undone.");
  // The destructive button is not the one focus starts on (#288), so Enter cannot delete.
  await expect(dialog.getByRole("button", { name: "Cancel" })).toBeFocused();
  await page.keyboard.press("Enter");
  expect(await deletes(page)).toEqual([]);
  await expect(page.getByLabel("new.ts", { exact: true })).toBeVisible();

  // Asked for deliberately, it is the unrecoverable act.
  await page.getByLabel("new.ts", { exact: true }).focus();
  await page.keyboard.press("Shift+Delete");
  await dialog.getByRole("button", { name: "Delete Permanently" }).click();
  await expect(page.getByLabel("new.ts", { exact: true })).toBeHidden();
  expect(await deletes(page)).toEqual([{ path: "/work/new.ts", permanent: true }]);
});

test("ED-4.1 the menu offers the permanent delete as an entry of its own", async ({ page }) => {
  await explorer(page);
  await page.getByLabel("file.ts", { exact: true }).focus();
  await page.keyboard.press("Shift+F10");
  await page.getByRole("menuitem", { name: "Delete File Permanently...", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "Permanently delete file" });
  await expect(dialog).toContainText("This cannot be undone.");
  await dialog.getByRole("button", { name: "Delete Permanently" }).click();
  expect(await deletes(page)).toEqual([{ path: "/work/file.ts", permanent: true }]);
});

test("Ctrl+click selects several entries and deletes them together", async ({ page }) => {
  await explorer(page);
  await page.getByLabel("file.ts", { exact: true }).click();
  await page.getByLabel("new.ts", { exact: true }).click({ modifiers: ["Control"] });
  await page.getByLabel("conflict.ts", { exact: true }).click({ modifiers: ["Control"] });
  await page.keyboard.press("Delete");
  await expect(page.getByRole("dialog", { name: "Delete items" })).toContainText("these 3 items");
  await page.keyboard.press("Enter");
  for (const name of ["file.ts", "new.ts", "conflict.ts"])
    await expect(page.getByLabel(name, { exact: true })).toBeHidden();
  expect(await calls(page, "delete_path")).toHaveLength(3);
});

/** Holds the code editor's module back until `release` (EXT-24): the editor loads late, as the
 *  first one in a session does on a busy machine. */
async function lateEditor(page: Page) {
  let release!: () => void;
  const released = new Promise<void>((resolve) => (release = resolve));
  await page.route(/\/src\/components\/layout\/CodeEditor\.tsx/, async (route) => {
    await released;
    await route.continue();
  });
  return release;
}

test("EXT-24 an editor that loads late leaves focus where the user moved it: Delete deletes the selected files, not text", async ({
  page,
}) => {
  const release = await lateEditor(page);
  await explorer(page);
  // Opened -- while the editor is still loading -- and then two more rows Ctrl+clicked.
  await page.getByLabel("file.ts", { exact: true }).click();
  await page.getByLabel("new.ts", { exact: true }).click({ modifiers: ["Control"] });
  await page.getByLabel("conflict.ts", { exact: true }).click({ modifiers: ["Control"] });
  release();
  const editor = page.locator(".monaco-editor");
  await expect(editor).toContainText("original"); // bound: its focus decision is made
  await expect(page.getByLabel("conflict.ts", { exact: true })).toBeFocused();
  await page.keyboard.press("Delete");
  await expect(page.getByRole("dialog", { name: "Delete items" })).toContainText("these 3 items");
  await page.keyboard.press("Escape");
  await expect(editor).toContainText("original");
});

test("EXT-24 an editor that loads late takes focus for a file opened from Quick Open (the dialog restoring focus is no move)", async ({
  page,
}) => {
  const release = await lateEditor(page);
  await explorer(page);
  const search = page.getByRole("combobox", { name: "Search files or commands" });
  await expect(async () => {
    await page.keyboard.press("Control+p");
    await expect(search).toBeVisible({ timeout: 1000 });
  }).toPass();
  await search.fill("file.ts");
  await search.press("Enter");
  await expect(search).toBeHidden();
  release();
  const editor = page.locator(".monaco-editor");
  await expect(editor).toContainText("original");
  await expect(editor.getByRole("textbox")).toBeFocused();
});

test("EXT-24 an editor that loads late still takes focus when nothing moved since it was opened", async ({
  page,
}) => {
  const release = await lateEditor(page);
  await explorer(page);
  await page.getByLabel("file.ts", { exact: true }).click();
  release();
  const editor = page.locator(".monaco-editor");
  await expect(editor).toContainText("original");
  await expect(editor.getByRole("textbox")).toBeFocused();
});

test("Shift+click selects the range between two entries", async ({ page }) => {
  await explorer(page);
  await page.getByLabel("conflict.ts", { exact: true }).click();
  await page.getByLabel("new.ts", { exact: true }).click({ modifiers: ["Shift"] });
  await expect(page.getByLabel("file.ts", { exact: true })).toHaveAttribute(
    "aria-selected",
    "true",
  );
  await page.keyboard.press("Delete");
  await expect(page.getByRole("dialog", { name: "Delete items" })).toContainText("these 3 items");
});

test("opening a file from Quick Open reveals it in the collapsed tree", async ({ page }) => {
  await explorer(page);
  const search = page.getByRole("combobox", { name: "Search files or commands" });
  await expect(async () => {
    await page.keyboard.press("Control+p");
    await expect(search).toBeVisible({ timeout: 1000 });
  }).toPass();
  await search.fill("deep.ts");
  await search.press("Enter");
  // Seven ancestors were collapsed; revealing the file expands every one of them.
  const row = page.getByRole("treeitem", { name: "deep.ts", exact: true });
  await expect(row).toBeVisible();
  await expect(row).toHaveAttribute("aria-selected", "true");
  // Revealing scrolls the row into view but must not pull focus into the tree.
  await expect(row).not.toBeFocused();
});

test("refreshing re-lists every loaded folder at once, not one after another", async ({ page }) => {
  // A workspace someone has browsed into cost one round trip per loaded folder end to end,
  // and one render of the whole window per result -- for every settled burst of filesystem
  // events, which a running build produces continuously.
  await explorer(page);
  await page.getByLabel("a", { exact: true }).click();
  await expect(page.getByLabel("b", { exact: true })).toBeVisible();

  await page.evaluate(() => {
    const seen = (window as unknown as { __concurrency: { peak: number } }).__concurrency;
    seen.peak = 0;
  });
  await page.getByTitle("Refresh Explorer", { exact: true }).click();

  await expect
    .poll(async () =>
      page.evaluate(
        () => (window as unknown as { __concurrency: { peak: number } }).__concurrency.peak,
      ),
    )
    .toBeGreaterThan(1);
  // And the tree is still right afterwards.
  await expect(page.getByLabel("file.ts", { exact: true })).toBeVisible();
  await expect(page.getByLabel("b", { exact: true })).toBeVisible();
});

test("WS-7.2 a directory link inside the workspace is badged and still expands", async ({
  page,
}) => {
  // It used to be listed as an unexpandable near-zero-byte file, and clicking it ran `read_file`,
  // which canonicalises to a directory and fails at `File::open`.
  await explorer(page);
  const row = page.getByRole("treeitem", { name: "zlink-inside" });
  await expect(row).toBeVisible();

  // A badge saying what it is, and a row-level explanation rather than a failure after clicking.
  await expect(row).toHaveAttribute("title", /is a link to a directory in this folder/);
  await expect(row.getByText("link", { exact: true })).toBeVisible();
  // Expandable, because following it reads nothing the workspace does not already cover.
  await expect(row).toHaveAttribute("aria-expanded", "false");

  await row.click();
  await expect(page.getByRole("treeitem", { name: "within.ts" })).toBeVisible();
  await expect(row).toHaveAttribute("aria-expanded", "true");
});

test("WS-7.2 a link out of the workspace is listed, explained, and never expanded", async ({
  page,
}) => {
  // The fault: it was dropped from the listing with nothing said, so a folder the user put there
  // simply was not in the tree.
  await explorer(page);
  const row = page.getByRole("treeitem", { name: "zlink-outside" });
  await expect(row).toBeVisible();

  await expect(row).toHaveAttribute("title", /outside this folder/);
  await expect(row).toHaveAttribute("title", /not opened or expanded/);
  await expect(row.getByText("link (outside)")).toBeVisible();

  // No expand affordance at all -- not a chevron that fails, and not an expanded state.
  await expect(row).not.toHaveAttribute("aria-expanded", /.*/);
  await row.click();
  // Clicking it lists nothing and opens nothing: it is shown, not followed.
  await expect(row).not.toHaveAttribute("aria-expanded", /.*/);
  expect(
    (await calls(page, "list_workspace_files"))
      .map((call) => call.args.path)
      .filter((path) => path === "/work/zlink-outside"),
    "the workspace never tried to read through it",
  ).toEqual([]);
});

test("WS-7.2 a dangling link is shown as broken", async ({ page }) => {
  await explorer(page);
  const row = page.getByRole("treeitem", { name: "zlink-broken" });
  await expect(row).toBeVisible();
  await expect(row.getByText("broken link")).toBeVisible();
  await expect(row).toHaveAttribute("title", /target no longer exists/);
});

test("WS-7.2 an ordinary file and folder carry no link badge", async ({ page }) => {
  // The other half: nothing that is not a link may claim to be one, or every row wears a badge.
  await explorer(page);
  const badge = (name: string) =>
    page.getByRole("treeitem", { name, exact: true }).getByText("link", { exact: true });
  await expect(badge("file.ts")).toHaveCount(0);
  await expect(badge("locked")).toHaveCount(0);
  // No row-level explanation either: the title is only there to say something about a link.
  await expect(page.getByRole("treeitem", { name: "file.ts", exact: true })).not.toHaveAttribute(
    "title",
    /.*/,
  );
  // And a file link does get a badge, so the two absences above are meaningful.
  await expect(badge("zlink-file")).toBeVisible();
  await expect(page.getByRole("treeitem", { name: "zlink-file", exact: true })).toHaveAttribute(
    "title",
    /is a link to a file in this folder/,
  );
});
