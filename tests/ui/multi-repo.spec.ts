import { test, expect } from "@playwright/test";
import type { Page } from "@playwright/test";
import { openApp } from "./app-harness";
import { menuCommand } from "./editor-harness";

interface RepoScenario {
  status: string;
  branchInfo: string;
  branches: string;
  remotes: string;
  /** `rev-parse --git-common-dir` response, for grouping worktrees of one repository. */
  commonDir?: string;
  /** `worktree list --porcelain` response. */
  worktreeList?: string;
}

interface Scenario {
  workspace: string;
  repos: Record<string, Partial<RepoScenario>>;
  /** When set, `git_init_repo` fails with this message. */
  initError?: string;
  /** Path `pick_folder_dialog` returns the next time it is invoked. */
  pick?: string;
  /** Pre-seeds `localStorage["yavin.git.repos"]` before the app loads, for testing restore/migration. */
  seedStorage?: unknown;
  /**
   * When set, `git_watch_repo` fails -- which is how `GitRegistry` learns a repository is
   * unwatched and `isWatcherDown` becomes true (GIT-8.3).
   */
  watchError?: string;
}

function repo(branchName: string, status = ""): RepoScenario {
  return {
    status,
    branchInfo: `# branch.head ${branchName}\n`,
    branches: `refs/heads/${branchName}\n`,
    remotes: "",
  };
}

async function panel(page: Page, scenario: Scenario) {
  await page.addInitScript((s) => {
    if (s.seedStorage !== undefined)
      localStorage.setItem("yavin.git.repos", JSON.stringify(s.seedStorage));
    const calls: { command: string; args: Record<string, unknown> }[] = [];
    const ok = (stdout: string) => ({ stdout, stderr: "", code: 0, truncated: false });
    // Real native-event plumbing (mirrors terminal.spec.ts's proven pattern) --
    // needed to simulate a "git-changed" event from the new .git watcher.
    const callbacks: Record<number, (event: unknown) => void> = {};
    const listeners: Record<string, number[]> = {};
    let nextId = 1;
    Object.assign(window, {
      __calls: calls,
      __scenario: s,
      __emit: (event: string, payload: unknown) => {
        for (const id of listeners[event] ?? []) callbacks[id]?.({ event, id, payload });
      },
      __pick: s.pick ?? null,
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
            const event = args.event as string;
            (listeners[event] ??= []).push(args.handler as number);
            return nextId++;
          }
          if (command === "get_default_workspace") return s.workspace;
          if (command === "list_workspace_files")
            return {
              path: args.path as string,
              name: "work",
              is_dir: true,
              children: [],
            };
          if (command === "read_file_content") return "contents";
          if (command === "pick_folder_dialog") {
            const next = (window as unknown as { __pick: string | null }).__pick;
            (window as unknown as { __pick: string | null }).__pick = null;
            return next;
          }
          if (command === "open_folder_dialog")
            return (window as unknown as { __openFolder?: string }).__openFolder ?? null;
          if (command === "git_open_repo") {
            const path = args.path as string;
            const found = s.repos[path];
            if (!found) throw "This folder is not a Git repository.";
            // GIT-12.1: the identity comes back from the open, as the native side computes it.
            // `commonDir` is this fixture's way of saying which repository a worktree belongs to,
            // so it is the right source here -- and a worktree without one is its own repository,
            // exactly as the native fallback makes it.
            return { repoId: path, root: path, repositoryId: found.commonDir ?? path };
          }
          if (command === "git_init_repo") {
            if (s.initError) throw s.initError;
            const path = args.path as string;
            // A freshly initialised repository is empty: an unborn branch, nothing changed.
            s.repos[path] = {
              status: "",
              branchInfo: "# branch.head main\n",
              branches: "",
              remotes: "",
            };
            // Its own repository, with no siblings yet: identity is its own `.git` (GIT-12.1).
            return { repoId: path, root: path, repositoryId: `${path}/.git` };
          }
          if (command === "git_repo_state") return "";
          if (command === "git_watch_repo" && s.watchError) throw s.watchError;
          if (command === "git_exec") {
            const repoId = args.repoId as string;
            const found = s.repos[repoId] ?? {};
            const argv = (args.args as string[] | undefined) ?? [];
            if (argv[0] === "status")
              return ok(
                argv.includes("--porcelain=v2") ? (found.branchInfo ?? "") : (found.status ?? ""),
              );
            if (argv[0] === "for-each-ref") return ok(found.branches ?? "");
            if (argv[0] === "remote") return ok(found.remotes ?? "");
            if (argv[0] === "worktree" && argv[1] === "list") return ok(found.worktreeList ?? "");
            return ok("");
          }
          return null;
        },
      },
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
    });
  }, scenario);
  await openApp(page);
  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  const region = page.getByRole("complementary", { name: "Source control" });
  await expect(region).toBeVisible();
  // The repository switcher is off by default (only Changes and Graph show); every test
  // in this file exercises it, so turn it on the way a user would.
  await region.getByLabel("Source Control view options").click();
  await page.getByRole("menuitem", { name: "Repositories" }).click();
  // (Present in the DOM; it is hidden behind the "Initialize Repository" page when the
  // workspace is not a repository, so this checks existence rather than visibility.)
  await expect(region.locator("section[aria-label='Repositories']")).toHaveCount(1);
  return region;
}

const emit = (page: Page, event: string, payload: unknown) =>
  page.evaluate(
    ([name, data]) =>
      (window as unknown as { __emit: (e: string, p: unknown) => void }).__emit(
        name as string,
        data,
      ),
    [event, payload] as const,
  );

test("the workspace repository is tracked and shown without adding anything", async ({ page }) => {
  const region = await panel(page, {
    workspace: "/work",
    repos: { "/work": repo("main", " M a.ts\0") },
  });
  // Its branch is in the branch bar, and its row in the Repositories section.
  await expect(region.getByRole("button", { name: "Branches and remotes" })).toContainText("main");
  // The Repositories section always lists tracked repos, even just the one.
  await expect(region.getByRole("group", { name: "work" })).toBeVisible();
});

test("adding a repository folder tracks it, switches to it, and shows both in the switcher", async ({
  page,
}) => {
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": repo("main", " M a.ts\0"),
      "/other": repo("feature", " M b.ts\0 M c.ts\0"),
    },
    pick: "/other",
  });

  await region.getByTitle("Add Repository Folder").click();

  const workRow = region.getByRole("group", { name: "work" });
  const otherRow = region.getByRole("group", { name: "other" });
  await expect(workRow).toBeVisible();
  await expect(otherRow).toBeVisible();

  // Adding a repository makes it the active one.
  await expect(region.getByLabel("Commit message")).toBeVisible();
  await expect(region.getByText("feature").first()).toBeVisible();

  // Switching back to the workspace repo shows its own branch again.
  await workRow.getByRole("button").first().click();
  await expect(region.getByRole("group", { name: "work" })).toContainText("main");
});

test("a repository that fails to open surfaces the error instead of silently doing nothing", async ({
  page,
}) => {
  const region = await panel(page, {
    workspace: "/work",
    repos: { "/work": repo("main") },
    pick: "/not-a-repo",
  });
  await region.getByTitle("Add Repository Folder").click();
  await expect(region.getByText(/not a Git repository/)).toBeVisible();
});

test("removing a repository from the switcher stops tracking it", async ({ page }) => {
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": repo("main"),
      "/other": repo("feature"),
    },
    pick: "/other",
  });
  await region.getByTitle("Add Repository Folder").click();
  await expect(region.getByRole("group", { name: "other" })).toBeVisible();

  await region
    .getByRole("group", { name: "other" })
    .getByRole("button", { name: /Remove other/ })
    .click();
  await expect(region.getByRole("group", { name: "other" })).toHaveCount(0);
});

test("opening another folder shows only its repositories; going back brings the first's back", async ({
  page,
}) => {
  // The original bug: open folder A, then folder B, and Source Control still showed A.
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": repo("main", " M a.ts\0"),
      "/extra": repo("extra-branch"),
      "/other": repo("feature", " M b.ts\0"),
    },
    pick: "/extra",
  });
  await expect(region.getByRole("group", { name: "work" })).toContainText("main");
  // A repository added to this workspace by hand, which becomes the active one.
  await region.getByTitle("Add Repository Folder").click();
  await expect(region.getByRole("group", { name: "extra" })).toBeVisible();

  const openFolder = async (path: string) => {
    await page.evaluate((folder) => {
      (window as unknown as { __openFolder?: string }).__openFolder = folder;
    }, path);
    await menuCommand(page, "File", "Open Folder…");
  };
  const branchesOffered = async () => {
    await region.getByTitle("Branches and remotes").click();
    const options = await region.getByLabel("Switch branch").getByRole("option").allTextContents();
    await region.getByTitle("Branches and remotes").click();
    // The placeholder is not a branch.
    return options.map((option) => option.trim()).filter((option) => option !== "Choose branch");
  };
  const unwatched = () =>
    page.evaluate(
      () =>
        (window as unknown as { __calls: { command: string }[] }).__calls.filter(
          (call) => call.command === "git_unwatch_repo",
        ).length,
    );

  await openFolder("/other");
  // Only the new folder's repository, and it is the active one.
  await expect(region.getByRole("group", { name: "other" })).toBeVisible();
  await expect(region.getByRole("group", { name: "work" })).toHaveCount(0);
  await expect(region.getByRole("group", { name: "extra" })).toHaveCount(0);
  await expect.poll(branchesOffered).toEqual(["feature"]);
  // The folder left no longer watches its repositories.
  await expect.poll(unwatched).toBe(2);

  // A changes on disk while B is open: a late event from A's watcher refreshes nothing.
  const gitRunsIn = (repoId: string) =>
    page.evaluate(
      (id) =>
        (
          window as unknown as { __calls: { command: string; args: { repoId?: string } }[] }
        ).__calls.filter((call) => call.command === "git_exec" && call.args.repoId === id).length,
      repoId,
    );
  const runsInA = await gitRunsIn("/work");
  await emit(page, "git-changed", { repositoryId: "/work", kind: "head" });
  await page.waitForTimeout(300);
  expect(await gitRunsIn("/work")).toBe(runsInA);
  // B changes: B refreshes as it always has.
  const runsInB = await gitRunsIn("/other");
  await emit(page, "git-changed", { repositoryId: "/other", kind: "head" });
  await expect.poll(() => gitRunsIn("/other")).toBeGreaterThan(runsInB);

  // Back: the first folder's repositories, with the one chosen by hand still active.
  await openFolder("/work");
  await expect(region.getByRole("group", { name: "work" })).toBeVisible();
  await expect(region.getByRole("group", { name: "extra" })).toBeVisible();
  await expect(region.getByRole("group", { name: "other" })).toHaveCount(0);
  await expect.poll(branchesOffered).toEqual(["extra-branch"]);
  await expect.poll(unwatched).toBe(3);
});

test("a pre-worktree persisted repository list is restored and migrated on read", async ({
  page,
}) => {
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": repo("main"),
      "/other": repo("feature"),
    },
    // The schema this test seeds predates GitRegistry knowing about worktrees: a
    // plain array of repository root paths (see persistence.ts's migration).
    seedStorage: ["/work", "/other"],
  });

  // Both persisted repositories are restored -- /other was never opened through the
  // workspace or "Add Repository Folder" in this session, only found in storage.
  await expect(region.getByRole("group", { name: "work" })).toBeVisible();
  await expect(region.getByRole("group", { name: "other" })).toBeVisible();

  // Restoring rewrote the persisted value under the versioned schema.
  // Adopted by the workspace: remembered under its own key, and the shared one is gone.
  const persisted = await page.evaluate(() => localStorage.getItem("yavin.git.repos:file:///work"));
  expect(await page.evaluate(() => localStorage.getItem("yavin.git.repos"))).toBeNull();
  const parsed = JSON.parse(persisted ?? "null");
  expect(parsed.schemaVersion).toBe(1);
  expect(parsed.repositories).toHaveLength(2);
  expect(parsed.repositories.map((r: { worktrees: string[] }) => r.worktrees)).toEqual([
    ["/work"],
    ["/other"],
  ]);
});

test("a known-but-unopened worktree of the active repository can be opened from the switcher", async ({
  page,
}) => {
  const worktreeList = [
    "worktree /work",
    "HEAD abc123",
    "branch refs/heads/main",
    "",
    "worktree /work-feature",
    "HEAD abc123",
    "branch refs/heads/feature",
    "",
  ].join("\n");
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": { ...repo("main"), commonDir: "/work/.git", worktreeList },
      "/work-feature": { ...repo("feature"), commonDir: "/work/.git" },
    },
  });

  const workRow = region.getByRole("group", { name: "work" });
  await expect(workRow).toBeVisible();
  // Only /work has been opened; /work-feature is known (from worktree list) but not
  // tracked yet, so it shows as a collapsed "more worktrees" affordance, not its own row.
  await expect(region.getByRole("group", { name: "work-feature" })).toHaveCount(0);

  await region.getByText("1 more worktree").click();
  await region.getByRole("button", { name: "Open worktree /work-feature" }).click();

  // Opening it tracks it as its own row, grouped under the same repository (not
  // duplicated as an unrelated one), and it becomes the active worktree.
  await expect(region.getByRole("group", { name: "work-feature" })).toBeVisible();
  await expect(region.getByLabel("Commit message")).toBeVisible();
  await region.getByTitle("Branches and remotes").click();
  await expect(
    region.getByLabel("Switch branch").getByRole("option", { name: "feature" }),
  ).toHaveCount(1);
});

test("the activity bar badge aggregates changes across every open repository", async ({ page }) => {
  await panel(page, {
    workspace: "/work",
    repos: {
      "/work": repo("main", " M a.ts\0"),
      "/other": repo("feature", " M b.ts\0 M c.ts\0"),
    },
    pick: "/other",
  });
  const gitTab = page.getByTitle("Source Control (Ctrl+Shift+G)");
  await expect(gitTab).toContainText("1");

  await page
    .getByRole("complementary", { name: "Source control" })
    .getByTitle("Add Repository Folder")
    .click();
  await expect(gitTab).toContainText("3");
});

test("fetching in one worktree refreshes the shared branch list in a sibling worktree of the same repository", async ({
  page,
}) => {
  const worktreeList = [
    "worktree /work",
    "HEAD abc123",
    "branch refs/heads/main",
    "",
    "worktree /work-feature",
    "HEAD abc123",
    "branch refs/heads/feature",
    "",
  ].join("\n");
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": { ...repo("main"), commonDir: "/work/.git", worktreeList },
      "/work-feature": { ...repo("feature"), commonDir: "/work/.git" },
    },
  });

  // Open the sibling worktree too -- opening it via the switcher makes it active,
  // so the fetch below runs against /work-feature while /work sits in the
  // background, unopened-tab-wise but still tracked (this is the sibling case
  // the Git State & Synchronization plan's Section E/L targets).
  await region.getByText("1 more worktree").click();
  await region.getByRole("button", { name: "Open worktree /work-feature" }).click();
  await expect(region.getByLabel("Commit message")).toBeVisible();

  // "branchInfo" (status --porcelain=v2 --branch) is what carries ahead/behind --
  // the field a fetch's remote-tracking-ref update actually affects (fetch never
  // writes refs/heads/, so the separate local-branch-NAME-list call, for-each-ref,
  // is correctly NOT expected to increase here).
  const branchInfoCallsFor = (repoId: string) =>
    page.evaluate(
      (id) =>
        (
          window as unknown as {
            __calls: { command: string; args: { repoId?: string; args?: string[] } }[];
          }
        ).__calls.filter(
          (c) =>
            c.command === "git_exec" &&
            c.args.repoId === id &&
            c.args.args?.[0] === "status" &&
            c.args.args?.includes("--porcelain=v2"),
        ).length,
      repoId,
    );
  const before = await branchInfoCallsFor("/work");

  await region.getByTitle("Branches and remotes").click();
  await region.getByRole("button", { name: "Fetch" }).click();

  // /work-feature (the worktree that actually fetched) refreshing its own branch
  // field is Module 2's existing, unchanged behavior -- the new assertion is that
  // /work (a sibling of the same repository, never touched directly) also
  // re-fetches its branch info, because remote-tracking refs are repository-shared
  // and `sync.ts`'s SIBLING_INVALIDATES maps "fetch" to ["branch"] for siblings.
  await expect.poll(() => branchInfoCallsFor("/work")).toBeGreaterThan(before);
});

test("switching rapidly back and forth between two just-refreshed worktrees does not re-issue a full refresh for either", async ({
  page,
}) => {
  const worktreeList = [
    "worktree /work",
    "HEAD abc123",
    "branch refs/heads/main",
    "",
    "worktree /work-feature",
    "HEAD abc123",
    "branch refs/heads/feature",
    "",
  ].join("\n");
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": { ...repo("main"), commonDir: "/work/.git", worktreeList },
      "/work-feature": { ...repo("feature"), commonDir: "/work/.git" },
    },
  });

  const statusCallsFor = (repoId: string) =>
    page.evaluate(
      (id) =>
        (
          window as unknown as {
            __calls: { command: string; args: { repoId?: string; args?: string[] } }[];
          }
        ).__calls.filter(
          (c) => c.command === "git_exec" && c.args.repoId === id && c.args.args?.[0] === "status",
        ).length,
      repoId,
    );

  // /work is active and refreshed on open; open /work-feature too (becomes active).
  await region.getByText("1 more worktree").click();
  await region.getByRole("button", { name: "Open worktree /work-feature" }).click();
  await expect(region.getByLabel("Commit message")).toBeVisible();

  const workBefore = await statusCallsFor("/work");
  const featureBefore = await statusCallsFor("/work-feature");

  // Both worktrees were refreshed moments ago (well under the 5s freshness
  // window) -- switching back and forth should show their already-fresh cached
  // state immediately, not issue a redundant full refresh for either. Clicking
  // the row itself (not its Sync button, which stops propagation) fires the
  // row's onSelect -> gitRegistry.setActive.
  await region
    .getByRole("group", { name: "work", exact: true })
    .click({ position: { x: 5, y: 5 } });
  await region.getByTitle("Branches and remotes").click();
  // The checked-out branch is the selected one in the branch list: the switch actually landed.
  await expect(
    region.getByLabel("Switch branch").getByRole("option", { selected: true }),
  ).toHaveText("main");
  await region.getByRole("group", { name: "work-feature" }).click({ position: { x: 5, y: 5 } });
  await expect(
    region.getByLabel("Switch branch").getByRole("option", { selected: true }),
  ).toHaveText("feature");

  const workAfter = await statusCallsFor("/work");
  const featureAfter = await statusCallsFor("/work-feature");
  expect(workAfter).toBe(workBefore);
  expect(featureAfter).toBe(featureBefore);
});

test("a 'git-changed' stash event from the .git watcher refreshes every worktree of that repository", async ({
  page,
}) => {
  const worktreeList = [
    "worktree /work",
    "HEAD abc123",
    "branch refs/heads/main",
    "",
    "worktree /work-feature",
    "HEAD abc123",
    "branch refs/heads/feature",
    "",
  ].join("\n");
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": { ...repo("main"), commonDir: "/work/.git", worktreeList },
      "/work-feature": { ...repo("feature"), commonDir: "/work/.git" },
    },
  });
  await region.getByText("1 more worktree").click();
  await region.getByRole("button", { name: "Open worktree /work-feature" }).click();
  await expect(region.getByLabel("Commit message")).toBeVisible();

  const stashCallsFor = (repoId: string) =>
    page.evaluate(
      (id) =>
        (
          window as unknown as {
            __calls: { command: string; args: { repoId?: string; args?: string[] } }[];
          }
        ).__calls.filter(
          (c) => c.command === "git_exec" && c.args.repoId === id && c.args.args?.[0] === "stash",
        ).length,
      repoId,
    );
  const workBefore = await stashCallsFor("/work");
  const featureBefore = await stashCallsFor("/work-feature");

  // Simulates the real Rust watcher (git.rs's watch_repo) reporting an external
  // `git stash push` run from a terminal, another IDE, or a GUI client -- neither
  // worktree ran this through Yavin itself.
  await emit(page, "git-changed", { repositoryId: "/work/.git", kind: "stash" });

  await expect.poll(() => stashCallsFor("/work")).toBeGreaterThan(workBefore);
  await expect.poll(() => stashCallsFor("/work-feature")).toBeGreaterThan(featureBefore);
});

test("a 'git-changed' head event from the .git watcher refreshes only the worktree it names", async ({
  page,
}) => {
  const worktreeList = [
    "worktree /work",
    "HEAD abc123",
    "branch refs/heads/main",
    "",
    "worktree /work-feature",
    "HEAD abc123",
    "branch refs/heads/feature",
    "",
  ].join("\n");
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": { ...repo("main"), commonDir: "/work/.git", worktreeList },
      "/work-feature": { ...repo("feature"), commonDir: "/work/.git" },
    },
  });
  await region.getByText("1 more worktree").click();
  await region.getByRole("button", { name: "Open worktree /work-feature" }).click();
  await expect(region.getByLabel("Commit message")).toBeVisible();

  const branchInfoCallsFor = (repoId: string) =>
    page.evaluate(
      (id) =>
        (
          window as unknown as {
            __calls: { command: string; args: { repoId?: string; args?: string[] } }[];
          }
        ).__calls.filter(
          (c) =>
            c.command === "git_exec" &&
            c.args.repoId === id &&
            c.args.args?.[0] === "status" &&
            c.args.args?.includes("--porcelain=v2"),
        ).length,
      repoId,
    );
  const workBefore = await branchInfoCallsFor("/work");
  const featureBefore = await branchInfoCallsFor("/work-feature");

  // Simulates an external `git switch`/`checkout`/commit moving /work's own HEAD
  // -- a per-worktree event, so only /work should refresh, never /work-feature.
  await emit(page, "git-changed", {
    repositoryId: "/work/.git",
    kind: "head",
    worktreeRoot: "/work",
  });

  await expect.poll(() => branchInfoCallsFor("/work")).toBeGreaterThan(workBefore);
  // Give the (intentionally absent) sibling refresh a moment to have happened if
  // it were going to, then confirm it didn't.
  await page.waitForTimeout(200);
  expect(await branchInfoCallsFor("/work-feature")).toBe(featureBefore);
});

test("regaining window focus re-fetches the active repository's knownWorktrees", async ({
  page,
}) => {
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": {
        ...repo("main"),
        commonDir: "/work/.git",
        worktreeList: ["worktree /work", "HEAD abc123", "branch refs/heads/main", ""].join("\n"),
      },
    },
  });
  // No other worktree is known yet -- the affordance only appears once one is.
  await expect(region.getByText(/more worktree/)).toHaveCount(0);

  const worktreeListCalls = () =>
    page.evaluate(
      () =>
        (
          window as unknown as { __calls: { command: string; args: { args?: string[] } }[] }
        ).__calls.filter(
          (c) =>
            c.command === "git_exec" &&
            c.args.args?.[0] === "worktree" &&
            c.args.args?.[1] === "list",
        ).length,
    );
  const before = await worktreeListCalls();

  // Simulates a worktree having been added externally (a terminal `git worktree
  // add`) since /work was opened -- the scenario's own git_exec mock now reports
  // it, but only a fresh `worktree list --porcelain` call will discover it.
  await page.evaluate((list) => {
    interface ScenarioLike {
      repos: Record<string, { worktreeList?: string }>;
    }
    const scenario = (window as unknown as { __scenario?: ScenarioLike }).__scenario;
    if (scenario) scenario.repos["/work"].worktreeList = list;
  }, ["worktree /work", "HEAD abc123", "branch refs/heads/main", "", "worktree /work-feature", "HEAD abc123", "branch refs/heads/feature", ""].join("\n"));

  await page.evaluate(() => window.dispatchEvent(new Event("focus")));

  await expect.poll(worktreeListCalls).toBeGreaterThan(before);
  await expect(region.getByText("1 more worktree")).toBeVisible();
});

test("a rapid burst of 'git-changed' events (analogous to a burst of file saves) dedupes to one Git process, not one per event", async ({
  page,
}) => {
  const region = await panel(page, {
    workspace: "/work",
    repos: { "/work": { ...repo("main"), commonDir: "/work/.git" } },
  });
  await expect(region.getByLabel("Commit message")).toBeVisible();

  const stashCalls = () =>
    page.evaluate(
      () =>
        (
          window as unknown as { __calls: { command: string; args: { args?: string[] } }[] }
        ).__calls.filter((c) => c.command === "git_exec" && c.args.args?.[0] === "stash").length,
    );
  const before = await stashCalls();

  // Five external stash changes landing back-to-back, all within a single
  // synchronous browser-side loop (not five separate round trips, which would
  // give each refresh() call time to fully settle before the next event fires)
  // -- the watcher's own 300ms debounce would normally coalesce these into one
  // Rust-side event already; this proves the TS-side in-flight guard
  // independently dedupes them too, even in the worst case where the Rust side
  // reported them separately.
  await page.evaluate(() => {
    const win = window as unknown as { __emit: (e: string, p: unknown) => void };
    for (let i = 0; i < 5; i++) {
      win.__emit("git-changed", { repositoryId: "/work/.git", kind: "stash" });
    }
  });

  await expect.poll(() => stashCalls()).toBeGreaterThan(before);
  // Give any would-be extra processes a moment to have fired, then confirm the
  // burst landed as one dedup'd fetch, not five independent ones.
  await page.waitForTimeout(200);
  expect(await stashCalls()).toBe(before + 1);
});

test("switching the active repository closes a diff view from the previously-active repository", async ({
  page,
}) => {
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": repo("main", " M a.ts\0"),
      "/other": repo("feature", " M b.ts\0"),
    },
    pick: "/other",
  });

  await region.getByText("a.ts").click();
  const diffView = page.locator("section[aria-label='Git diff editor']");
  await expect(diffView).toBeVisible();

  // Add and switch to a second repository -- this must not leave the first
  // repository's diff (with its live, functioning hunk-staging buttons)
  // displayed and operable while every other surface shows the new repository.
  await region.getByTitle("Add Repository Folder").click();
  await expect(region.getByRole("group", { name: "other" })).toBeVisible();

  await expect(diffView).toHaveCount(0);
});

test("switching the active repository clears a pending discard-undo offer", async ({ page }) => {
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": repo("main", " M a.ts\0"),
      "/other": repo("feature", " M b.ts\0"),
    },
    pick: "/other",
  });
  await region.getByRole("button", { name: /Discard \/work\/a\.ts/ }).click();
  // ED-4.3: the app's own dialog asks, so there is no `window.confirm` left to stub out.
  await page
    .getByRole("dialog", { name: "Discard changes" })
    .getByRole("button", { name: "Discard Changes" })
    .click();

  await expect(region.getByText("Undo last discard")).toBeVisible();

  // Switching to a different repository must clear the offer -- its own "Undo"
  // button resolves the active repository fresh at click time, so leaving it
  // set here risks applying the previous repository's recovered content
  // against whichever repository is now active.
  await region.getByTitle("Add Repository Folder").click();
  await expect(region.getByRole("group", { name: "other" })).toBeVisible();

  await expect(region.getByText("Undo last discard")).toHaveCount(0);
});

/**
 * A focus regain refreshes the active repository fully and a background one with one status.
 *
 * This test used to assert the same split for the five-second *poll*, which is the GIT-8.3
 * finding: with healthy watchers there is now no poll at all, and the two new tests at the
 * bottom of this file pin that. The split itself still exists and still matters -- it is what
 * takes a focus regain across 13 worktrees from 78 git calls to 6 + 12 -- so what changed here
 * is which event the tally is taken across, not what is being asserted about it.
 */
test("a focus regain refreshes the active repository fully but a background one with a single status", async ({
  page,
}) => {
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": repo("main", " M a.ts\0"),
      "/other": repo("feature", " M b.ts\0"),
    },
    pick: "/other",
  });
  await region.getByTitle("Add Repository Folder").click();
  // "/other" is now active; "/work" is a background repository.
  await expect(region.getByRole("group", { name: "other" })).toBeVisible();

  const tally = () =>
    page.evaluate(() => {
      const calls = (
        window as unknown as {
          __calls: { command: string; args: { repoId?: string; args?: string[] } }[];
        }
      ).__calls;
      const count = (repoId: string, sub: string) =>
        calls.filter(
          (c) => c.command === "git_exec" && c.args.repoId === repoId && c.args.args?.[0] === sub,
        ).length;
      return {
        workStatus: count("/work", "status"),
        workRefs: count("/work", "for-each-ref"),
        otherStatus: count("/other", "status"),
        otherRefs: count("/other", "for-each-ref"),
      };
    });

  const before = await tally();
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  // The refreshes are silent, so there is no loading state to wait on -- only the calls.
  await expect.poll(async () => (await tally()).otherStatus).toBeGreaterThan(before.otherStatus);
  await page.waitForTimeout(300);
  const after = await tally();

  // Background: only the porcelain-v1 status; nothing else. Its `.git` watcher reports the rest.
  expect(after.workRefs).toBe(before.workRefs);
  expect(after.workStatus - before.workStatus).toBe(1);
  // Active: the full six-field refresh (two status calls plus branches).
  expect(after.otherRefs - before.otherRefs).toBe(1);
  expect(after.otherStatus - before.otherStatus).toBe(2);
});

test("a workspace folder that is not a repository does not show an error next to a tracked repository", async ({
  page,
}) => {
  const region = await panel(page, {
    workspace: "/plain-folder",
    repos: { "/work": repo("main", " M a.ts\0") },
    seedStorage: ["/work"],
  });
  await expect(region.getByRole("group", { name: "work" })).toBeVisible();
  await expect(region.getByText(/not a Git repository/)).toHaveCount(0);
});

test("a workspace folder that is not a repository says so when nothing else is tracked", async ({
  page,
}) => {
  const region = await panel(page, { workspace: "/plain-folder", repos: {} });
  await expect(region.getByText(/not a Git repository/).first()).toBeVisible();
});

test("a folder that is not a repository offers to initialise one", async ({ page }) => {
  const region = await panel(page, { workspace: "/plain-folder", repos: {} });
  await expect(region.getByText(/not a Git repository/).first()).toBeVisible();
  // Nothing of the normal panel is offered until there is a repository.
  await expect(region.getByLabel("Commit message")).toHaveCount(0);

  await region.getByRole("button", { name: "Initialize Repository" }).click();

  // `git init` ran in the open folder, and the folder is now tracked like any repository.
  const calls = await page.evaluate(() =>
    (
      window as unknown as { __calls: { command: string; args: Record<string, unknown> }[] }
    ).__calls.filter((c) => c.command === "git_init_repo"),
  );
  expect(calls).toHaveLength(1);
  expect(calls[0].args.path).toBe("/plain-folder");
  await expect(region.getByLabel("Commit message")).toBeVisible();
  await expect(region.getByRole("button", { name: "Initialize Repository" })).toHaveCount(0);
});

test("a failed initialisation explains why and keeps offering it", async ({ page }) => {
  const region = await panel(page, {
    workspace: "/plain-folder",
    repos: {},
    initError: "This folder is already inside a Git repository.",
  });
  await region.getByRole("button", { name: "Initialize Repository" }).click();
  await expect(region.getByText(/already inside a Git repository/)).toBeVisible();
  await expect(region.getByRole("button", { name: "Initialize Repository" })).toBeEnabled();
});

test("a folder that is already a repository never shows the initialise page", async ({ page }) => {
  const region = await panel(page, { workspace: "/work", repos: { "/work": repo("main") } });
  await expect(region.getByLabel("Commit message")).toBeVisible();
  await expect(region.getByRole("button", { name: "Initialize Repository" })).toHaveCount(0);
});

test("switching A → B → A → B → C → A, and ten more times, leaves only the last folder's Git alive", async ({
  page,
}) => {
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": repo("main"),
      "/other": repo("feature"),
      "/third": repo("third-branch"),
    },
  });
  await expect(region.getByRole("group", { name: "work" })).toBeVisible();
  const openFolder = async (path: string) => {
    await page.evaluate((folder) => {
      (window as unknown as { __openFolder?: string }).__openFolder = folder;
    }, path);
    await menuCommand(page, "File", "Open Folder…");
  };
  const workspace = () =>
    page.evaluate(() => {
      const manager = (
        window as unknown as {
          __yavinWorkspaces: {
            current(): { folders: string[]; generation: number; isActive(): boolean };
            lastSwitch(): { closeMs: number; openMs: number };
          };
        }
      ).__yavinWorkspaces;
      const current = manager.current();
      return {
        folders: current.folders,
        generation: current.generation,
        active: current.isActive(),
        timing: manager.lastSwitch(),
      };
    });
  /** The repositories still watched: every watch replayed, less every unwatch. */
  const watched = () =>
    page.evaluate(() => {
      const live = new Set<string>();
      for (const call of (
        window as unknown as {
          __calls: { command: string; args: { repositoryId?: string } }[];
        }
      ).__calls) {
        if (call.command === "git_watch_repo") live.add(call.args.repositoryId!);
        if (call.command === "git_unwatch_repo") live.delete(call.args.repositoryId!);
      }
      return [...live];
    });
  const closedAll = () =>
    page.evaluate(
      () =>
        (window as unknown as { __calls: { command: string }[] }).__calls.filter(
          (call) => call.command === "terminal_close_all",
        ).length,
    );

  const startGeneration = (await workspace()).generation;
  const closesBefore = await closedAll();
  const sequence = ["/other", "/work", "/other", "/third", "/work"];
  for (const folder of sequence) await openFolder(folder);
  await expect.poll(async () => (await workspace()).folders).toEqual(["/work"]);
  await expect(region.getByRole("group", { name: "work" })).toBeVisible();
  await expect(region.getByRole("group", { name: "other" })).toHaveCount(0);
  await expect(region.getByRole("group", { name: "third" })).toHaveCount(0);
  await expect.poll(watched).toEqual(["/work"]);
  const after = await workspace();
  expect(after.active).toBe(true);
  expect(after.generation).toBeGreaterThan(startGeneration);

  // Ten more round trips: nothing accumulates.
  for (let round = 0; round < 5; round++) {
    await openFolder("/other");
    await expect.poll(async () => (await workspace()).folders).toEqual(["/other"]);
    await openFolder("/work");
    await expect.poll(async () => (await workspace()).folders).toEqual(["/work"]);
  }
  await expect.poll(watched).toEqual(["/work"]);
  // One repository row: the Repositories section lists nothing of the folders left.
  await expect(region.locator("section[aria-label='Repositories']").getByRole("group")).toHaveCount(
    1,
  );
  // Leaving a workspace detaches its terminals' views; it does not close its terminals
  // (TERMINAL-03): they are the workspace's, kept for its return, and end with the window.
  expect((await closedAll()) - closesBefore).toBe(0);

  const timing = (await workspace()).timing;
  console.log(
    `workspace switch: close ${timing.closeMs.toFixed(1)} ms, open ${timing.openMs.toFixed(1)} ms`,
  );
  expect(timing.closeMs + timing.openMs).toBeLessThan(1000);
});

test("GIT-12.1 a 'worktrees' event re-reads the worktree list without refreshing any status", async ({
  page,
}) => {
  // `git worktree add` run from a terminal writes `<common>/worktrees/<name>` and nothing else:
  // no ref moves and no file changes. Before this the window learned about it only on focus
  // regain, so a worktree added while Yavin had focus stayed invisible until the user clicked
  // away and back.
  const worktreeList = [
    "worktree /work",
    "HEAD abc123",
    "branch refs/heads/main",
    "",
    "worktree /work-feature",
    "HEAD abc123",
    "branch refs/heads/feature",
    "",
  ].join("\n");
  const region = await panel(page, {
    workspace: "/work",
    repos: { "/work": { ...repo("main"), commonDir: "/work/.git", worktreeList } },
  });
  await expect(region.getByLabel("Commit message")).toBeVisible();

  const callsOf = (first: string) =>
    page.evaluate(
      (argv0) =>
        (
          window as unknown as {
            __calls: { command: string; args: { repoId?: string; args?: string[] } }[];
          }
        ).__calls.filter((c) => c.command === "git_exec" && c.args.args?.[0] === argv0).length,
      first,
    );
  const listBefore = await callsOf("worktree");
  const statusBefore = await callsOf("status");

  await emit(page, "git-changed", { repositoryId: "/work/.git", kind: "worktrees" });

  // The list is re-read.
  await expect.poll(() => callsOf("worktree")).toBeGreaterThan(listBefore);
  // And nothing else is: a `status` here would mean every worktree pays for an event that
  // changed no file. This is the assertion that the empty `fields` list in WATCHER_INVALIDATES
  // is real behaviour and not just a table entry.
  expect(await callsOf("status")).toBe(statusBefore);
});

test("GIT-12.1 a worktree added outside Yavin appears in the switcher without a focus change", async ({
  page,
}) => {
  // What the user sees, rather than which Git commands ran. The first list has one worktree; the
  // event arrives and the second list has two, so the switcher gains the sibling.
  const region = await panel(page, {
    workspace: "/work",
    repos: {
      "/work": {
        ...repo("main"),
        commonDir: "/work/.git",
        worktreeList: ["worktree /work", "HEAD abc123", "branch refs/heads/main", ""].join("\n"),
      },
    },
  });
  await expect(region.getByLabel("Commit message")).toBeVisible();
  await expect(region.getByText("1 more worktree")).toHaveCount(0);

  // The repository now has a sibling, as `git worktree add` in a terminal would leave it. The
  // stub reads `__scenario` on every call, so changing it is how "the world changed" is spelled.
  await page.evaluate((list) => {
    (
      window as unknown as { __scenario: { repos: Record<string, { worktreeList?: string }> } }
    ).__scenario.repos["/work"].worktreeList = list;
  }, ["worktree /work", "HEAD abc123", "branch refs/heads/main", "", "worktree /work-feature", "HEAD abc123", "branch refs/heads/feature", ""].join("\n"));
  await emit(page, "git-changed", { repositoryId: "/work/.git", kind: "worktrees" });

  await expect(region.getByText("1 more worktree")).toBeVisible();
});

/**
 * GIT-8.3: nothing is polled while the watchers are healthy.
 *
 * The panel ran an unconditional five-second `setInterval` over every open repository. Measured
 * at the time: 10 worktrees cost 60 Git processes per tick. The watchers already report every
 * change, so an idle minute should cost nothing at all.
 *
 * Counted through the recorded `git_exec` calls rather than by intercepting IPC, and with
 * Playwright's clock so a minute passes in the test rather than in the suite.
 */
test("GIT-8.3 an idle minute costs no git calls while the watchers are healthy", async ({
  page,
}) => {
  await page.clock.install();
  await panel(page, {
    workspace: "/work",
    repos: { "/work": repo("main"), "/work-feature": repo("feature") },
  });
  const gitCalls = () =>
    page.evaluate(
      () =>
        (window as unknown as { __calls: { command: string }[] }).__calls.filter(
          (call) => call.command === "git_exec",
        ).length,
    );

  // Let the initial load settle: what is being measured is the *idle* cost, not the first one.
  await page.clock.runFor(2_000);
  await page.waitForTimeout(300);
  const settled = await gitCalls();

  // A minute of nothing happening. Before this change that was twelve ticks of `status` for
  // every open repository.
  await page.clock.runFor(60_000);
  await page.waitForTimeout(300);
  expect(await gitCalls()).toBe(settled);
});

/**
 * GIT-8.3: a repository whose watcher failed to start is still refreshed -- on a slow timer.
 *
 * The fallback stays rather than trusting the watchers completely: `git_watch_repo` can fail,
 * `GitRegistry` already records that, and a repository with no refresh at all is worse than one
 * refreshed once a minute. What must not happen is the old five-second poll coming back.
 */
test("GIT-8.3 a repository with no watcher is polled once a minute, not every five seconds", async ({
  page,
}) => {
  await page.clock.install();
  await panel(page, {
    workspace: "/work",
    repos: { "/work": repo("main") },
    watchError: "the watcher could not start",
  });
  const gitCalls = () =>
    page.evaluate(
      () =>
        (window as unknown as { __calls: { command: string }[] }).__calls.filter(
          (call) => call.command === "git_exec",
        ).length,
    );

  await page.clock.runFor(2_000);
  await page.waitForTimeout(300);
  const settled = await gitCalls();

  // Ten seconds: two ticks of the old five-second poll, and not yet one of the new timer.
  await page.clock.runFor(10_000);
  await page.waitForTimeout(300);
  expect(await gitCalls()).toBe(settled);

  // Past the minute, the fallback runs -- and because this repository has no watcher it is a
  // full refresh, not the single `entries` call a watched one would get.
  await page.clock.runFor(55_000);
  await page.waitForTimeout(300);
  expect(await gitCalls()).toBeGreaterThan(settled);
});
