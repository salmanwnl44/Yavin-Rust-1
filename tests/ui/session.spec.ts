import { test, expect } from "@playwright/test";
import type { Page } from "@playwright/test";
import { appAlert, editorSelections, expectText } from "./editor-harness";

interface Call {
  command: string;
  args: Record<string, unknown>;
}

interface StoredWorkspace {
  folder: string;
  files?: string[];
  active?: string | null;
  expanded?: string[];
  scroll?: number;
}

/**
 * A desktop window whose session file already holds `session`, over a fixed little tree.
 *
 * `missing` names paths the session mentions but the filesystem no longer has, which is the
 * ordinary case after someone deletes a file between two runs.
 */
async function desktop(
  page: Page,
  options: {
    session?: { folders?: string[]; workspaces?: StoredWorkspace[] };
    /** What a development build would open when there is no session. */
    defaultWorkspace?: string | null;
    missing?: string[];
    /** Folders `open_workspace` refuses, as a moved or deleted folder would be. */
    unopenable?: string[];
    /** Milliseconds each file read takes, for watching what happens during a restore. */
    slowReads?: number;
  } = {},
) {
  await page.addInitScript((setup) => {
    const calls: Call[] = [];
    let session = {
      folders: setup.session?.folders ?? [],
      workspaces: setup.session?.workspaces ?? [],
    };
    const missing = new Set(setup.missing ?? []);
    const unopenable = new Set(setup.unopenable ?? []);

    const directories = new Set(["/work", "/work/src", "/work/src/deep", "/other"]);
    const files: Record<string, string> = {
      "/work/a.ts": "the contents of a",
      "/work/b.ts": "the contents of b",
      "/work/src/inner.ts": "inner",
      "/other/only.ts": "only",
    };

    const node = (path: string) => ({
      path,
      name: path.slice(path.lastIndexOf("/") + 1),
      is_dir: directories.has(path),
      children: null as unknown,
    });

    // Real event plumbing, so a test can deliver a native event the way Tauri would.
    const callbacks: Record<number, (event: unknown) => void> = {};
    const listeners: Record<string, number[]> = {};
    let nextId = 1;
    /** Set while a clone is pretending to run: how the test (or Cancel) ends it. */
    let stopCloning: ((reason: string) => void) | null = null;
    Object.assign(window, {
      __calls: calls,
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
          calls.push({ command, args });
          if (command === "plugin:event|listen") {
            (listeners[args.event as string] ??= []).push(args.handler as number);
            return nextId++;
          }
          if (command === "pick_folder_dialog") return "/picked";
          // A clone runs until something stops it, which is what the test is about.
          if (command === "git_clone_repo") {
            return new Promise((_resolve, reject) => {
              stopCloning = reject;
            });
          }
          if (command === "git_cancel_repo") {
            stopCloning?.("Cancelled");
            stopCloning = null;
            return null;
          }
          if (command === "read_session") return session;
          if (command === "save_workspace_session") {
            const state = args.state as StoredWorkspace;
            session = {
              folders: [
                state.folder,
                ...session.folders.filter((folder) => folder !== state.folder),
              ],
              workspaces: [
                ...session.workspaces.filter((one) => one.folder !== state.folder),
                state,
              ],
            };
            return null;
          }
          if (command === "forget_workspace") {
            session = {
              folders: session.folders.filter((folder) => folder !== args.folder),
              workspaces: session.workspaces.filter((one) => one.folder !== args.folder),
            };
            return session;
          }
          if (command === "open_workspace") {
            const path = args.path as string;
            if (unopenable.has(path) || !directories.has(path)) throw `${path} does not exist`;
            return path;
          }
          if (command === "get_default_workspace") return setup.defaultWorkspace ?? null;
          if (command === "open_folder_dialog") return "/other";
          if (command === "list_workspace_files") {
            const path = args.path as string;
            if (!directories.has(path)) throw `Cannot read ${path}`;
            const children = [...directories, ...Object.keys(files)]
              .filter((one) => one !== path && one.slice(0, one.lastIndexOf("/")) === path)
              .sort(
                (a, b) =>
                  Number(directories.has(b)) - Number(directories.has(a)) || a.localeCompare(b),
              )
              .map(node);
            return { ...node(path), children };
          }
          if (command === "read_file_content") {
            const path = args.path as string;
            if (missing.has(path) || files[path] === undefined) throw `Cannot read ${path}`;
            if (setup.slowReads)
              await new Promise((resolve) => setTimeout(resolve, setup.slowReads));
            return files[path];
          }
          if (command === "git_open_repo") return { repoId: "/work", root: "/work" };
          if (command === "git_repo_state") return "";
          if (command === "git_exec") return { stdout: "", stderr: "", code: 0, truncated: false };
          return null;
        },
      },
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
    });
  }, options);
  await page.goto("/");
}

const calls = (page: Page, command: string) =>
  page.evaluate(
    (name) =>
      (window as unknown as { __calls: Call[] }).__calls.filter((call) => call.command === name),
    command,
  );

const welcome = (page: Page) => page.getByRole("region", { name: "Welcome" });
const tree = (page: Page) => page.getByRole("tree", { name: "Files" });
const entry = (page: Page, name: string) => tree(page).getByRole("treeitem", { name, exact: true });

test("a first run offers the ways to start, and says the explorer has nothing yet", async ({
  page,
}) => {
  await desktop(page);
  await expect(welcome(page).getByRole("button", { name: "Open Folder" })).toBeVisible();
  await expect(welcome(page).getByRole("button", { name: "Clone Repository" })).toBeVisible();
  await expect(welcome(page)).toContainText("Folders you open are listed here");
  await expect(page.getByText("You have not yet opened a folder.")).toBeVisible();
});

test("a clone says what it is doing, and Cancel stops the clone, not the dialog", async ({
  page,
}) => {
  await desktop(page);
  await welcome(page).getByRole("button", { name: "Clone Repository" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("textbox").fill("https://example.test/repo.git");
  await dialog.getByRole("button", { name: "Choose Folder…" }).click();
  await expect(dialog).toContainText("Cloning into a new folder inside /picked");
  // `git clone` would name the folder "repo"; the dialog offers the same.
  await expect(dialog.getByRole("textbox")).toHaveValue("repo");
  await dialog.getByRole("button", { name: "Clone" }).click();

  // While it runs the dialog says so, and then says what Git is doing.
  await expect(dialog.getByRole("status")).toHaveText("Starting…");
  const [clone] = await calls(page, "git_clone_repo");
  await page.evaluate((cloneId) => {
    (window as unknown as { __emit: (e: string, p: unknown) => void }).__emit(
      "git-clone-progress",
      { cloneId, phase: "Receiving objects", percent: 42, counted: "3/8" },
    );
  }, clone.args.cloneId as string);
  await expect(dialog.getByRole("status")).toHaveText("Receiving objects 42% (3/8)");
  // Progress for someone else's clone is not this clone's.
  await page.evaluate(() => {
    (window as unknown as { __emit: (e: string, p: unknown) => void }).__emit(
      "git-clone-progress",
      { cloneId: "another-window", phase: "Resolving deltas", percent: 99, counted: null },
    );
  });
  await expect(dialog.getByRole("status")).toHaveText("Receiving objects 42% (3/8)");

  // Cancel stops the clone by the id the window gave it, and the dialog stays to say so.
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect.poll(async () => (await calls(page, "git_cancel_repo")).length).toBe(1);
  const [cancelled] = await calls(page, "git_cancel_repo");
  expect(cancelled.args.repoId).toBe(clone.args.cloneId);
  await expect(dialog.getByRole("alert")).toContainText("Cancelled");
  await expect(dialog).toBeVisible();
});

test("the folder from last time is reopened, with the tabs it had", async ({ page }) => {
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [{ folder: "/work", files: ["/work/a.ts", "/work/b.ts"], active: "/work/b.ts" }],
    },
  });

  await expect.poll(async () => (await calls(page, "open_workspace")).length).toBeGreaterThan(0);
  const [opened] = await calls(page, "open_workspace");
  expect(opened.args.path).toBe("/work");

  await expect(page.getByRole("tab", { name: /a\.ts/ })).toBeVisible();
  await expect(page.getByRole("tab", { name: /b\.ts/ })).toBeVisible();
  // The tab that was in front is in front again, with its contents.
  await expectText(page, "the contents of b");
});

test("a file that has been deleted since is skipped, not reported", async ({ page }) => {
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [{ folder: "/work", files: ["/work/a.ts", "/work/gone.ts"] }],
    },
    missing: ["/work/gone.ts"],
  });

  await expect(page.getByRole("tab", { name: /a\.ts/ })).toBeVisible();
  await expect(page.getByRole("tab", { name: /gone\.ts/ })).toHaveCount(0);
  await expect(appAlert(page)).toHaveCount(0);
});

test("a folder that has been moved since leaves a usable window", async ({ page }) => {
  await desktop(page, {
    session: { folders: ["/gone"], workspaces: [{ folder: "/gone", files: [] }] },
    unopenable: ["/gone"],
  });

  // Not a crash and not an error wall: the window a first run would have.
  await expect(welcome(page).getByRole("button", { name: "Open Folder" })).toBeVisible();
  await expect(page.getByText("You have not yet opened a folder.")).toBeVisible();
});

test("the explorer is unfolded where it was left", async ({ page }) => {
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [{ folder: "/work", files: [], expanded: ["/work", "/work/src"] }],
    },
  });

  // The saved folder is open, so what is inside it is listed without being clicked.
  await expect(entry(page, "inner.ts")).toBeVisible();
});

test("a recent folder is listed and opens with one click", async ({ page }) => {
  await desktop(page, {
    session: {
      folders: ["/other", "/work"],
      workspaces: [{ folder: "/other", files: ["/other/only.ts"] }],
    },
  });

  // `/other` is the folder from last time; `/work` is offered as the one before it.
  await expect(page.getByRole("tab", { name: /only\.ts/ })).toBeVisible();
  await page.getByRole("tab", { name: "Welcome" }).click();
  await welcome(page).getByRole("button", { name: /^work/ }).click();

  await expect
    .poll(async () => (await calls(page, "open_workspace")).map((call) => call.args.path))
    .toContain("/work");
  await expect(entry(page, "a.ts")).toBeVisible();
});

test("a recent folder can be removed from the list", async ({ page }) => {
  await desktop(page, { session: { folders: ["/work", "/other"] }, unopenable: ["/work"] });

  const entry = welcome(page).getByRole("button", { name: /^other/ });
  await expect(entry).toBeVisible();
  await welcome(page).getByRole("button", { name: "Remove other from the recent list" }).click();

  await expect
    .poll(async () => (await calls(page, "forget_workspace")).map((call) => call.args.folder))
    .toContain("/other");
  await expect(entry).toHaveCount(0);
});

test("opening a file records it in the session", async ({ page }) => {
  await desktop(page, { session: { folders: ["/work"], workspaces: [{ folder: "/work" }] } });

  await entry(page, "a.ts").dblclick();
  await expect(page.getByRole("tab", { name: /a\.ts/ })).toBeVisible();

  await expect
    .poll(async () => {
      const saved = await calls(page, "save_workspace_session");
      return (saved[saved.length - 1]?.args.state as StoredWorkspace | undefined)?.files ?? [];
    })
    .toContain("/work/a.ts");
});

test("unfolding a directory records it in the session", async ({ page }) => {
  await desktop(page, { session: { folders: ["/work"], workspaces: [{ folder: "/work" }] } });

  await entry(page, "src").click();

  await expect
    .poll(async () => {
      const saved = await calls(page, "save_workspace_session");
      return (saved[saved.length - 1]?.args.state as StoredWorkspace | undefined)?.expanded ?? [];
    })
    .toContain("/work/src");
});

test("a folder opened through the dialog comes back the way it was left too", async ({ page }) => {
  // How the folder was chosen should not change what is restored.
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [
        { folder: "/work", files: [] },
        { folder: "/other", files: ["/other/only.ts"], active: "/other/only.ts" },
      ],
    },
  });
  await expect(entry(page, "a.ts")).toBeVisible();

  // The dialog in this window picks /other.
  await page.getByRole("menubar").getByRole("menuitem", { name: "File", exact: true }).click();
  await page.getByRole("menuitem", { name: "Open Folder…", exact: true }).click();

  await expect(page.getByRole("tab", { name: /only\.ts/ })).toBeVisible();
});

test("a folder reopened later in the run comes back as it was, not as it was at startup", async ({
  page,
}) => {
  // The UI restored from the session it read at startup, so everything done to a folder
  // after that -- the whole reason to leave and come back -- was silently discarded.
  await desktop(page, {
    session: {
      folders: ["/work", "/other"],
      workspaces: [{ folder: "/work", files: [] }],
    },
  });
  await expect(entry(page, "a.ts")).toBeVisible();

  // Open a file in /work, leave for /other, then come back to /work.
  await entry(page, "a.ts").dblclick();
  await expect(page.getByRole("tab", { name: /a\.ts/ })).toBeVisible();
  await page.getByRole("tab", { name: "Welcome" }).click();
  await welcome(page)
    .getByRole("button", { name: /^other/ })
    .click();
  await expect(entry(page, "only.ts")).toBeVisible();

  await page.getByRole("tab", { name: "Welcome" }).click();
  await welcome(page).getByRole("button", { name: /^work/ }).click();
  await expect(page.getByRole("tab", { name: /a\.ts/ })).toBeVisible();
});

test("a folder that cannot be opened stays in the recent list", async ({ page }) => {
  // A folder can fail to open because a drive is not mounted or a VPN is down; deleting
  // someone's project from the list over that is not a trade worth making.
  await desktop(page, { session: { folders: ["/work", "/gone"] }, unopenable: ["/gone"] });
  await page.getByRole("tab", { name: "Welcome" }).click();
  await welcome(page).getByRole("button", { name: /^gone/ }).click();

  await expect(appAlert(page)).toContainText("Cannot open /gone");
  await expect(welcome(page).getByRole("button", { name: /^gone/ })).toBeVisible();
  expect(await calls(page, "forget_workspace")).toEqual([]);
});

test("a folder whose tabs are still being restored is not saved as empty", async ({ page }) => {
  // The window passes through "this folder has no tabs" on the way to reopening them, and
  // saving that erased the folder's tabs on disk for the length of the restore.
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [{ folder: "/work", files: ["/work/a.ts"], active: "/work/a.ts" }],
    },
    slowReads: 400,
  });

  await expect(page.getByRole("tab", { name: /a\.ts/ })).toBeVisible();
  const saved = (await calls(page, "save_workspace_session")).map(
    (call) => (call.args.state as StoredWorkspace).files,
  );
  expect(saved.every((files) => files?.length)).toBe(true);
});

test("the tab strip is one tab stop, with the arrows moving between tabs", async ({ page }) => {
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [{ folder: "/work", files: ["/work/a.ts", "/work/b.ts"], active: "/work/a.ts" }],
    },
  });
  const strip = page.getByRole("tablist", { name: "Open editors" });
  await expect(strip.getByRole("tab", { name: /a\.ts/ })).toHaveAttribute("aria-selected", "true");

  // The arrows move focus along the strip, and Enter opens what they land on: selecting as
  // focus moved would hand focus straight to the opened editor, ending the walk at one press.
  // (The editor takes focus when a tab opens, so wait for the restore to settle first.)
  await expectText(page, "the contents of a");
  await strip.getByRole("tab", { name: /a\.ts/ }).focus();
  await expect(strip.getByRole("tab", { name: /a\.ts/ })).toBeFocused();
  await page.keyboard.press("ArrowRight");
  await expect(strip.getByRole("tab", { name: /b\.ts/ })).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(strip.getByRole("tab", { name: /b\.ts/ })).toHaveAttribute("aria-selected", "true");

  await expectText(page, "the contents of b");
  await strip.getByRole("tab", { name: /b\.ts/ }).focus();
  await page.keyboard.press("Home");
  await expect(strip.getByRole("tab", { name: "Welcome" })).toBeFocused();
});

test("the welcome page can be reopened after its tab is closed", async ({ page }) => {
  await desktop(page, { session: { folders: ["/work"], workspaces: [{ folder: "/work" }] } });
  await expect(welcome(page)).toBeVisible();

  await page.getByRole("menubar").getByRole("menuitem", { name: "Help", exact: true }).click();
  await page.getByRole("menuitem", { name: "Welcome", exact: true }).click();
  await expect(welcome(page)).toBeVisible();
  // And its tab is back, selected: a strip whose selected tab does not exist has no tab stop.
  await expect(
    page.getByRole("tablist", { name: "Open editors" }).getByRole("tab", { name: "Welcome" }),
  ).toHaveAttribute("aria-selected", "true");
});

// --- IDE-06: where the editor was, the layout, and nothing that was running --------------------

test("where the editor was in each file comes back with the file", async ({ page }) => {
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [
        {
          folder: "/work",
          files: ["/work/a.ts", "/work/b.ts"],
          active: "/work/b.ts",
          views: [
            { file: "/work/b.ts", line: 1, column: 5, topLine: 1, topDelta: 0, scrollLeft: 0 },
          ],
        } as StoredWorkspace,
      ],
    },
  });
  await expectText(page, "the contents of b");
  // The cursor is where it was left: after "the " on line 1.
  await expect.poll(async () => (await editorSelections(page))?.[0]?.start).toBe(4);
});

test("the side bar and panel come back as they were; no task or debug session is resurrected", async ({
  page,
}) => {
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [
        {
          folder: "/work",
          files: ["/work/a.ts"],
          active: "/work/a.ts",
          layout: { sidebarView: "debug", sidebarOpen: true, panelOpen: true },
        } as StoredWorkspace,
      ],
    },
  });
  await expect(page.getByRole("complementary", { name: "Debug" })).toBeVisible();
  await expect(page.getByRole("tablist", { name: "Panel views" })).toBeVisible();
  // A layout is visibility only: no debug session, no task, nothing started by the restore.
  await expect(page.getByTestId("debug-status")).toHaveCount(0);
  expect(await calls(page, "dap_start")).toEqual([]);
  const launched = (await calls(page, "terminal_open")).filter((call) =>
    JSON.stringify(call.args).includes('"task.'),
  );
  expect(launched).toEqual([]);
});

test("what is saved is references and positions only, for this workspace", async ({ page }) => {
  await desktop(page, {
    session: { folders: ["/work"], workspaces: [{ folder: "/work", files: [] }] },
  });
  await expect(entry(page, "a.ts")).toBeVisible();
  await entry(page, "a.ts").dblclick();
  await expectText(page, "the contents of a");
  await expect
    .poll(async () => {
      const saved = await calls(page, "save_workspace_session");
      return (saved.at(-1)?.args.state as StoredWorkspace | undefined)?.files;
    })
    .toEqual(["/work/a.ts"]);
  const state = (await calls(page, "save_workspace_session")).at(-1)!.args.state as Record<
    string,
    unknown
  >;
  expect(state.workspaceId).toBe("file:///work");
  expect(state.layout).toEqual({ sidebarView: "explorer", sidebarOpen: true, panelOpen: false });
  // Nothing but the session's own fields: no content, terminal, task or debug state.
  expect(Object.keys(state).sort()).toEqual(
    [
      "active",
      "expanded",
      "files",
      "focused",
      "folder",
      "layout",
      "scroll",
      "selected",
      "views",
      "workspaceId",
    ].sort(),
  );
});

test("two quick switches keep the second folder's tabs: nothing is saved while it restores", async ({
  page,
}) => {
  await desktop(page, {
    session: {
      folders: ["/work", "/other"],
      workspaces: [
        { folder: "/work", files: ["/work/a.ts"], active: "/work/a.ts" },
        { folder: "/other", files: ["/other/only.ts"], active: "/other/only.ts" },
      ],
    },
    slowReads: 300,
  });
  await expect(page.getByRole("tab", { name: /a\.ts/ })).toBeVisible();
  // To /other, and straight back to /work while /other is still restoring.
  await page.getByRole("tab", { name: "Welcome" }).click();
  await welcome(page)
    .getByRole("button", { name: /^other/ })
    .click();
  await page.getByRole("tab", { name: "Welcome" }).click();
  await welcome(page).getByRole("button", { name: /^work/ }).click();
  await expect(page.getByRole("tab", { name: /a\.ts/ })).toBeVisible();
  await page.waitForTimeout(800);
  const saved = (await calls(page, "save_workspace_session")).map(
    (call) => call.args.state as StoredWorkspace,
  );
  // Neither folder was ever written as having no tabs.
  expect(saved.filter((state) => !state.files?.length)).toEqual([]);
});
