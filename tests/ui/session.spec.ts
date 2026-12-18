import { test, expect } from "@playwright/test";
import type { Page } from "@playwright/test";
import { openApp } from "./app-harness";
import {
  appAlert,
  editorOptions,
  editorSelections,
  expectText,
  fillEditor,
  menuCommand,
} from "./editor-harness";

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
  untitled?: { key: string; name: string }[];
  markdown?: { file: string; mode: string }[];
  editAnyway?: string[];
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
    /**
     * Milliseconds `open_workspace` takes, standing in for the real work of entering a folder --
     * stopping debug adapters, telling the extension hosts, revoking Local Git handles, starting
     * a watcher (WS-11.1). Held open rather than merely slow, so a test can look at the window
     * *while* it is happening.
     */
    slowOpen?: number;
    /** Milliseconds each file read takes, for watching what happens during a restore. */
    slowReads?: number;
    /** Files added to the fixed tree, for a test that needs a Markdown or a read-only one. */
    extraFiles?: Record<string, string>;
    /** Paths `is_read_only` reports as read-only on disk. */
    readOnly?: string[];
    /**
     * ED-2.1: files that exist but are outside every folder, as one the user picked in a dialog
     * last time is. Unreadable until `restore_external_files` has permitted them -- which is the
     * real rule, and the reason such a tab used to come back empty.
     */
    outside?: Record<string, string>;
    /** Of those, the ones `restore_external_files` refuses, as it does once its set is full. */
    unrestorable?: string[];
    /**
     * Keep the session and the backup store in `localStorage`, so that a reload is a real
     * restart: the window dies with nothing saved and comes back to what it left behind.
     */
    persist?: boolean;
  } = {},
) {
  await page.addInitScript((setup) => {
    const calls: Call[] = [];
    const stored = setup.persist ? localStorage.getItem("__session") : null;
    let session = stored
      ? (JSON.parse(stored) as { folders: string[]; workspaces: StoredWorkspace[] })
      : {
          folders: setup.session?.folders ?? [],
          workspaces: setup.session?.workspaces ?? [],
        };
    const remember = () => {
      if (setup.persist) localStorage.setItem("__session", JSON.stringify(session));
    };
    const missing = new Set(setup.missing ?? []);
    const unopenable = new Set(setup.unopenable ?? []);
    const locked = new Set(setup.readOnly ?? []);

    const directories = new Set(["/work", "/work/src", "/work/src/deep", "/other"]);
    /** ED-2.1: readable only once the native side has said so, and never by the tree. */
    const unrestorable = new Set(setup.unrestorable ?? []);
    const outside: Record<string, string> = { ...setup.outside };
    const permitted = new Set<string>();
    const files: Record<string, string> = {
      "/work/a.ts": "the contents of a",
      "/work/b.ts": "the contents of b",
      "/work/src/inner.ts": "inner",
      "/other/only.ts": "only",
      ...setup.extraFiles,
    };
    /** The backup store (ED-1): one record per document, outliving the window. */
    interface Backup {
      workspace: string;
      key: string;
      name: string;
      text: string;
    }
    const kept = (): Backup[] => JSON.parse(localStorage.getItem("__backups") ?? "[]");
    const keep = (records: Backup[]) => localStorage.setItem("__backups", JSON.stringify(records));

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
            remember();
            return null;
          }
          if (command === "forget_workspace") {
            session = {
              folders: session.folders.filter((folder) => folder !== args.folder),
              workspaces: session.workspaces.filter((one) => one.folder !== args.folder),
            };
            remember();
            return session;
          }
          if (command === "open_workspace") {
            const path = args.path as string;
            if (unopenable.has(path) || !directories.has(path)) throw `${path} does not exist`;
            if (setup.slowOpen)
              return new Promise((resolve) => setTimeout(() => resolve(path), setup.slowOpen));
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
          // ED-2.1: what the window asks for before it reopens the session's tabs. Mirrors the
          // native rule -- a path inside a folder needs nothing, and is not answered for.
          if (command === "restore_external_files") {
            const asked = (args.paths as string[]) ?? [];
            const granted = asked.filter((one) => one in outside && !unrestorable.has(one));
            for (const one of granted) permitted.add(one);
            return {
              restored: granted,
              // Outside, and not permitted: the window is told so, which is how it tells this
              // apart from a file deleted since last time.
              refused: asked.filter((one) => one in outside && unrestorable.has(one)),
            };
          }
          if (command === "read_file_content") {
            const path = args.path as string;
            if (path in outside) {
              if (!permitted.has(path))
                throw `${path} is outside the folder you opened. Use Save As to choose where to keep your changes.`;
              return outside[path];
            }
            if (missing.has(path) || files[path] === undefined) throw `Cannot read ${path}`;
            if (setup.slowReads)
              await new Promise((resolve) => setTimeout(resolve, setup.slowReads));
            return files[path];
          }
          if (command === "is_read_only") return locked.has(args.path as string);
          // Hot exit (ED-1): the untitled text the session's own record never holds.
          if (command === "backup_write") {
            const backup = args.backup as Backup;
            keep([
              ...kept().filter(
                (one) => !(one.workspace === backup.workspace && one.key === backup.key),
              ),
              backup,
            ]);
            return null;
          }
          if (command === "backup_list")
            return kept().filter((one) => one.workspace === args.workspace);
          if (command === "backup_clear") {
            keep(
              kept().filter((one) => !(one.workspace === args.workspace && one.key === args.key)),
            );
            return null;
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
  await openApp(page);
}

const calls = (page: Page, command: string) =>
  page.evaluate(
    (name) =>
      (window as unknown as { __calls: Call[] }).__calls.filter((call) => call.command === name),
    command,
  );

/** How many documents the backup store holds: the text a session record never carries. */
const backupCount = (page: Page) =>
  page.evaluate(() => (JSON.parse(localStorage.getItem("__backups") ?? "[]") as unknown[]).length);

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
  await menuCommand(page, "File", "Open Folder…");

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

  await menuCommand(page, "Help", "Welcome");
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
  // Nothing but the session's own fields: no content, terminal, task or debug state. An
  // untitled tab is in there as a key and a name (ED-1.2), never as the text in it.
  expect(Object.keys(state).sort()).toEqual(
    [
      "active",
      "editAnyway",
      "expanded",
      "files",
      "focused",
      "folder",
      "layout",
      "markdown",
      "scroll",
      "selected",
      "untitled",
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

/**
 * ED-1.2. Before this, the session record held disk paths and nothing else: an untitled tab
 * came back only as whatever the backup store happened to list, out of order and never in
 * front, and a Markdown preview or an Edit Anyway choice did not come back at all.
 *
 * Here the two layers meet. The session owns identity, order and UI mode; the backup store
 * owns the characters -- and between them one untitled tab, not two.
 */
test("ED-1.2 an untitled tab, a preview and an Edit Anyway choice all come back", async ({
  page,
}) => {
  await desktop(page, {
    session: { folders: ["/work"], workspaces: [{ folder: "/work", files: [] }] },
    extraFiles: { "/work/notes.md": "# notes\n", "/work/locked.ts": "cannot be written" },
    readOnly: ["/work/locked.ts"],
    persist: true,
  });
  const markdownView = page.getByRole("group", { name: "Markdown view" });

  // A Markdown file, shown as its preview rather than its source.
  await entry(page, "notes.md").dblclick();
  await expect(markdownView.getByRole("button", { name: "Preview" })).toBeVisible();
  await markdownView.getByRole("button", { name: "Preview" }).click();
  await expect(markdownView.getByRole("button", { name: "Preview" })).toHaveAttribute(
    "aria-pressed",
    "true",
  );

  // A read-only file the user chooses to edit anyway.
  await entry(page, "locked.ts").dblclick();
  await expect(page.getByText("This file is read-only on disk.")).toBeVisible();
  await page.getByRole("button", { name: "Edit Anyway" }).click();
  await expect(page.getByText("This file is read-only on disk.")).toHaveCount(0);

  // And a document that has never been saved anywhere, with something typed into it.
  await menuCommand(page, "File", "New Text File");
  await fillEditor(page, "# a thought I had\n");
  await expect.poll(() => backupCount(page)).toBe(1);
  // The session has been told about all three.
  await expect
    .poll(async () => {
      const state = (await calls(page, "save_workspace_session")).at(-1)?.args.state as
        StoredWorkspace | undefined;
      return {
        untitled: state?.untitled?.map((tab) => tab.name),
        markdown: state?.markdown,
        editAnyway: state?.editAnyway,
        active: state?.active,
      };
    })
    .toEqual({
      untitled: ["Untitled-1"],
      markdown: [{ file: "/work/notes.md", mode: "preview" }],
      editAnyway: ["/work/locked.ts"],
      active: "untitled:1",
    });

  // The window dies the way a crash kills it: a reload, with nothing saved and no prompt.
  await page.reload();

  // The untitled tab is back, in front, with what was typed into it -- and once only: the
  // session put the tab there and the backup filled it in, rather than each making its own.
  await expect(page.getByRole("tab", { name: /Untitled-1/ })).toHaveCount(1);
  await expectText(page, "# a thought I had\n");
  // The Markdown file is still shown as a preview.
  await page.getByRole("tab", { name: /notes\.md/ }).click();
  await expect(markdownView.getByRole("button", { name: "Preview" })).toHaveAttribute(
    "aria-pressed",
    "true",
  );
  // And the read-only file is still unlocked: no notice, and the editor still takes typing.
  await page.getByRole("tab", { name: /locked\.ts/ }).click();
  await expectText(page, "cannot be written");
  await expect(page.getByText("This file is read-only on disk.")).toHaveCount(0);
  await expect.poll(async () => (await editorOptions(page))?.readOnly).toBe(false);
});

test("ED-1.2 an untitled tab with nothing typed into it still comes back", async ({ page }) => {
  await desktop(page, {
    session: { folders: ["/work"], workspaces: [{ folder: "/work", files: ["/work/a.ts"] }] },
    persist: true,
  });
  await expect(page.getByRole("tab", { name: /a\.ts/ })).toBeVisible();
  await menuCommand(page, "File", "New Text File");
  await expect(page.getByRole("tab", { name: /Untitled-1/ })).toBeVisible();
  await expect
    .poll(async () => {
      const state = (await calls(page, "save_workspace_session")).at(-1)?.args.state as
        StoredWorkspace | undefined;
      return state?.untitled?.length;
    })
    .toBe(1);
  // Nothing was typed, so there is nothing for the backup store to keep: the session record
  // is the only thing that knows this tab existed.
  expect(await backupCount(page)).toBe(0);

  await page.reload();
  await expect(page.getByRole("tab", { name: /Untitled-1/ })).toHaveCount(1);
  await expect(page.getByRole("tab", { name: /a\.ts/ })).toBeVisible();
});

test("ED-1.2 an untitled tab the session forgot is still rescued by its backup alone", async ({
  page,
}) => {
  // No session at all -- a development build's fallback folder, or a session file that was set
  // aside. The backup store is still the one copy of what was typed, and must still bring it
  // back: nothing here may depend on a session entry existing to pair with.
  await desktop(page, { defaultWorkspace: "/work", persist: true });
  await menuCommand(page, "File", "New Text File");
  await fillEditor(page, "orphaned, but not lost");
  await expect.poll(() => backupCount(page)).toBe(1);
  await page.evaluate(() => localStorage.removeItem("__session"));

  await page.reload();
  await expect(page.getByRole("tab", { name: /Untitled-1/ })).toHaveCount(1);
  await expectText(page, "orphaned, but not lost");
});

/**
 * ED-2.1: a file outside every folder, open when the window closed, comes back with its contents
 * and says on its tab that it is not in the folder.
 *
 * A grant dies with the process, so restoring a session that held such a tab called
 * `read_file_content` on a path nothing permitted: the read failed, the tab was dropped, and the
 * window said nothing. The file was still in the session and the user was given no reason for
 * its absence.
 *
 * What the permission itself does -- readable, and only readable -- is asserted natively in
 * `src-tauri/src/lib.rs`, where it lives. These three are what only the window can answer.
 */
test("ED-2.1 a restored session asks for its outside files once, for the whole list", async ({
  page,
}) => {
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [{ folder: "/work", files: ["/work/a.ts", "C:/elsewhere/notes.txt"] }],
    },
    outside: { "C:/elsewhere/notes.txt": "kept outside the folder" },
  });

  // Asked once, with every path the session held -- not once per file, and not only for the ones
  // the window judges to be outside: the native side is what decides that, against the root it
  // actually has open.
  await expect.poll(async () => (await calls(page, "restore_external_files")).length).toBe(1);
  const [asked] = await calls(page, "restore_external_files");
  expect(asked.args.paths).toEqual(["/work/a.ts", "C:/elsewhere/notes.txt"]);

  // And the tab has the file, not an empty editor.
  await expect(page.getByRole("tab", { name: /notes\.txt/ })).toHaveCount(1);
  await page.getByRole("tab", { name: /notes\.txt/ }).click();
  await expectText(page, "kept outside the folder");
});

test("ED-2.1 an outside file is marked on its tab, and one inside the folder is not", async ({
  page,
}) => {
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [{ folder: "/work", files: ["/work/a.ts", "C:/elsewhere/notes.txt"] }],
    },
    outside: { "C:/elsewhere/notes.txt": "kept outside the folder" },
  });

  const outsideTab = page.getByRole("tab", { name: /notes\.txt/ });
  await expect(outsideTab).toHaveCount(1);

  // The marker, and the whole path in its title: the name on the tab is exactly what makes the
  // two indistinguishable, and Reveal, the Explorer and Source Control cannot reach this one.
  const marker = outsideTab.locator("[data-outside-workspace]");
  await expect(marker).toHaveText("outside");
  await expect(marker).toHaveAttribute("title", /C:\/elsewhere\/notes\.txt/);

  // The file the folder holds carries no marker at all.
  await expect(
    page.getByRole("tab", { name: /a\.ts/ }).locator("[data-outside-workspace]"),
  ).toHaveCount(0);
});

test("ED-2.1 a file simply deleted since last time is still skipped without a word", async ({
  page,
}) => {
  // The regression this pairs with: reporting every file that failed to open, rather than only
  // the ones the native side said it refused, turned the ordinary "somebody deleted it between
  // two runs" case into a complaint -- and asking for permission at all crashed a restore in a
  // window whose build does not answer the new command.
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [{ folder: "/work", files: ["/work/a.ts", "/work/gone.ts", "/other/only.ts"] }],
    },
    missing: ["/work/gone.ts"],
    // `/other/only.ts` is on the fake disk and inside no open folder, so it needs permitting and
    // gets it: a second root's file must come back, not be mistaken for one that is gone.
    outside: { "/other/only.ts": "only" },
  });

  await expect(page.getByRole("tab", { name: /a\.ts/ })).toBeVisible();
  await expect(page.getByRole("tab", { name: /only\.ts/ })).toBeVisible();
  await expect(page.getByRole("tab", { name: /gone\.ts/ })).toHaveCount(0);
  await expect(appAlert(page)).toHaveCount(0);
});

test("ED-2.1 an outside file that cannot be permitted is named, not silently dropped", async ({
  page,
}) => {
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [{ folder: "/work", files: ["/work/a.ts", "C:/elsewhere/notes.txt"] }],
    },
    outside: { "C:/elsewhere/notes.txt": "kept outside the folder" },
    // As the native side answers once its bounded set is full.
    unrestorable: ["C:/elsewhere/notes.txt"],
  });

  // The file the folder holds is back, as it always was.
  await expect(page.getByRole("tab", { name: /a\.ts/ })).toHaveCount(1);
  // The other is not -- and the window names it and says why, rather than leaving its absence to
  // look like the user having closed it last time.
  await expect(page.getByRole("tab", { name: /notes\.txt/ })).toHaveCount(0);
  await expect(appAlert(page)).toContainText("could not be reopened");
  await expect(appAlert(page)).toContainText("C:/elsewhere/notes.txt");
});

test("WS-11.1 the window stays usable while a folder opens, and says what it is doing", async ({
  page,
}) => {
  // `open_folder_dialog` and `open_workspace` were synchronous `#[tauri::command]`s, which Tauri
  // runs on the UI thread. Entering a folder stops the previous workspace's debug adapters (up
  // to a two-second budget), tells its extension hosts, revokes its Local Git handles and starts
  // a watcher -- seconds of work with the window frozen behind it, unable to repaint or respond.
  await desktop(page, {
    session: { folders: ["/other", "/work"] },
    slowOpen: 1500,
  });

  await page.getByRole("tab", { name: "Welcome" }).click();
  await welcome(page).getByRole("button", { name: /^work/ }).click();

  // While the open is still in flight: the window says so rather than looking idle. A window
  // that no longer freezes has to speak, or "responsive" reads as "ignored my click".
  const busy = page.getByTestId("status-busy");
  await expect(busy).toHaveText(/Opening folder/);

  // And it is genuinely usable meanwhile -- not merely repainting. Opening the command palette
  // needs a keystroke handled and a dialog rendered, both of which a frozen UI thread cannot do.
  await page.keyboard.press("Control+Shift+p");
  const palette = page.getByRole("combobox", { name: /Search files or commands/ });
  await expect(palette).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(palette).toHaveCount(0);

  // The open then completes normally, and the message goes with it.
  await expect(entry(page, "a.ts")).toBeVisible();
  await expect(busy).toHaveCount(0);
});

test("WS-11.1 a folder that fails to open clears the message", async ({ page }) => {
  // `whileBusy` clears in a `finally`: a failed open must not leave the window claiming to be
  // opening a folder forever, which is worse than the freeze it replaced.
  await desktop(page, {
    session: { folders: ["/work", "/other"] },
    unopenable: ["/work"],
  });

  await welcome(page).getByRole("button", { name: /^work/ }).click();

  await expect(page.getByText(/Cannot open \/work/)).toBeVisible();
  await expect(page.getByTestId("status-busy")).toHaveCount(0);
});

test("ED-12.3 a view that no longer exists restores with the Explorer, not an empty sidebar", async ({
  page,
}) => {
  // `asLayout` checks the *shape* of a restored `sidebarView`, so `ext:gone.view` is well formed
  // and passes -- deliberately, since the extension may be reinstalled and should get its view
  // back. The Sidebar then had no panel for it and showed nothing at all, because every `ext:`
  // name was excluded from the Explorer as well. Falling back belongs here, not in the validator.
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [
        {
          folder: "/work",
          files: ["/work/a.ts"],
          active: "/work/a.ts",
          layout: { sidebarView: "ext:gone.view", sidebarOpen: true, panelOpen: false },
        } as StoredWorkspace,
      ],
    },
  });

  // The Explorer is shown, with the folder's files in it.
  await expect(entry(page, "a.ts")).toBeVisible();
  // And none of the text the placeholder used to carry for an unrecognised view.
  await expect(page.getByText(/are not connected yet/)).toHaveCount(0);
  await expect(page.getByText(/Use Explorer to browse files/)).toHaveCount(0);
});

test("ED-12.3 a view that does exist still wins over the Explorer", async ({ page }) => {
  // The fallback must not swallow the real panels: `claimedView` is the whole of the rule, so a
  // mistake there would show the Explorer for Debug as readily as for a view that has gone.
  await desktop(page, {
    session: {
      folders: ["/work"],
      workspaces: [
        {
          folder: "/work",
          files: ["/work/a.ts"],
          active: "/work/a.ts",
          layout: { sidebarView: "debug", sidebarOpen: true, panelOpen: false },
        } as StoredWorkspace,
      ],
    },
  });

  await expect(page.getByRole("complementary", { name: "Debug" })).toBeVisible();
  await expect(entry(page, "a.ts")).toHaveCount(0);
});
