import { test, expect } from "@playwright/test";
import type { Locator, Page } from "@playwright/test";
import { openApp } from "./app-harness";
import { appAlert, fillEditor } from "./editor-harness";

/** What the fake Git reports; tests mutate it and refresh to move the repository on. */
interface Scenario {
  status: string;
  branchInfo: string;
  branches: string;
  remotes: string;
  state: string;
  fail: Record<string, string>;
  /** What `git_probe_worktree` reports: is the worktree's folder still usable? */
  probe: "ready" | "missing" | "invalid";
  /** What `recovery_report` returns at startup; nothing to report when absent. */
  recovery?: unknown;
  /**
   * GIT-12.3: whether the fake Git's status output is flagged as not valid UTF-8, as the native
   * side flags it. Only with this set does a U+FFFD in a path mean the name is unreadable.
   */
  statusNotUtf8?: boolean;
  /** What `git_stale_lock` finds: a leftover `index.lock`, or none when absent (GIT-03). */
  lock?: {
    present: boolean;
    removable: boolean;
    ageSeconds: number;
    reason: string;
  } | null;
}

const diverged = "# branch.head main\n# branch.upstream origin/main\n# branch.ab +2 -3\n";
const behind = "# branch.head main\n# branch.upstream origin/main\n# branch.ab +0 -1\n";
const unpublished = "# branch.head feature\n";

async function panel(page: Page, scenario: Partial<Scenario> = {}) {
  await page.addInitScript((partial) => {
    const state: Scenario = {
      status: "",
      branchInfo: "# branch.head main\n# branch.upstream origin/main\n# branch.ab +0 -0\n",
      branches: "refs/heads/main\nrefs/heads/feature\n",
      remotes: "",
      state: "",
      fail: {},
      probe: "ready",
      ...partial,
    };
    const calls: { command: string; args: Record<string, unknown>; action: string | null }[] = [];
    const entries: Record<string, boolean> = { "/work": true, "/work/file.ts": false };
    const node = (path: string) => ({
      path,
      name: path.slice(path.lastIndexOf("/") + 1),
      is_dir: entries[path],
      children: null as unknown,
    });
    const ok = (stdout: string, notUtf8 = false) => ({
      stdout,
      stderr: "",
      code: 0,
      truncated: false,
      stdout_not_utf8: notUtf8,
    });
    // Real native-event plumbing (mirrors terminal.spec.ts's/multi-repo.spec.ts's
    // proven pattern) -- needed to simulate a "resource-changes" batch from the
    // general filesystem watcher.
    const callbacks: Record<number, (event: unknown) => void> = {};
    const listeners: Record<string, number[]> = {};
    let nextId = 1;
    Object.assign(window, {
      __calls: calls,
      __scenario: state,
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
          if (command === "plugin:event|listen") {
            const event = args.event as string;
            (listeners[event] ??= []).push(args.handler as number);
            return nextId++;
          }
          const actionOfInline = (cmd: string, a: Record<string, unknown>): string | null => {
            if (cmd === "git_repo_state") return "state";
            if (cmd !== "git_exec") return null;
            const argv = (a.args as string[] | undefined) ?? [];
            switch (argv[0]) {
              case "status":
                return argv.includes("--porcelain=v2") ? "branchInfo" : "status";
              case "for-each-ref":
                return "branches";
              case "remote":
                return "remotes";
              case "fetch":
                return "fetch";
              case "pull":
                if (argv.includes("--ff-only")) return "pull";
                return argv.includes("--rebase") ? "pullRebase" : "pullMerge";
              case "push":
                return argv.includes("--set-upstream") ? "publish" : "push";
              case "rebase":
              case "merge":
              case "cherry-pick":
              case "revert":
              // GIT-12.2: an interrupted patch application resolves the same three ways.
              case "am":
                if (argv.includes("--abort")) return "abort";
                return argv.includes("--skip") ? "skip" : "continue";
              // GIT-12.2: leaving a bisect is `bisect reset`, not a flag, but it is the same
              // user action -- the banner's one button -- so it is tagged as one.
              case "bisect":
                return argv.includes("reset") ? "abort" : null;
              case "add":
                return "stage";
              case "restore":
                // `--worktree` restores the file itself (Discard); `--staged` unstages.
                return argv.includes("--worktree") ? "discard" : "unstage";
              case "rm":
                return "unstage";
              case "commit":
                return "commit";
              case "switch":
                return argv.includes("-c") ? "branch" : "switch";
              case "branch":
                return "deleteBranch";
              default:
                return argv[0] ?? null;
            }
          };
          const action = actionOfInline(command, args);
          calls.push({ command, args, action });
          if (command === "get_default_workspace") return "/work";
          if (command === "recovery_report") return state.recovery ?? null;
          if (command === "list_workspace_files")
            return { ...node(args.path as string), children: [node("/work/file.ts")] };
          if (command === "read_file_content") return "contents";
          if (command === "git_open_repo") return { repoId: "/work", root: "/work" };
          if (command === "git_repo_state") return state.state;
          if (command === "git_probe_worktree") return state.probe;
          if (command === "git_exec") {
            const argvForFailure = (args.args as string[] | undefined) ?? [];
            // A force delete (-D) always succeeds in this mock even if a plain -d
            // was set up to fail (Git's own two-tier safety, not something this
            // scenario needs a second, separate failure map to express).
            // A discard that Git cannot do for one file: named by path, like a real failure
            // (a file held open, or read-only), so a partial Discard All can be tested.
            if (action === "discard") {
              const failing =
                (window as unknown as { __failDiscard?: string[] }).__failDiscard ?? [];
              const named = argvForFailure.slice(argvForFailure.indexOf("--") + 1);
              if (named.some((path) => failing.includes(`/work/${path}`)))
                throw "Permission denied";
            }
            const forcedBranchDelete = action === "deleteBranch" && argvForFailure.includes("-D");
            const failure = action && !forcedBranchDelete ? state.fail[action] : undefined;
            if (failure) throw failure;
            if (action === "status") return ok(state.status, state.statusNotUtf8 === true);
            if (action === "branchInfo") return ok(state.branchInfo);
            if (action === "branches") return ok(state.branches);
            if (action === "remotes") return ok(state.remotes);
            if (action === "symbolic-ref") return ok("main\n");
            // A successful continue really does end the interrupted operation --
            // mutating state here (as a side effect of the call itself, not
            // before it) means abortOrContinue's own state() lookup still sees
            // "merge" (deciding which op to continue) while guarded()'s later
            // post-op refresh sees the now-cleared state, exactly like real Git.
            if (action === "continue") state.state = "";
            // Simulates skip having been the sequence's last remaining commit -- the
            // operation completes as a side effect of the skip call itself, exactly
            // like a completing continue (same reasoning as above).
            if (action === "skip") {
              state.state = "";
              state.status = "";
            }
            // A "fetch" hangs until either the test resolves it or git_cancel_repo
            // is called, simulating the real Rust cancellation path rejecting an
            // in-flight/lock-queued call with the literal string "Cancelled".
            if (
              action === "fetch" &&
              (window as unknown as { __holdFetch?: boolean }).__holdFetch
            ) {
              return new Promise((_resolve, reject) => {
                (
                  window as unknown as { __pendingFetch?: (reason: unknown) => void }
                ).__pendingFetch = reject;
              });
            }
            return ok("");
          }
          if (command === "git_cancel_repo") {
            const pending = (window as unknown as { __pendingFetch?: (reason: unknown) => void })
              .__pendingFetch;
            if (pending) {
              pending("Cancelled");
              (window as unknown as { __pendingFetch?: unknown }).__pendingFetch = undefined;
            }
            return null;
          }
          // Discard keeps a native copy of the file's bytes so it can be undone (GIT-04).
          if (command === "discard_copy_save") {
            const w = window as unknown as { __copies?: string[] };
            (w.__copies ??= []).push(args.path as string);
            return `token-for-${args.path as string}`;
          }
          if (command === "discard_copy_restore") {
            const w = window as unknown as { __restored?: string[] };
            (w.__restored ??= []).push(args.path as string);
            return null;
          }
          if (command === "discard_copy_clear") return null;
          // GIT-11.2: deleting an untracked file. `permanent` is recorded too, because which of
          // the two acts this is -- the Recycle Bin or gone for good -- is the point.
          if (command === "delete_path") {
            const w = window as unknown as {
              __deleted?: { path: string; permanent: boolean }[];
              __failDelete?: string[];
            };
            if (w.__failDelete?.includes(args.path as string)) throw "Permission denied";
            (w.__deleted ??= []).push({
              path: args.path as string,
              permanent: args.permanent as boolean,
            });
            return null;
          }
          // A leftover index.lock: what the scenario says is there, and removing it (GIT-03).
          if (command === "git_stale_lock")
            return state.lock ?? { present: false, removable: false, ageSeconds: 0, reason: "" };
          if (command === "git_remove_stale_lock") {
            state.lock = null;
            return "Removed the leftover lock file. Try the operation again.";
          }
          if (command === "write_file_guarded") {
            const w = window as unknown as { __writes?: string[]; __failWrite?: string[] };
            (w.__writes ??= []).push(args.path as string);
            if (w.__failWrite?.includes(args.path as string)) throw "Permission denied";
            return null;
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
  return region;
}

/** Opens the Branches & remotes drawer, where the remote actions live. */
async function drawer(page: Page) {
  await page.getByTitle("Branches and remotes").click();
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

/** Every argument of the last `git_exec` whose first positional was `subcommand`. */
const gitArgv = (page: Page, subcommand: string) =>
  page.evaluate(
    (name) =>
      (window as unknown as { __calls: { command: string; args: { args?: string[] } }[] }).__calls
        .filter((call) => call.command === "git_exec" && call.args.args?.[0] === name)
        .at(-1)?.args.args ?? [],
    subcommand,
  );

const gitCalls = (page: Page, action: string) =>
  page.evaluate(
    (name) =>
      (
        window as unknown as {
          __calls: { command: string; args: Record<string, unknown>; action: string | null }[];
        }
      ).__calls.filter((call) => call.action === name).length,
    action,
  );

async function update(page: Page, changes: Partial<Scenario>) {
  await page.evaluate((next) => {
    Object.assign((window as unknown as { __scenario: Scenario }).__scenario, next);
  }, changes);
  await page.getByTitle("Refresh Status").click();
}

/** The Commit button, whatever it currently says it will do. */
const COMMIT_BUTTON = /^(Commit( all \d+| \d+ staged)?|Amend last commit)$/;

/** The single list (every file once, a checkbox for its staging), instead of the default groups. */
async function oneList(region: Locator) {
  await region.getByRole("button", { name: "Show as One List" }).click();
  await expect(region.getByRole("button", { name: "Group by Staged" })).toBeVisible();
}

test("a diverged branch offers rebase and merge instead of a fast-forward pull", async ({
  page,
}) => {
  const region = await panel(page, { branchInfo: diverged });
  await drawer(page);

  await expect(region.getByText(/Diverged: 2 local and 3 remote commits/)).toBeVisible();
  await expect(region.getByText(/Neither choice stashes your work/)).toBeVisible();

  // The fast-forward pull stays visible but cannot run, so the state is explained rather than hidden.
  const pull = region.getByRole("button", { name: "Pull" });
  await expect(pull).toBeDisabled();
  await expect(pull).toHaveAttribute("title", /choose Rebase or Merge/);

  await region.getByRole("button", { name: "Rebase" }).click();
  await expect.poll(() => gitCalls(page, "pullRebase")).toBe(1);
  expect(await gitCalls(page, "pull")).toBe(0);
});

test("merge is an equal, separate choice from rebase", async ({ page }) => {
  const region = await panel(page, { branchInfo: diverged });
  await drawer(page);
  await region.getByRole("button", { name: "Merge" }).click();
  await expect.poll(() => gitCalls(page, "pullMerge")).toBe(1);
  expect(await gitCalls(page, "pullRebase")).toBe(0);
});

async function showRepositories(page: Page, region: ReturnType<Page["getByRole"]>) {
  await region.getByLabel("Source Control view options").click();
  await page.getByRole("menuitem", { name: "Repositories" }).click();
  await expect(region.locator("section[aria-label='Repositories']")).toBeVisible();
}

test("the sync pill asks on a divergence rather than choosing a side", async ({ page }) => {
  const region = await panel(page, { branchInfo: diverged });
  await showRepositories(page, region);
  await region.getByRole("button", { name: "Sync Changes" }).click();

  await expect(region.getByRole("status")).toContainText(/diverged.*Choose Rebase or Merge/s);
  // Nothing was run on the user's behalf.
  expect(await gitCalls(page, "pull")).toBe(0);
  expect(await gitCalls(page, "pullRebase")).toBe(0);
  expect(await gitCalls(page, "push")).toBe(0);
  // The choices are revealed so they are one click away.
  await expect(region.getByRole("button", { name: "Rebase" })).toBeVisible();
});

test("a branch behind its upstream still fast-forwards on sync", async ({ page }) => {
  const region = await panel(page, { branchInfo: behind });
  await showRepositories(page, region);
  await region.getByRole("button", { name: "Sync Changes" }).click();
  await expect.poll(() => gitCalls(page, "pull")).toBe(1);
});

test("an unpublished branch offers publication to a chosen remote", async ({ page }) => {
  const region = await panel(page, {
    branchInfo: unpublished,
    remotes: "origin\nupstream\n",
  });
  await drawer(page);

  // Pull and push are meaningless without an upstream, so they are not offered.
  await expect(region.getByRole("button", { name: "Pull" })).toBeHidden();
  await expect(region.getByRole("button", { name: "Push" })).toBeHidden();

  await region.getByLabel("Remote", { exact: true }).selectOption("upstream");
  await region.getByRole("button", { name: "Publish branch" }).click();

  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (
            window as unknown as {
              __calls: { action: string | null; args: { args?: string[] } }[];
            }
          ).__calls.filter((c) => c.action === "publish")[0]?.args.args?.[2],
      ),
    )
    .toBe("upstream");
});

test("a branch with no remote says so instead of offering a dead button", async ({ page }) => {
  const region = await panel(page, { branchInfo: unpublished });
  await drawer(page);
  await expect(region.getByText(/No remote is configured/)).toBeVisible();
  await expect(region.getByRole("button", { name: "Publish branch" })).toHaveCount(0);
});

test("deleting a branch only re-fetches the branch list, not every sub-fetch a full refresh would run", async ({
  page,
}) => {
  const region = await panel(page);
  await drawer(page);
  const before = {
    status: await gitCalls(page, "status"),
    branchInfo: await gitCalls(page, "branchInfo"),
    branches: await gitCalls(page, "branches"),
    remotes: await gitCalls(page, "remotes"),
    state: await gitCalls(page, "state"),
  };

  await region.getByLabel("Delete feature").click();
  await expect.poll(() => gitCalls(page, "deleteBranch")).toBe(1);

  await expect.poll(() => gitCalls(page, "branches")).toBe(before.branches + 1);
  expect(await gitCalls(page, "status")).toBe(before.status);
  expect(await gitCalls(page, "branchInfo")).toBe(before.branchInfo);
  expect(await gitCalls(page, "remotes")).toBe(before.remotes);
  expect(await gitCalls(page, "state")).toBe(before.state);
});

test("deleting a branch checked out elsewhere shows a classified message, never raw stderr", async ({
  page,
}) => {
  const region = await panel(page, {
    fail: {
      deleteBranch: "Git: error: cannot delete branch 'feature' used by worktree at '/wt'",
    },
  });
  await drawer(page);

  await region.getByLabel("Delete feature").click();
  await expect(region.getByText(/checked out in another worktree/)).toBeVisible();
});

test("an unmerged branch offers a confirmed force-delete escalation, not a silent failure", async ({
  page,
}) => {
  const region = await panel(page, {
    fail: { deleteBranch: "Git: error: the branch 'feature' is not fully merged" },
  });
  await drawer(page);

  await region.getByLabel("Delete feature").click();
  // ED-4.3: the escalation is the app's own dialog, which says what force-deleting costs.
  // The branch is still reachable through the reflog, so this one is not `danger` and the
  // confirm button is the one focus starts on.
  const escalation = page.getByRole("dialog", { name: "Delete branch anyway" });
  await expect(escalation).toContainText("commits not on any other branch");
  await expect(escalation).toContainText("reflog");
  await expect(escalation.getByRole("button", { name: "Delete Anyway" })).toBeFocused();
  await escalation.getByRole("button", { name: "Delete Anyway" }).click();
  // The durable proof is the actual argv of both calls below, not a race-prone intermediate
  // visibility check -- the force call's own success notice supersedes the refusal's notice.
  await expect.poll(() => gitCalls(page, "deleteBranch")).toBe(2);
  const calls = await page.evaluate(() =>
    (
      window as unknown as {
        __calls: { action: string | null; args: { args?: string[] } }[];
      }
    ).__calls.filter((c) => c.action === "deleteBranch"),
  );
  expect(calls[0].args.args).toContain("-d");
  expect(calls[1].args.args).toContain("-D");
});

test("authentication failures say what to do and quote Git verbatim", async ({ page }) => {
  const region = await panel(page, {
    fail: {
      fetch:
        "Git: fatal: could not read Username for 'https://github.com': terminal prompts disabled",
    },
  });
  await drawer(page);
  await region.getByRole("button", { name: "Fetch" }).click();

  const notice = region.getByRole("status");
  await expect(notice).toContainText(/never prompts for passwords/);
  await expect(notice).toContainText(/credential helper/);
  await expect(notice).toContainText(/could not read Username/);
});

test("a rejected push explains the fix and never offers to force", async ({ page }) => {
  const region = await panel(page, {
    fail: { push: "Git: ! [rejected] main -> main (non-fast-forward)" },
  });
  await drawer(page);
  await region.getByRole("button", { name: "Push" }).click();

  await expect(region.getByRole("status")).toContainText(/Fetch and review them.*does not force/s);
  await expect(region.getByRole("button", { name: /force/i })).toHaveCount(0);
});

test("an interrupted merge must be resolved or aborted before it can continue", async ({
  page,
}) => {
  const region = await panel(page, { state: "merge", status: "UU conflict.ts\0" });

  const banner = region.getByRole("alert").filter({ hasText: "in progress" });
  await expect(banner).toContainText(/merge in progress/i);
  await expect(banner).toContainText("Resolve 1 conflicted file, stage each one, then continue.");

  // Continuing over an unresolved conflict is refused; abandoning the merge is always available.
  await expect(banner.getByRole("button", { name: "Continue" })).toBeDisabled();
  await expect(banner.getByRole("button", { name: "Abort" })).toBeEnabled();

  // Staging the resolution unblocks it.
  await update(page, { status: "M  conflict.ts\0" });
  await expect(banner.getByRole("button", { name: "Continue" })).toBeEnabled();
  await banner.getByRole("button", { name: "Continue" }).click();
  await expect.poll(() => gitCalls(page, "continue")).toBe(1);
});

test("a conflicted file offers to resolve by taking either side, and stages the result", async ({
  page,
}) => {
  // Resolving by hand-editing conflict markers was the only option before this.
  const region = await panel(page, { state: "merge", status: "UU conflict.ts\0" });
  const row = region.getByRole("button", { name: /Open diff for .*conflict\.ts/ });
  await expect(row).toBeVisible();

  await expect(region.getByRole("button", { name: /Accept current change/ })).toBeVisible();
  await region.getByRole("button", { name: /Accept incoming change/ }).click();

  // Reads the incoming side (index stage 3) and stages the file as resolved. Nothing goes
  // through `restore --ours/--theirs`, which is not allow-listed.
  await expect
    .poll(() =>
      page.evaluate(() =>
        (window as unknown as { __calls: { args: { args?: string[] } }[] }).__calls.some((call) =>
          call.args.args?.some((argument) => argument.startsWith(":3:")),
        ),
      ),
    )
    .toBe(true);
  await expect.poll(() => gitCalls(page, "stage")).toBe(1);
});

test("WS10 Resolve… opens the dedicated three-way conflict editor with the merge sides", async ({
  page,
}) => {
  const region = await panel(page, { state: "merge", status: "UU conflict.ts\0" });
  await region
    .getByRole("button", { name: /Resolve .*conflict\.ts in the conflict editor/ })
    .click();
  const editor = page.getByRole("region", { name: /Resolve conflicts in conflict\.ts/ });
  await expect(editor).toBeVisible();
  // Resolution status and the gated Complete action are shown.
  await expect(editor.getByRole("status", { name: "Resolution progress" })).toBeVisible();
  await expect(editor.getByRole("button", { name: "Complete Resolution" })).toBeVisible();
  // The sides are labelled by Git's merge semantics (ours/theirs), not a branch name.
  await expect(editor.getByRole("region", { name: "Current (ours)" })).toBeVisible();
  await expect(editor.getByRole("region", { name: "Incoming (theirs)" })).toBeVisible();
  // A clear exit back to the normal editor.
  await expect(editor.getByRole("button", { name: "Open in Editor" })).toBeVisible();
});

test("a file that is not conflicted offers no take-a-side buttons", async ({ page }) => {
  const region = await panel(page, { status: " M a.ts\0" });
  await expect(region.getByRole("button", { name: /Accept current change/ })).toHaveCount(0);
  await expect(region.getByRole("button", { name: /Accept incoming change/ })).toHaveCount(0);
});

test("an interrupted rebase must be resolved or aborted before it can continue, exactly like a merge", async ({
  page,
}) => {
  const region = await panel(page, { state: "rebase", status: "UU conflict.ts\0" });

  const banner = region.getByRole("alert").filter({ hasText: "in progress" });
  await expect(banner).toContainText(/rebase in progress/i);
  await expect(banner).toContainText("Resolve 1 conflicted file, stage each one, then continue.");
  await expect(banner.getByRole("button", { name: "Continue" })).toBeDisabled();
  await expect(banner.getByRole("button", { name: "Abort" })).toBeEnabled();
  await expect(banner.getByRole("button", { name: "Skip" })).toBeEnabled();

  await update(page, { status: "M  conflict.ts\0" });
  await expect(banner.getByRole("button", { name: "Continue" })).toBeEnabled();
  await banner.getByRole("button", { name: "Continue" }).click();
  await expect.poll(() => gitCalls(page, "continue")).toBe(1);
});

test("a continue that actually completes the merge resets the commit graph", async ({ page }) => {
  const region = await panel(page, { state: "merge", status: "M  conflict.ts\0" });
  const logCalls = () =>
    page.evaluate(
      () =>
        (
          window as unknown as { __calls: { command: string; args: { args?: string[] } }[] }
        ).__calls.filter((c) => c.command === "git_exec" && c.args.args?.[0] === "log").length,
    );
  const before = await logCalls();

  const banner = region.getByRole("alert").filter({ hasText: "in progress" });
  await expect(banner.getByRole("button", { name: "Continue" })).toBeEnabled();
  await banner.getByRole("button", { name: "Continue" }).click();
  await expect.poll(() => gitCalls(page, "continue")).toBe(1);

  await expect.poll(logCalls).toBeGreaterThan(before);
});

test("an aborted merge clears the banner", async ({ page }) => {
  const region = await panel(page, { state: "merge", status: "UU conflict.ts\0" });
  const banner = region.getByRole("alert").filter({ hasText: "in progress" });
  // GIT-12: Abort asks first, and declining it runs nothing. ED-4.3: the app's own dialog
  // asks, and it throws away resolved conflicts, so Escape has to be as safe as Cancel.
  await banner.getByRole("button", { name: "Abort" }).click();
  const abort = page.getByRole("dialog", { name: "Abort merge" });
  await expect(abort).toContainText("Abort the merge?");
  await expect(abort).toContainText("1 file is still in conflict");
  await expect(abort.getByRole("button", { name: "Cancel" })).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(abort).toHaveCount(0);
  expect(await gitCalls(page, "abort")).toBe(0);
  await expect(banner).toBeVisible();

  await banner.getByRole("button", { name: "Abort" }).click();
  await abort.getByRole("button", { name: "Abort Merge" }).click();
  await expect.poll(() => gitCalls(page, "abort")).toBe(1);

  await update(page, { state: "", status: "" });
  await expect(region.getByRole("alert").filter({ hasText: "in progress" })).toHaveCount(0);
});

test("an interrupted rebase shows its own label and offers Skip, unlike a merge", async ({
  page,
}) => {
  const region = await panel(page, { state: "rebase", status: "UU conflict.ts\0" });

  const banner = region.getByRole("alert").filter({ hasText: "in progress" });
  await expect(banner).toContainText(/rebase in progress/i);
  await expect(banner.getByRole("button", { name: "Skip" })).toBeEnabled();
  await expect(banner.getByRole("button", { name: "Continue" })).toBeDisabled();
  await expect(banner.getByRole("button", { name: "Abort" })).toBeEnabled();
});

test("a merge in progress never offers Skip -- Git itself has no merge --skip", async ({
  page,
}) => {
  const region = await panel(page, { state: "merge", status: "UU conflict.ts\0" });
  const banner = region.getByRole("alert").filter({ hasText: "in progress" });
  await expect(banner.getByRole("button", { name: "Skip" })).toHaveCount(0);
});

test("skipping the last commit of a rebase completes it and resets the commit graph", async ({
  page,
}) => {
  const region = await panel(page, { state: "rebase", status: "UU conflict.ts\0" });
  const logCalls = () =>
    page.evaluate(
      () =>
        (
          window as unknown as { __calls: { command: string; args: { args?: string[] } }[] }
        ).__calls.filter((c) => c.command === "git_exec" && c.args.args?.[0] === "log").length,
    );
  const before = await logCalls();

  const banner = region.getByRole("alert").filter({ hasText: "in progress" });
  // GIT-12: Skip asks first; it drops the commit being applied. ED-4.3: through the app's
  // own dialog, which names the act in its button.
  await banner.getByRole("button", { name: "Skip" }).click();
  const skip = page.getByRole("dialog", { name: "Skip this commit" });
  await expect(skip).toContainText("Skip this commit?");
  await expect(skip.getByRole("button", { name: "Cancel" })).toBeFocused();
  await skip.getByRole("button", { name: "Skip Commit" }).click();
  await expect.poll(() => gitCalls(page, "skip")).toBe(1);

  await expect.poll(logCalls).toBeGreaterThan(before);
  await expect(region.getByRole("alert").filter({ hasText: "in progress" })).toHaveCount(0);
});

test("unsaved editors block every action that rewrites the working tree", async ({ page }) => {
  const region = await panel(page, { branchInfo: diverged, state: "merge" });

  // Make the workspace dirty through a real editor buffer.
  await page.getByTitle("Explorer (Ctrl+Shift+E)").click();
  await page.getByLabel("file.ts", { exact: true }).click();
  await expect(page.getByRole("textbox", { name: "file.ts", exact: true })).toBeFocused();
  await fillEditor(page, "unsaved work");

  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  const banner = region.getByRole("alert").filter({ hasText: "in progress" });
  await expect(banner.getByRole("button", { name: "Abort" })).toBeDisabled();

  await drawer(page);
  await expect(region.getByRole("button", { name: "Rebase" })).toBeDisabled();
  await expect(region.getByRole("button", { name: "Merge" })).toBeDisabled();
  await expect(region.getByLabel("Switch branch")).toBeDisabled();
});

test("staging a file only re-fetches status, not every sub-fetch a full refresh would run", async ({
  page,
}) => {
  const region = await panel(page, { status: " M a.ts\0" });
  const before = {
    status: await gitCalls(page, "status"),
    branchInfo: await gitCalls(page, "branchInfo"),
    branches: await gitCalls(page, "branches"),
    remotes: await gitCalls(page, "remotes"),
    state: await gitCalls(page, "state"),
  };

  await region.getByLabel("Stage /work/a.ts").click();
  await expect.poll(() => gitCalls(page, "stage")).toBe(1);

  await expect.poll(() => gitCalls(page, "status")).toBe(before.status + 1);
  expect(await gitCalls(page, "branchInfo")).toBe(before.branchInfo);
  expect(await gitCalls(page, "branches")).toBe(before.branches);
  expect(await gitCalls(page, "remotes")).toBe(before.remotes);
  expect(await gitCalls(page, "state")).toBe(before.state);
});

test("an external filesystem change only re-fetches status, not every sub-fetch a full refresh would run", async ({
  page,
}) => {
  const region = await panel(page, { status: " M a.ts\0" });
  await expect(region.getByLabel("Commit message")).toBeVisible();
  const before = {
    status: await gitCalls(page, "status"),
    branchInfo: await gitCalls(page, "branchInfo"),
    branches: await gitCalls(page, "branches"),
    remotes: await gitCalls(page, "remotes"),
    state: await gitCalls(page, "state"),
  };

  // Simulates the general workspace watcher noticing a save/create/delete/
  // rename it didn't itself trigger (an external edit) -- a plain filesystem
  // change can only ever affect this worktree's own status entries, never
  // branch/branches/remotes/stashes/operation state.
  await emit(page, "resource-changes", {
    generation: 1,
    root: "/work",
    changes: [{ kind: "modified", path: "/work/file.ts" }],
    rescan: [],
  });

  await expect.poll(() => gitCalls(page, "status")).toBe(before.status + 1);
  expect(await gitCalls(page, "branchInfo")).toBe(before.branchInfo);
  expect(await gitCalls(page, "branches")).toBe(before.branches);
  expect(await gitCalls(page, "remotes")).toBe(before.remotes);
  expect(await gitCalls(page, "state")).toBe(before.state);
});

test("watcher batches re-list only what they touched, and only from the current watch of this folder", async ({
  page,
}) => {
  const region = await panel(page, { status: " M a.ts\0" });
  await expect(region.getByLabel("Commit message")).toBeVisible();
  const listings = () =>
    page.evaluate(
      () =>
        (window as unknown as { __calls: { command: string }[] }).__calls.filter(
          (call) => call.command === "list_workspace_files",
        ).length,
    );
  const batch = (generation: number, root: string, changes: unknown[], rescan: string[] = []) =>
    emit(page, "resource-changes", { generation, root, changes, rescan });

  // An external change to a file in a loaded folder re-lists that folder, once.
  let before = await listings();
  await batch(5, "/work", [{ kind: "created", path: "/work/new.ts" }]);
  await expect.poll(listings).toBe(before + 1);

  // Changes Yavin itself made are already shown -- the operation re-listed them -- and a
  // change deep inside a folder that is not expanded touches nothing on screen.
  before = await listings();
  const status = await gitCalls(page, "status");
  await batch(5, "/work", [
    { kind: "modified", path: "/work/file.ts", operation: 3 },
    { kind: "created", path: "/work/target/debug/app.o" },
  ]);
  // The build output still reaches Git: it is a real change, and Git decides what it ignores.
  await expect.poll(() => gitCalls(page, "status")).toBe(status + 1);
  expect(await listings()).toBe(before);

  // A batch from an older watch, or for another folder, is not applied at all.
  await batch(4, "/work", [{ kind: "created", path: "/work/stale.ts" }]);
  await batch(6, "/elsewhere", [{ kind: "created", path: "/elsewhere/x.ts" }]);
  await page.waitForTimeout(300);
  expect(await listings()).toBe(before);

  // A rescan of the root re-lists every loaded folder.
  await batch(5, "/work", [], ["/work"]);
  await expect.poll(listings).toBe(before + 1);
});

test("an interrupted operation recovery could not settle is announced at startup", async ({
  page,
}) => {
  await panel(page, {
    recovery: {
      actions: [
        {
          id: "old-1",
          kind: "save",
          outcome: "rolledForward",
          paths: ["/work/b.ts"],
          message: "Finished an interrupted save of /work/b.ts.",
          at: 1,
        },
      ],
      unresolved: [
        {
          id: "old-2",
          kind: "save",
          outcome: "conflict",
          paths: ["/work/a.ts"],
          message: "A save of /work/a.ts was interrupted, and the file has changed since.",
          at: 2,
        },
      ],
    },
  });
  await expect(appAlert(page)).toContainText("1 interrupted operation needs attention");
});

test("a clean start announces nothing", async ({ page }) => {
  const region = await panel(page);
  await expect(region.getByLabel("Commit message")).toBeVisible();
  await expect(appAlert(page)).toHaveCount(0);
});

test("Save All bumps the active repository's revision, not just individual saves", async ({
  page,
}) => {
  const region = await panel(page, { status: "" });

  // Make the workspace dirty through a real editor buffer, matching the
  // "unsaved editors block..." test's own convention for editing file.ts.
  await page.getByTitle("Explorer (Ctrl+Shift+E)").click();
  await page.getByLabel("file.ts", { exact: true }).click();
  await expect(page.getByRole("textbox", { name: "file.ts", exact: true })).toBeFocused();
  await fillEditor(page, "edited content");

  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  await expect(region.getByLabel("Commit message")).toBeVisible();
  const before = await gitCalls(page, "status");

  await page.keyboard.press("Control+Shift+S");

  // Save All's write_file_guarded call resolving is what the revision bump
  // depends on; poll for it rather than asserting synchronously.
  await expect.poll(() => gitCalls(page, "status")).toBeGreaterThan(before);
});

test("committing re-fetches status, branch, the branch list and operation state, still skipping remotes", async ({
  page,
}) => {
  const region = await panel(page, { status: "M  a.ts\0" });
  const before = {
    status: await gitCalls(page, "status"),
    branchInfo: await gitCalls(page, "branchInfo"),
    branches: await gitCalls(page, "branches"),
    remotes: await gitCalls(page, "remotes"),
    state: await gitCalls(page, "state"),
  };

  await region.getByLabel("Commit message").fill("a commit");
  await region.getByRole("button", { name: COMMIT_BUTTON }).click();
  await expect.poll(() => gitCalls(page, "commit")).toBe(1);

  await expect.poll(() => gitCalls(page, "status")).toBe(before.status + 1);
  await expect.poll(() => gitCalls(page, "branchInfo")).toBe(before.branchInfo + 1);
  await expect.poll(() => gitCalls(page, "state")).toBe(before.state + 1);
  // The branch list is read again because the first commit in a repository creates
  // `refs/heads/<name>`: until the refs are re-read, the UI keeps saying there are no
  // branches. It is one `for-each-ref`, which is nothing beside the commit itself.
  await expect.poll(() => gitCalls(page, "branches")).toBe(before.branches + 1);
  // A commit cannot add, remove or rename a remote, so that list is still left alone.
  expect(await gitCalls(page, "remotes")).toBe(before.remotes);
});

test("committing resets the commit graph", async ({ page }) => {
  const region = await panel(page, { status: "M  a.ts\0" });
  const logCalls = () =>
    page.evaluate(
      () =>
        (
          window as unknown as { __calls: { command: string; args: { args?: string[] } }[] }
        ).__calls.filter((c) => c.command === "git_exec" && c.args.args?.[0] === "log").length,
    );
  // The sidebar's inline graph section mounts by default, loading page 1 once.
  await expect.poll(logCalls).toBeGreaterThan(0);
  const before = await logCalls();

  await region.getByLabel("Commit message").fill("a commit");
  await region.getByRole("button", { name: COMMIT_BUTTON }).click();
  await expect.poll(() => gitCalls(page, "commit")).toBe(1);

  await expect.poll(logCalls).toBeGreaterThan(before);
});

test("the Commit dropdown's Commit Staged goes through the same path: it resets the graph", async ({
  page,
}) => {
  const region = await panel(page, { status: "M  a.ts\0" });
  const logCalls = () =>
    page.evaluate(
      () =>
        (
          window as unknown as { __calls: { command: string; args: { args?: string[] } }[] }
        ).__calls.filter((c) => c.command === "git_exec" && c.args.args?.[0] === "log").length,
    );
  await expect.poll(logCalls).toBeGreaterThan(0);
  const before = await logCalls();

  await region.getByLabel("Commit message").fill("from the dropdown");
  await region.getByRole("button", { name: "Commit actions" }).click();
  await page.getByRole("menuitem", { name: /^Commit ›/ }).click();
  await page.getByRole("menuitem", { name: "Commit Staged", exact: true }).click();

  await expect.poll(() => gitCalls(page, "commit")).toBe(1);
  await expect.poll(logCalls).toBeGreaterThan(before);
  // The draft is cleared exactly as after the Commit button.
  await expect(region.getByLabel("Commit message")).toHaveValue("");
});

test("the Commit dropdown refuses to commit while a conflict is unresolved, like the Commit button", async ({
  page,
}) => {
  const region = await panel(page, { status: "M  a.ts\0UU b.ts\0" });
  await region.getByLabel("Commit message").fill("blocked");
  await expect(region.getByRole("button", { name: COMMIT_BUTTON })).toBeDisabled();
  await region.getByRole("button", { name: "Commit actions" }).click();
  await page.getByRole("menuitem", { name: /^Commit ›/ }).click();
  await expect(page.getByRole("menuitem", { name: "Commit Staged", exact: true })).toBeDisabled();
});

test("a failed refresh marks the shown status as out of date, keeps it, and clears on the next success", async ({
  page,
}) => {
  const region = await panel(page, { status: "M  a.ts\0" });
  const list = region.getByRole("list", { name: "Changed files" });
  await expect(list.getByText("a.ts")).toBeVisible();
  await expect(region.getByText("Out of date")).toHaveCount(0);

  // Git fails: the last known list stays (never replaced by "clean"), flagged as old.
  await update(page, { fail: { status: "Git: fatal: unable to read the index" } });
  await expect(region.getByText("Out of date")).toBeVisible();
  await expect(list.getByText("a.ts")).toBeVisible();
  await expect(region.getByText("Working tree clean")).toHaveCount(0);

  // The next successful refresh clears the flag.
  await update(page, { fail: {}, status: "M  a.ts\0 M b.ts\0" });
  await expect(region.getByText("Out of date")).toHaveCount(0);
  await expect(list.getByText("b.ts")).toBeVisible();
});

test("a detached HEAD is labelled, not shown as an unnamed branch, and cannot be published", async ({
  page,
}) => {
  const region = await panel(page, {
    branchInfo: "# branch.oid 1234567890abcdef\n# branch.head (detached)\n",
    remotes: "origin\n",
  });
  await expect(region.getByText("Detached HEAD", { exact: true }).first()).toBeVisible();
  await expect(region.getByLabel("Commit message")).toHaveAttribute("placeholder", /detached HEAD/);

  await drawer(page);
  await expect(
    region.getByText(/HEAD is detached, so there is no branch to publish/),
  ).toBeVisible();
  await expect(region.getByRole("button", { name: "Publish branch" })).toHaveCount(0);
  // The switch box says why it has no current branch selected.
  await expect(region.getByLabel("Switch branch")).toContainText("Detached HEAD: choose a branch");
});

test("on a branch there is no detached or out-of-date label", async ({ page }) => {
  const region = await panel(page);
  await expect(region.getByText("Detached HEAD", { exact: true })).toHaveCount(0);
  await expect(region.getByText("Out of date")).toHaveCount(0);
});

test("a worktree whose folder disappears says so instead of showing its last status, and recovers", async ({
  page,
}) => {
  const region = await panel(page, { status: "M  a.ts\0" });
  const list = region.getByRole("list", { name: "Changed files" });
  await expect(list.getByText("a.ts")).toBeVisible();

  // Git can no longer run and the folder is gone.
  await update(page, { fail: { status: "Git: cannot run in a missing folder" }, probe: "missing" });
  const alert = region.getByRole("alert").filter({ hasText: "folder is missing" });
  await expect(alert).toBeVisible();
  await expect(alert).toContainText("Nothing below is current");
  // Its old status is hidden, not presented as current, and no action is offered on it.
  await expect(list).toHaveCount(0);
  await expect(region.getByLabel("Commit message")).toHaveCount(0);
  await expect(region.getByRole("button", { name: "Close this worktree" })).toBeVisible();

  // The folder comes back: the next poll's successful refresh restores the normal view.
  await page.evaluate(() => {
    const scenario = (window as unknown as { __scenario: Scenario }).__scenario;
    scenario.fail = {};
    scenario.probe = "ready";
  });
  await expect(region.getByRole("list", { name: "Changed files" })).toBeVisible({
    timeout: 20_000,
  });
  await expect(region.getByRole("alert").filter({ hasText: "folder is missing" })).toHaveCount(0);
});

test("a folder that is no longer this Git worktree is described differently from a missing one", async ({
  page,
}) => {
  const region = await panel(page, { status: "M  a.ts\0" });
  await update(page, { fail: { status: "Git: fatal: not a git repository" }, probe: "invalid" });
  await expect(
    region.getByRole("alert").filter({ hasText: "no longer this Git worktree" }),
  ).toBeVisible();
  await expect(region.getByLabel("Commit message")).toHaveCount(0);
});

// ---- Sort Changes -------------------------------------------------------------------------

// "dir/a-first.ts" makes Name and Path sort differently: by full path it sorts with the
// other "d..."/later entries; by basename alone ("a-first.ts") it sorts to the front.
const MIXED_STATUS = "M  dir/a-first.ts\0 M b.ts\0?? new.txt\0 D gone.ts\0UU clash.ts\0 M A.ts\0";

async function shownOrder(region: Locator) {
  return region
    .getByRole("list", { name: "Changed files" })
    .getByRole("button", { name: /^Open diff for/ })
    .evaluateAll((rows) =>
      rows.map((row) => (row.getAttribute("aria-label") ?? "").replace("Open diff for /work/", "")),
    );
}

async function chooseSort(page: Page, region: Locator, name: "Name" | "Path" | "Status") {
  await region.getByRole("button", { name: "Changes actions" }).click();
  await page.getByRole("menuitem", { name: "View & Sort" }).click();
  await page.getByRole("menuitem", { name: `Sort Changes by ${name}`, exact: true }).click();
}

test("Sort Changes reorders the list by name, path and status; Path is the default", async ({
  page,
}) => {
  const region = await panel(page, { status: MIXED_STATUS });
  await oneList(region);
  // Path is the default -- no menu interaction needed to see it.
  expect(await shownOrder(region)).toEqual([
    "clash.ts", // a conflict is never sorted out of sight
    "A.ts",
    "b.ts",
    "dir/a-first.ts",
    "gone.ts",
    "new.txt",
  ]);

  await chooseSort(page, region, "Name");
  expect(await shownOrder(region)).toEqual([
    "clash.ts",
    "dir/a-first.ts", // basename "a-first.ts" sorts before "A.ts" ('-' < '.')
    "A.ts",
    "b.ts",
    "gone.ts",
    "new.txt",
  ]);

  await chooseSort(page, region, "Status");
  expect(await shownOrder(region)).toEqual([
    "clash.ts",
    "A.ts", // M (modified), then by path
    "b.ts",
    "dir/a-first.ts",
    "gone.ts", // D
    "new.txt", // U (untracked)
  ]);

  await chooseSort(page, region, "Path");
  expect((await shownOrder(region))[1]).toBe("A.ts");
});

test("the chosen sort survives a refresh and a reload, and re-applies when the files change", async ({
  page,
}) => {
  const region = await panel(page, { status: MIXED_STATUS });
  await oneList(region);
  await chooseSort(page, region, "Name");

  await region.getByTitle("Refresh Status").click();
  expect((await shownOrder(region))[1]).toBe("dir/a-first.ts");

  // A new file appears: it lands in sorted position without resetting the mode.
  await update(page, { status: MIXED_STATUS + " M aa.ts\0" });
  expect(await shownOrder(region)).toEqual([
    "clash.ts",
    "dir/a-first.ts",
    "A.ts",
    "aa.ts",
    "b.ts",
    "gone.ts",
    "new.txt",
  ]);

  await page.reload();
  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  const again = page.getByRole("complementary", { name: "Source control" });
  await expect(again.getByRole("list", { name: "Changed files" })).toBeVisible();
  expect((await shownOrder(again))[1]).toBe("dir/a-first.ts");
});

test("the menu marks the active sort and nothing else is offered", async ({ page }) => {
  const region = await panel(page, { status: MIXED_STATUS });
  await chooseSort(page, region, "Status");
  await region.getByRole("button", { name: "Changes actions" }).click();
  await page.getByRole("menuitem", { name: "View & Sort" }).click();
  const options = page.getByRole("menu", { name: "View & Sort" });
  const sortItems = options.getByRole("menuitem").filter({ hasText: "Sort Changes by" });
  await expect(sortItems).toHaveText([
    /^Sort Changes by Name$/,
    /^Sort Changes by Path$/,
    /^✓Sort Changes by Status$/,
  ]);
});

test("View as Tree/View as List toggles, and the top-level item names the mode you'd switch to", async ({
  page,
}) => {
  const region = await panel(page, { status: MIXED_STATUS });
  await oneList(region);
  await region.getByRole("button", { name: "Changes actions" }).click();
  // Starts in list mode: the quick-toggle item offers to switch to tree.
  await expect(page.getByRole("menuitem", { name: "View as Tree", exact: true })).toBeVisible();
  await page.getByRole("menuitem", { name: "View as Tree", exact: true }).click();

  // Folders start expanded, like a freshly opened Explorer tree: all 6 files show
  // (5 at the root plus the one nested inside "dir").
  await expect(region.getByRole("button", { name: "Collapse dir" })).toBeVisible();
  await expect(region.getByText("a-first.ts")).toBeVisible();
  await expect(region.getByRole("button", { name: /^Open diff for/ })).toHaveCount(6);

  await region.getByRole("button", { name: "Collapse dir" }).click();
  await expect(region.getByText("a-first.ts")).toHaveCount(0);
  await expect(region.getByRole("button", { name: /^Open diff for/ })).toHaveCount(5);
  await expect(region.getByRole("button", { name: "Expand dir" })).toBeVisible();

  // The quick-toggle item now offers to switch back to list.
  await region.getByRole("button", { name: "Changes actions" }).click();
  await expect(page.getByRole("menuitem", { name: "View as List", exact: true })).toBeVisible();
  await page.getByRole("menuitem", { name: "View as List", exact: true }).click();
  await expect(region.getByRole("button", { name: /^(Expand|Collapse) /i })).toHaveCount(0);
});

// ---- Escape tooltip -----------------------------------------------------------------------

test("the diff's close button does not advertise an Escape shortcut it does not have", async ({
  page,
}) => {
  const region = await panel(page, { status: " M a.ts\0" });
  await region.getByRole("button", { name: /^Open diff for/ }).click();
  const diffView = page.locator("section[aria-label='Git diff editor']");
  await expect(diffView).toBeVisible();

  const close = diffView.getByRole("button", { name: "Close Diff" });
  await expect(close).toHaveAttribute("title", "Close Diff");

  // Escape is not a close shortcut here, so nothing may claim it is.
  await page.keyboard.press("Escape");
  await expect(diffView).toBeVisible();

  await close.click();
  await expect(diffView).toHaveCount(0);
});

// ---- Discard All --------------------------------------------------------------------------

/** The files a discard asked Git to restore: the paths after `--` of every `restore --worktree`. */
async function discardedPaths(page: Page) {
  return page.evaluate(() =>
    (
      window as unknown as { __calls: { action: string | null; args: { args?: string[] } }[] }
    ).__calls
      .filter((call) => call.action === "discard")
      .flatMap((call) => {
        const argv = call.args.args ?? [];
        return argv.slice(argv.indexOf("--") + 1);
      }),
  );
}

/** The files a delete removed, and whether each went to the Recycle Bin or for good. */
async function deletedPaths(page: Page) {
  return page.evaluate(
    () =>
      (window as unknown as { __deleted?: { path: string; permanent: boolean }[] }).__deleted ?? [],
  );
}

/** The files a copy was kept of before discarding, which is what Undo puts back. */
async function copiedPaths(page: Page) {
  return page.evaluate(() => (window as unknown as { __copies?: string[] }).__copies ?? []);
}

/**
 * Answers the app's own confirmation dialog, which is what the discard paths ask through
 * since ED-4.3, and returns what it asked -- so the question's wording stays under test.
 *
 * Unlike the `page.once("dialog", …)` it replaces, it is called after the click that opens
 * the dialog rather than before it: nothing blocks the renderer any more, so there is a
 * dialog on screen to read and answer.
 */
async function answerConfirm(page: Page, accept: boolean) {
  const dialog = page.getByRole("dialog");
  await expect(dialog).toBeVisible();
  const said = (await dialog.textContent()) ?? "";
  await (
    accept
      ? dialog.locator('button[type="submit"]')
      : dialog.getByRole("button", { name: "Cancel" })
  ).click();
  return said;
}

test("Discard All restores every modified file, says so, and offers Undo", async ({ page }) => {
  const region = await panel(page, { status: " M a.ts\0 M b.ts\0" });
  await region.getByRole("button", { name: "Discard All Changes" }).click();
  const said = await answerConfirm(page, true);

  await expect(region.getByRole("status")).toContainText("Discarded changes in 2 files.");
  expect(said).toContain("2 tracked files");
  expect(said).toContain("Staged changes are kept");
  expect(said).not.toContain("will not be touched"); // nothing is being left out here
  expect((await discardedPaths(page)).sort()).toEqual(["a.ts", "b.ts"]);
  // And a copy of each was kept first, which is what Undo puts back.
  expect((await copiedPaths(page)).sort()).toEqual(["/work/a.ts", "/work/b.ts"]);
  await expect(region.getByText("Undo last discard")).toBeVisible();
});

test("Discard All names what it will not touch, and leaves those files alone", async ({ page }) => {
  const region = await panel(page, {
    status: " M a.ts\0?? new.txt\0 D gone.ts\0M  staged.ts\0UU clash.ts\0",
  });
  const discard = region.getByRole("button", { name: "Discard All Changes" });
  // The deleted file is one of the two it restores; only the other three are left out.
  await expect(discard).toHaveAttribute("title", /2 tracked files\./);
  await expect(discard).toHaveAttribute("title", /Untracked, staged-only and conflicted/);

  await discard.click();
  const said = await answerConfirm(page, true);

  await expect(region.getByRole("status")).toContainText("3 other files were not touched.");
  expect(said).toContain("2 tracked files?");
  expect(said).toContain("3 other files (untracked, staged-only or in conflict)");
  expect((await discardedPaths(page)).sort()).toEqual(["a.ts", "gone.ts"]);
  // The deleted file has no bytes on disk to copy; the modified one does.
  expect(await copiedPaths(page)).toEqual(["/work/a.ts"]);
  expect(said).toContain("recovery copy of the files that are still on disk");
});

test("Discard All is off, with the reason, when nothing is eligible", async ({ page }) => {
  const region = await panel(page, { status: "?? new.txt\0M  staged.ts\0" });
  const discard = region.getByRole("button", { name: "Discard All Changes" });
  await expect(discard).toBeDisabled();
  await expect(discard).toHaveAttribute("title", /Nothing to discard.*tracked changes/);
  expect(await discardedPaths(page)).toEqual([]);
});

test("a deleted file's row offers Discard, and the question promises no recovery copy", async ({
  page,
}) => {
  const region = await panel(page, { status: " D gone.ts\0" });
  await region.getByRole("button", { name: "Discard /work/gone.ts" }).click();
  // Putting a deleted file back throws nothing away, so this one is not `danger`: its own
  // confirm button is the one focus starts on.
  const restore = page.getByRole("dialog", { name: "Restore deleted file" });
  await expect(restore.getByRole("button", { name: "Restore File" })).toBeFocused();
  const said = await answerConfirm(page, true);

  await expect(region.getByRole("status")).toContainText("Restored the deleted file.");
  expect(said).toContain("gone.ts");
  expect(said).not.toContain("recovery copy");
  expect(await discardedPaths(page)).toEqual(["gone.ts"]);
  // Nothing was thrown away, so no copy was taken and no undo is offered for it.
  expect(await copiedPaths(page)).toEqual([]);
  await expect(region.getByText("Undo last discard")).toHaveCount(0);
});

test("an untracked file's row offers no Discard, where a modified one does", async ({ page }) => {
  const region = await panel(page, { status: " M a.ts\0?? new.txt\0" });
  await expect(region.getByRole("button", { name: "Discard /work/a.ts" })).toHaveCount(1);
  await expect(region.getByRole("button", { name: "Discard /work/new.txt" })).toHaveCount(0);
});

test("declining the Discard All confirmation changes nothing", async ({ page }) => {
  const region = await panel(page, { status: " M a.ts\0 M b.ts\0" });
  await region.getByRole("button", { name: "Discard All Changes" }).click();
  // ED-4.3: it throws bytes away, so focus starts on Cancel and a reflexive Enter is not a
  // discard. Then Cancel is clicked, and nothing was discarded either way.
  const all = page.getByRole("dialog", { name: "Discard all changes" });
  await expect(all.getByRole("button", { name: "Cancel" })).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(all).toHaveCount(0);
  expect(await discardedPaths(page)).toEqual([]);
  // And Cancel, clicked, discards nothing either.
  await region.getByRole("button", { name: "Discard All Changes" }).click();
  await answerConfirm(page, false);
  await expect(all).toHaveCount(0);
  expect(await discardedPaths(page)).toEqual([]);
  await expect(region.getByText("Undo last discard")).toHaveCount(0);
});

test("a partly failed Discard All says how many files were restored, why the rest were not, and keeps Undo for the ones that were", async ({
  page,
}) => {
  const region = await panel(page, { status: " M a.ts\0 M b.ts\0 M c.ts\0" });
  await page.evaluate(() => {
    (window as unknown as { __failDiscard: string[] }).__failDiscard = ["/work/b.ts"];
  });
  await region.getByRole("button", { name: "Discard All Changes" }).click();
  await answerConfirm(page, true);

  const status = region.getByRole("status");
  await expect(status).toContainText("Discarded 2 of 3 files.");
  await expect(status).toContainText("/work/b.ts");
  await expect(status).toContainText("Permission denied");
  await expect(status).not.toContainText("Discarded changes in 3 files");
  // The two that did change can still be undone.
  await expect(region.getByText("Undo last discard")).toBeVisible();
});

test("a Discard All where every file fails reports the failure and offers no Undo", async ({
  page,
}) => {
  const region = await panel(page, { status: " M a.ts\0 M b.ts\0" });
  await page.evaluate(() => {
    (window as unknown as { __failDiscard: string[] }).__failDiscard = ["/work/a.ts", "/work/b.ts"];
  });
  await region.getByRole("button", { name: "Discard All Changes" }).click();
  await answerConfirm(page, true);

  await expect(region.getByRole("status")).toContainText("Discarded 0 of 2 files.");
  await expect(region.getByText("Undo last discard")).toHaveCount(0);
});

test("a Cancel button stops a running Git operation and reports it distinctly from a failure", async ({
  page,
}) => {
  const region = await panel(page);
  await page.evaluate(() => {
    (window as unknown as { __holdFetch: boolean }).__holdFetch = true;
  });
  await drawer(page);
  await region.getByRole("button", { name: "Fetch" }).click();

  const status = region.getByRole("status").filter({ hasText: /Running Git operation|Cancel/ });
  await expect(status).toContainText("Running Git operation");
  const cancel = region.getByRole("button", { name: "Cancel", exact: true });
  await expect(cancel).toBeVisible();
  await cancel.click();

  // Cancellation is reported plainly, not styled or worded like a real failure.
  await expect(status).toContainText("Cancelled");
  await expect(region.getByRole("button", { name: "Cancel", exact: true })).toHaveCount(0);

  const cancelCalls = await page.evaluate(() =>
    (
      window as unknown as { __calls: { command: string; args: Record<string, unknown> }[] }
    ).__calls.filter((c) => c.command === "git_cancel_repo"),
  );
  expect(cancelCalls).toHaveLength(1);
  expect(cancelCalls[0].args.repoId).toBe("/work");
});

test("a changed file's diff can be opened with the keyboard alone", async ({ page }) => {
  const region = await panel(page, { status: " M a.ts\0" });
  const row = region.getByRole("button", { name: "Open diff for /work/a.ts" });
  await row.focus();
  await row.press("Enter");

  const diffView = page.locator("section[aria-label='Git diff editor']");
  await expect(diffView).toBeVisible();
});

test("a huge change set draws a page of rows at a time but still counts and acts on every file", async ({
  page,
}) => {
  // A stress case (1,200 rows, then 1,200 sequential stage calls): it runs close to the 30 s
  // default even on a lightly loaded machine, so give it room instead of failing whenever the
  // box is busy.
  test.setTimeout(120_000);
  let status = "";
  for (let i = 0; i < 1200; i++) status += ` M file${i}.ts\0`;
  const region = await panel(page, { status });

  const rows = region.getByRole("button", { name: /^Open diff for / });
  await expect(rows).toHaveCount(500);
  const changes = region.getByRole("region", { name: "Changes" });
  // By its label, not its text: with nothing staged the Commit button now also shows a 1200
  // badge (it commits every tracked change), so bare text is ambiguous.
  await expect(changes.getByLabel("1200 changed files")).toBeVisible();

  await region.getByRole("button", { name: /Show 500 more of 700 remaining/ }).click();
  await expect(rows).toHaveCount(1000);
  await region.getByRole("button", { name: /Show 200 more of 200 remaining/ }).click();
  await expect(rows).toHaveCount(1200);
  await expect(region.getByRole("button", { name: /more of .* remaining/ })).toHaveCount(0);

  // Stage All covers the whole group, not just the rows that were drawn.
  await region.getByLabel("Stage All Changes").click();
  // 1,200 sequential IPC round trips. The assertion is that every file is acted on, not how
  // fast -- `poll`'s 5 s default was tight enough that this failed on a loaded machine
  // (reproduced on an unmodified checkout), which is a flaky test rather than a real signal.
  await expect.poll(() => gitCalls(page, "stage"), { timeout: 60_000 }).toBe(1200);
});

test("typing a commit message does not lose the draft or the Commit button state", async ({
  page,
}) => {
  const region = await panel(page, { status: "M  a.ts\0" });
  const box = region.getByLabel("Commit message");
  const commit = region.getByRole("button", { name: COMMIT_BUTTON });
  await expect(commit).toBeDisabled();
  await box.fill("first line");
  await expect(commit).toBeEnabled();
  await box.fill("   ");
  await expect(commit).toBeDisabled();
  await box.fill("draft survives reload");
  await page.reload();
  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  await expect(
    page.getByRole("complementary", { name: "Source control" }).getByLabel("Commit message"),
  ).toHaveValue("draft survives reload");
});

test("with nothing staged the Commit button commits every tracked change, like its own dropdown", async ({
  page,
}) => {
  // The button used to be disabled with nothing staged ("Tick the files you want to include
  // first") while the dropdown item beside it, also labelled Commit, committed with `-a`.
  // Two controls with the same name disagreeing about whether the action existed at all.
  const region = await panel(page, { status: " M a.ts\0 M b.ts\0" });
  const commitAll = region.getByRole("button", { name: /^Commit all/ });
  await expect(commitAll).toBeDisabled(); // no message yet
  await region.getByLabel("Commit message").fill("commit everything");
  await expect(commitAll).toBeEnabled();
  await commitAll.click();
  // `-a` is what makes it commit tracked changes that were never staged.
  await expect
    .poll(() =>
      page.evaluate(() =>
        (window as unknown as { __calls: { args: { args?: string[] } }[] }).__calls.some(
          (call) => call.args.args?.[0] === "commit" && call.args.args.includes("-a"),
        ),
      ),
    )
    .toBe(true);
});

test("an untracked-only change set offers nothing to commit until something is staged", async ({
  page,
}) => {
  // `-a` never picks up untracked files, so "Commit All" must not claim it would.
  const region = await panel(page, { status: "?? new.ts\0" });
  await region.getByLabel("Commit message").fill("message");
  await expect(region.getByRole("button", { name: /^Commit/ }).first()).toBeDisabled();
});

test("every changed file appears once in one list, with a checkbox for its staging state", async ({
  page,
}) => {
  // a: staged then edited again; b: only edited; c: untracked; d: fully staged; e: deleted.
  const region = await panel(page, {
    status: "MM a.ts\0 M b.ts\0?? c.ts\0M  d.ts\0 D e.ts\0",
  });
  await oneList(region);
  const list = region.getByRole("list", { name: "Changed files" });
  await expect(list.getByRole("button", { name: /^Open diff for/ })).toHaveCount(5);
  // The old Staged Changes / Changes sections are gone.
  await expect(region.locator("section[aria-label='Staged Changes']")).toHaveCount(0);
  await expect(region.locator("section[aria-label='Changes']")).toHaveCount(0);

  const box = (name: string) => list.getByRole("checkbox", { name: `Stage /work/${name}` });
  await expect(box("a.ts")).toHaveAttribute("aria-checked", "mixed");
  await expect(box("b.ts")).toHaveAttribute("aria-checked", "false");
  await expect(box("c.ts")).toHaveAttribute("aria-checked", "false");
  await expect(box("d.ts")).toHaveAttribute("aria-checked", "true");
  await expect(box("e.ts")).toHaveAttribute("aria-checked", "false");

  // One status letter per file, from the working tree when anything is left unstaged.
  const letter = (name: string) =>
    list.getByRole("button", { name: `Open diff for /work/${name}` }).getByTitle(/^Status: /);
  await expect(letter("a.ts")).toHaveText("M");
  await expect(letter("c.ts")).toHaveText("U");
  await expect(letter("d.ts")).toHaveText("M");
  await expect(letter("e.ts")).toHaveText("D");

  // The header count is the number of files, and the Commit button counts only staged ones.
  await expect(region.getByLabel("5 changed files")).toBeVisible();
  await region.getByLabel("Commit message").fill("msg");
  await expect(region.getByRole("button", { name: "Commit 2 staged" })).toBeEnabled();
});

test("the row checkbox stages an unstaged or partly staged file and unstages a fully staged one", async ({
  page,
}) => {
  const region = await panel(page, { status: " M b.ts\0M  d.ts\0MM a.ts\0" });
  await oneList(region);
  const box = (name: string) =>
    region.getByRole("list", { name: "Changed files" }).getByRole("checkbox", {
      name: `Stage /work/${name}`,
    });

  await box("b.ts").click();
  await expect.poll(() => gitCalls(page, "stage")).toBe(1);
  await box("d.ts").click();
  await expect.poll(() => gitCalls(page, "unstage")).toBe(1);
  // Partly staged: ticking it stages what is left rather than unstaging.
  await box("a.ts").click();
  await expect.poll(() => gitCalls(page, "stage")).toBe(2);
  expect(await gitCalls(page, "unstage")).toBe(1);
});

test("Repositories and Stashes are hidden by default and the choice is remembered", async ({
  page,
}) => {
  const region = await panel(page, { status: " M a.ts\0" });
  await expect(region.locator("section[aria-label='Repositories']")).toHaveCount(0);
  await expect(region.locator("section[aria-label='Stashes']")).toHaveCount(0);
  await expect(region.locator("section[aria-label='Changes panel']")).toBeVisible();
  await expect(region.locator("section[aria-label='Graph']")).toBeVisible();

  await showRepositories(page, region);
  await page.reload();
  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  await expect(
    page
      .getByRole("complementary", { name: "Source control" })
      .locator("section[aria-label='Repositories']"),
  ).toBeVisible();
});

test("the Graph toolbar's network buttons are disabled while an operation runs, not silently ignored", async ({
  page,
}) => {
  const region = await panel(page);
  await page.evaluate(() => {
    (window as unknown as { __holdFetch: boolean }).__holdFetch = true;
  });
  const fetch = region.getByRole("button", { name: "Check for new commits" });
  const pull = region.getByRole("button", { name: "Download new commits" });
  const push = region.getByRole("button", { name: "Upload local commits" });
  await expect(fetch).toBeEnabled();

  await fetch.click();
  await expect(region.getByRole("status")).toContainText("Running Git operation");
  // A click now would be refused by the store and its notice overwritten by the running
  // operation's result -- so the buttons say "not now" instead.
  await expect(fetch).toBeDisabled();
  await expect(pull).toBeDisabled();
  await expect(push).toBeDisabled();

  await region.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(fetch).toBeEnabled();
  await expect(pull).toBeEnabled();
  await expect(push).toBeEnabled();
});

// --- The redesigned panel -------------------------------------------------------------------

const lastGitArgs = (page: Page, first: string) =>
  page.evaluate(
    (name) =>
      (window as unknown as { __calls: { command: string; args: { args?: string[] } }[] }).__calls
        .filter((call) => call.command === "git_exec" && call.args.args?.[0] === name)
        .map((call) => call.args.args!)
        .pop() ?? [],
    first,
  );

test("changes are grouped into Staged and Unstaged; a partly staged file is in both", async ({
  page,
}) => {
  // a: staged then edited again; b: only edited; c: untracked; d: fully staged.
  const region = await panel(page, { status: "MM a.ts\0 M b.ts\0?? c.ts\0M  d.ts\0" });
  const group = (name: string) => region.getByRole("group", { name: `${name} group` });
  await expect(group("Staged").getByRole("button", { name: /^Open staged diff for/ })).toHaveCount(
    2,
  );
  await expect(group("Unstaged").getByRole("button", { name: /^Open diff for/ })).toHaveCount(3);
  await expect(region.getByRole("group", { name: "Conflicts group" })).toHaveCount(0);
  // Each row's letter is its own group's half: the index for Staged, the working tree otherwise.
  const letter = (groupName: string, row: string) =>
    group(groupName)
      .getByRole("button", { name: row })
      .getByTitle(/^Status: /);
  await expect(letter("Staged", "Open staged diff for /work/a.ts")).toHaveText("M");
  await expect(letter("Unstaged", "Open diff for /work/c.ts")).toHaveText("U");

  // A group's checkbox works in its own direction.
  await group("Staged").getByRole("checkbox", { name: "Unstage /work/a.ts" }).click();
  await expect.poll(() => gitCalls(page, "unstage")).toBe(1);
  await group("Unstaged").getByRole("checkbox", { name: "Stage /work/b.ts" }).click();
  await expect.poll(() => gitCalls(page, "stage")).toBe(1);

  // A Staged row opens the staged change.
  await group("Staged").getByRole("button", { name: "Open staged diff for /work/d.ts" }).click();
  await expect.poll(async () => (await lastGitArgs(page, "diff")).includes("--cached")).toBe(true);

  // Folding a group hides its rows.
  await group("Staged")
    .getByRole("button", { name: /^Staged/ })
    .click();
  await expect(group("Staged").getByRole("button", { name: /^Open staged diff/ })).toHaveCount(0);
});

test("a conflict has a group of its own, resolved by taking a side", async ({ page }) => {
  const region = await panel(page, { status: "UU x.ts\0 M y.ts\0", state: "merge" });
  const conflicts = region.getByRole("group", { name: "Conflicts group" });
  await expect(conflicts.getByRole("button", { name: "Open diff for /work/x.ts" })).toBeVisible();
  await expect(conflicts.getByLabel("Accept current change for /work/x.ts")).toBeAttached();
  // Never in Staged or Unstaged: a conflict is resolved one file at a time.
  await expect(region.getByRole("group", { name: "Unstaged group" }).getByText("x.ts")).toHaveCount(
    0,
  );
});

test("a long change list can be filtered by path", async ({ page }) => {
  let status = "";
  for (let i = 0; i < 25; i++) status += ` M src/file${i}.ts\0`;
  status += " M docs/readme.md\0";
  const region = await panel(page, { status });
  const rows = region.getByRole("button", { name: /^Open diff for/ });
  await expect(rows).toHaveCount(26);
  const filter = region.getByLabel("Filter changes");
  await filter.fill("file1");
  // file1 and file10..file19.
  await expect(rows).toHaveCount(11);
  await filter.fill("src readme");
  await expect(rows).toHaveCount(0);
  await expect(region.getByText(/No changed file matches/)).toBeVisible();
  await filter.press("Escape");
  await expect(rows).toHaveCount(26);
  // The counts, and what the commit takes, are always every file.
  await expect(region.getByLabel("26 changed files")).toBeVisible();
});

test("a changed file's right-click menu offers what applies to it", async ({ page }) => {
  const region = await panel(page, { status: " M a.ts\0?? notes.log\0" });
  await region.getByRole("button", { name: "Open diff for /work/a.ts" }).click({ button: "right" });
  const menu = page.getByRole("menu", { name: "File actions" });
  await expect(menu.getByRole("menuitem", { name: "Stage", exact: true })).toBeVisible();
  await expect(menu.getByRole("menuitem", { name: "Discard Changes" })).toBeVisible();
  await expect(menu.getByRole("menuitem", { name: "Add to .gitignore" })).toHaveCount(0);
  await menu.getByRole("menuitem", { name: "Stage", exact: true }).click();
  await expect.poll(() => gitCalls(page, "stage")).toBe(1);

  // An untracked file can be ignored: the line goes into the repository's .gitignore, through
  // the same guarded write as every other edit.
  await region
    .getByRole("button", { name: "Open diff for /work/notes.log" })
    .click({ button: "right" });
  await page.getByRole("menuitem", { name: "Add to .gitignore" }).click();
  await expect
    .poll(() => page.evaluate(() => (window as unknown as { __writes?: string[] }).__writes ?? []))
    .toContain("/work/.gitignore");
});

test("the changes list works from the keyboard: arrows move, Space stages, Enter opens", async ({
  page,
}) => {
  const region = await panel(page, { status: " M a.ts\0 M b.ts\0" });
  const first = region.getByRole("button", { name: "Open diff for /work/a.ts" });
  const second = region.getByRole("button", { name: "Open diff for /work/b.ts" });
  await first.focus();
  await page.keyboard.press("ArrowDown");
  await expect(second).toBeFocused();
  await page.keyboard.press("ArrowUp");
  await expect(first).toBeFocused();
  await page.keyboard.press("Space");
  await expect.poll(() => gitCalls(page, "stage")).toBe(1);
  await page.keyboard.press("Enter");
  await expect(page.locator("section[aria-label='Git diff editor']")).toBeVisible();
});

test("the Commit button says what it will do, and Amend and Sign off are in its dropdown", async ({
  page,
}) => {
  const region = await panel(page, { status: "M  a.ts  M b.ts " });
  const message = region.getByLabel("Commit message");
  await message.fill("message");
  await expect(region.getByRole("button", { name: "Commit 1 staged" })).toBeEnabled();

  const commitWith = async (item: string) => {
    await region.getByRole("button", { name: "Commit actions" }).click();
    await page.getByRole("menuitem", { name: /^Commit ›/ }).click();
    await page.getByRole("menuitem", { name: item, exact: true }).click();
  };
  const commits = () =>
    page.evaluate(() =>
      (window as unknown as { __calls: { command: string; args: { args?: string[] } }[] }).__calls
        .filter((c) => c.command === "git_exec" && c.args.args?.[0] === "commit")
        .map((c) => c.args.args ?? []),
    );

  // An amend takes only what is staged, never `-a`.
  await commitWith("Commit Staged (Amend)");
  await expect.poll(async () => (await commits()).length).toBe(1);
  expect((await commits())[0]).toContain("--amend");
  expect((await commits())[0]).not.toContain("-a");
  await expect(message).toHaveValue("");

  await message.fill("signed");
  await commitWith("Commit Staged (Signed Off)");
  await expect.poll(async () => (await commits()).length).toBe(2);
  expect((await commits())[1]).toContain("-s");
  expect((await commits())[1]).not.toContain("--amend");
});

test("the branch bar lists, filters, switches to and deletes branches", async ({ page }) => {
  const region = await panel(page, {
    branchInfo: "# branch.oid abc\n# branch.head main\n",
    branches: "refs/heads/main\nrefs/heads/feature/login\nrefs/heads/fix/crash\n",
  });
  const bar = region.getByRole("button", { name: "Branches and remotes" });
  await expect(bar).toContainText("main");
  await bar.click();
  const list = region.getByRole("listbox", { name: "Switch branch" });
  await expect(list.getByRole("option")).toHaveCount(3);
  await expect(list.getByRole("option", { selected: true })).toHaveText("main");
  await region.getByLabel("Filter branches").fill("fea");
  await expect(list.getByRole("option")).toHaveText(["feature/login"]);
  await list.getByRole("option", { name: "feature/login" }).click();
  await expect.poll(() => gitCalls(page, "switch")).toBe(1);
  expect(await lastGitArgs(page, "switch")).toContain("feature/login");

  await region.getByLabel("Filter branches").fill("");
  await list.getByRole("button", { name: "Delete fix/crash" }).click();
  await expect.poll(() => gitCalls(page, "deleteBranch")).toBe(1);
  // The checked-out branch cannot be deleted, so it offers no button.
  await expect(list.getByRole("button", { name: "Delete main" })).toHaveCount(0);
});

test("New Stash asks what to include, then for a message", async ({ page }) => {
  const region = await panel(page, { status: " M a.ts\0?? b.ts\0" });
  await region.getByLabel("Source Control view options").click();
  await page.getByRole("menuitem", { name: "Stashes" }).click();
  await region.getByRole("button", { name: "New Stash" }).click();
  await page.getByRole("option", { name: "Tracked changes and untracked files" }).click();
  await page.getByRole("textbox", { name: "Stash message (optional)" }).fill("wip");
  await page.getByRole("button", { name: "Stash", exact: true }).click();
  // The stash itself, not the refresh's `stash list` after it.
  const pushed = () =>
    page.evaluate(() =>
      (window as unknown as { __calls: { command: string; args: { args?: string[] } }[] }).__calls
        .map((call) => call.args.args ?? [])
        .find((args) => args[0] === "stash" && args[1] === "push"),
    );
  await expect.poll(pushed).toEqual(["stash", "push", "-u", "-m", "wip"]);
});

test("a menu action that asks twice keeps its second question open (Push to…)", async ({
  page,
}) => {
  // A dialog that opens another from its answer used to be cleared by the first one closing
  // itself, so every two-step Git action stopped after its first question.
  const region = await panel(page, {
    branchInfo: "# branch.oid abc\n# branch.head main\n",
    remotes: "origin\n",
  });
  await region.getByRole("button", { name: "Changes actions" }).click();
  await page.getByRole("menuitem", { name: /^Pull, Push/ }).click();
  await page.getByRole("menuitem", { name: "Push to…" }).click();
  await page.getByRole("option", { name: "origin" }).click();
  const branch = page.getByRole("textbox", { name: 'Push to "origin"' });
  await expect(branch).toHaveValue("main");
  await page.getByRole("button", { name: "Push", exact: true }).click();
  await expect
    .poll(() =>
      page.evaluate(() =>
        (window as unknown as { __calls: { command: string; args: { args?: string[] } }[] }).__calls
          .map((call) => call.args.args ?? [])
          .some((args) => args[0] === "push" && args.includes("origin")),
      ),
    )
    .toBe(true);
});

test("a leftover lock is offered for removal after an operation Git refused", async ({ page }) => {
  const region = await panel(page, {
    status: "M  a.ts\0",
    // Git's own refusal, and a lock file old enough for the native side to call leftover.
    fail: { commit: "fatal: Unable to create '.git/index.lock': File exists." },
    lock: { present: true, removable: true, ageSeconds: 420, reason: "" },
  });
  await region.getByLabel("Commit message").fill("a commit");
  await region.getByRole("button", { name: COMMIT_BUTTON }).click();

  const status = region.getByRole("status");
  await expect(status).toContainText("Another Git process is using this repository");
  const remove = region.getByRole("button", { name: "Remove stale lock" });
  await expect(remove).toBeVisible();

  // What it says before doing it: how old the file is, and what the risk is. ED-4.3: what it
  // could corrupt belongs to another program, so the question opens on Cancel.
  await remove.click();
  const lock = page.getByRole("dialog", { name: "Remove the leftover lock" });
  await expect(lock.getByRole("button", { name: "Cancel" })).toBeFocused();
  const said = await answerConfirm(page, true);
  await expect(status).toContainText("Try the operation again");
  await expect(remove).toHaveCount(0, { timeout: 10_000 });
  expect(said).toContain("7 minutes ago");
  expect(said).toContain("could corrupt");
});

test("a lock something is holding is explained instead of offered", async ({ page }) => {
  const region = await panel(page, {
    status: "M  a.ts\0",
    fail: { commit: "fatal: Unable to create '.git/index.lock': File exists." },
    lock: {
      present: true,
      removable: false,
      ageSeconds: 1,
      reason: "The lock was taken moments ago, so something is probably still using it.",
    },
  });
  await region.getByLabel("Commit message").fill("a commit");
  await region.getByRole("button", { name: COMMIT_BUTTON }).click();

  await expect(region.getByRole("status")).toContainText("moments ago");
  await expect(region.getByRole("button", { name: "Remove stale lock" })).toHaveCount(0);
});

/**
 * GIT-12.3: a file whose name Git could not spell in text is listed, named as unusable, and
 * every control that would act on it is disabled.
 *
 * Listed rather than hidden on purpose: `git status` is not clean, and a change the user cannot
 * see at all leaves them with no way to find out why. Disabled rather than silently ignored
 * because there is no pathspec that could name the file -- Yavin's argv is `string`, and the
 * bytes on disk cannot be put into one.
 */
test("GIT-12.3 a file whose name is not valid text is named as unusable and cannot be acted on", async ({
  page,
}) => {
  const region = await panel(page, {
    // One readable file, one whose name came back with a replacement character, and the flag
    // that says those bytes really were undecodable.
    status: " M good.ts\0 M b\uFFFDd.ts\0",
    statusNotUtf8: true,
  });

  // It is there, and it says why it cannot be used.
  const unusable = region.locator("[data-change-row][data-unsupported-name=true]");
  await expect(unusable).toHaveCount(1);
  await expect(unusable).toContainText("Yavin cannot act on this file: its name is not valid text");
  await expect(unusable).toHaveAttribute("aria-disabled", "true");

  // Its neighbour is untouched: the flag covers the whole of Git's output, but only the path
  // that actually carries the replacement character is unusable.
  const good = region.getByRole("button", { name: "Open diff for /work/good.ts" });
  await expect(good).toHaveCount(1);
  await expect(good).not.toHaveAttribute("aria-disabled", "true");

  // Every control on the row refuses. `toBeDisabled` covers the real `disabled` attribute, which
  // is what stops a click reaching the handler at all.
  for (const control of await unusable.getByRole("button").all())
    await expect(control).toBeDisabled();
  await expect(unusable.getByRole("checkbox")).toBeDisabled();

  // And the row itself does not open a diff. Forced, because Playwright refuses an ordinary
  // click on an element reporting `aria-disabled` -- which is itself the first half of the
  // answer; the force is what proves the handler is gated too and not merely unreachable.
  const before = await gitCalls(page, "status");
  await unusable.click({ force: true });
  await expect(region.getByRole("button", { name: /^Open diff for \/work\/b/ })).toHaveCount(0);
  expect(await gitCalls(page, "status")).toBe(before);
});

/** GIT-12.3: and a bulk action says it left the file out, rather than appearing to cover it. */
test("GIT-12.3 Stage All says which files it could not stage because of their names", async ({
  page,
}) => {
  const region = await panel(page, {
    status: " M good.ts\0 M b\uFFFDd.ts\0",
    statusNotUtf8: true,
  });

  await region.getByRole("button", { name: /^Stage All/ }).click();
  const message = region.getByText(/Staged 1 file/);
  await expect(message).toBeVisible();
  await expect(message).toContainText("its name is not valid text");
});

test("GIT-11.2 an untracked file's row offers a delete, which must be confirmed before anything goes", async ({
  page,
}) => {
  const region = await panel(page, { status: " M a.ts\0?? new.txt\0" });
  await region
    .getByRole("button", { name: "Open diff for /work/new.txt" })
    .click({ button: "right" });
  const menu = page.getByRole("menu", { name: "File actions" });
  const item = menu.getByRole("menuitem", { name: "Delete Untracked File…" });
  await expect(item).toBeVisible();
  await item.click();

  // ED-4.3: it loses a whole file, so focus starts on Cancel -- a reflexive Enter does not
  // delete. The wording is the other half of this: it has to say "Delete", name the file, and
  // not read like Discard's "discard saved changes".
  const dialog = page.getByRole("dialog", { name: "Delete untracked file" });
  await expect(dialog.getByRole("button", { name: "Cancel" })).toBeFocused();
  const said = (await dialog.textContent()) ?? "";
  expect(said).toContain("/work/new.txt");
  expect(said).toContain("Recycle Bin");
  expect(said).not.toContain("discard saved changes");
  await page.keyboard.press("Enter");
  await expect(dialog).toHaveCount(0);
  expect(await deletedPaths(page)).toEqual([]);

  // Accepted, it goes -- to the Recycle Bin, not for good.
  await region
    .getByRole("button", { name: "Open diff for /work/new.txt" })
    .click({ button: "right" });
  await menu.getByRole("menuitem", { name: "Delete Untracked File…" }).click();
  await answerConfirm(page, true);
  expect(await deletedPaths(page)).toEqual([{ path: "/work/new.txt", permanent: false }]);
  // Not a discard: Git was never asked to restore anything, and no copy was taken.
  expect(await discardedPaths(page)).toEqual([]);
  expect(await copiedPaths(page)).toEqual([]);
});

test("GIT-11.2 a tracked file's row offers no delete, and an untracked one no Discard", async ({
  page,
}) => {
  const region = await panel(page, { status: " M a.ts\0?? new.txt\0" });
  await region.getByRole("button", { name: "Open diff for /work/a.ts" }).click({ button: "right" });
  const menu = page.getByRole("menu", { name: "File actions" });
  await expect(menu.getByRole("menuitem", { name: "Delete Untracked File…" })).toHaveCount(0);
  await expect(menu.getByRole("menuitem", { name: "Discard Changes" })).toBeVisible();
  await page.keyboard.press("Escape");

  // And the pair the other way round, which is the whole point of GIT-11.2: Discard is there
  // but disabled and says why, and the delete is what actually applies.
  await region
    .getByRole("button", { name: "Open diff for /work/new.txt" })
    .click({ button: "right" });
  await expect(menu.getByRole("menuitem", { name: "Delete Untracked File…" })).toBeVisible();
  await expect(menu.getByRole("menuitem", { name: "Discard Changes" })).toHaveAttribute(
    "aria-disabled",
    "true",
  );
});

test("GIT-11.2 Delete All Untracked Files names the count, and takes only the untracked files", async ({
  page,
}) => {
  // Two untracked files, one tracked and modified, one staged. Only the first two may go.
  const region = await panel(page, { status: " M a.ts\0M  b.ts\0?? new.txt\0?? other.txt\0" });
  const button = region.getByRole("button", { name: "Delete All Untracked Files…" });
  await expect(button).toBeEnabled();
  await expect(button).toHaveAttribute("title", /2 untracked files/);
  await button.click();

  const said = await answerConfirm(page, true);
  expect(said).toContain("2 untracked files");
  expect(said).toContain("Recycle Bin");
  expect(await deletedPaths(page)).toEqual([
    { path: "/work/new.txt", permanent: false },
    { path: "/work/other.txt", permanent: false },
  ]);
  // The tracked files are untouched: a delete is not a discard, and must not become one.
  expect(await discardedPaths(page)).toEqual([]);
  await expect(region.getByRole("status")).toContainText(
    "Moved 2 untracked files to the Recycle Bin.",
  );
});

test("GIT-11.2 with nothing untracked the delete-all button is off and says why", async ({
  page,
}) => {
  const region = await panel(page, { status: " M a.ts\0M  b.ts\0" });
  const button = region.getByRole("button", { name: "Delete All Untracked Files…" });
  await expect(button).toBeDisabled();
  // Never a silent no-op: the title says what it covers even when it can do nothing.
  await expect(button).toHaveAttribute("title", /no untracked files/);
  expect(await deletedPaths(page)).toEqual([]);
});

test("GIT-11.2 a partly failed delete-all says how many went and names the one that did not", async ({
  page,
}) => {
  const region = await panel(page, { status: "?? a.txt\0?? b.txt\0?? c.txt\0" });
  await page.evaluate(() => {
    (window as unknown as { __failDelete: string[] }).__failDelete = ["/work/b.txt"];
  });
  await region.getByRole("button", { name: "Delete All Untracked Files…" }).click();
  await answerConfirm(page, true);

  const status = region.getByRole("status");
  await expect(status).toContainText("Deleted 2 of 3 files.");
  await expect(status).toContainText("/work/b.txt");
  await expect(status).toContainText("Permission denied");
  // The other two really did go, and the failure of one did not stop them.
  expect((await deletedPaths(page)).map((entry) => entry.path)).toEqual([
    "/work/a.txt",
    "/work/c.txt",
  ]);
});

test("GIT-11.2 declining the delete-all confirmation changes nothing", async ({ page }) => {
  const region = await panel(page, { status: "?? a.txt\0?? b.txt\0" });
  await region.getByRole("button", { name: "Delete All Untracked Files…" }).click();
  const dialog = page.getByRole("dialog", { name: "Delete all untracked files" });
  await expect(dialog.getByRole("button", { name: "Cancel" })).toBeFocused();
  await answerConfirm(page, false);
  await expect(dialog).toHaveCount(0);
  expect(await deletedPaths(page)).toEqual([]);
});

test("GIT-11.3 a both-deleted row offers Confirm deletion and neither side", async ({ page }) => {
  // Both sides deleted it, so there is no stage 2 and no stage 3: Ours and Theirs could only
  // fail. Before this they were shown anyway and nothing could clear the conflict at all.
  const region = await panel(page, { state: "merge", status: "DD gone.ts\0" });
  await expect(region.getByRole("button", { name: /Open diff for .*gone\.ts/ })).toBeVisible();
  await expect(region.getByRole("button", { name: /Accept current change/ })).toHaveCount(0);
  await expect(region.getByRole("button", { name: /Accept incoming change/ })).toHaveCount(0);

  const confirm = region.getByRole("button", { name: /Confirm deletion for/ });
  await expect(confirm).toBeVisible();
  // The row says what it does to the index, since "Confirm deletion" alone does not.
  await expect(confirm).toHaveAttribute("title", /index/);
  await expect(region.getByRole("button", { name: /Keep this file for/ })).toHaveCount(0);
  await expect(region.getByRole("button", { name: /Delete this file for/ })).toHaveCount(0);
});

test("GIT-11.3 a deleted-by-them row offers Keep and Delete, and only the side that exists", async ({
  page,
}) => {
  // UD: we kept it, they deleted it. Stage 2 exists and stage 3 does not.
  const region = await panel(page, { state: "merge", status: "UD theirs-gone.ts\0" });
  await expect(region.getByRole("button", { name: /Accept current change/ })).toBeVisible();
  await expect(region.getByRole("button", { name: /Accept incoming change/ })).toHaveCount(0);
  await expect(region.getByRole("button", { name: /Keep this file for/ })).toBeVisible();
  await expect(region.getByRole("button", { name: /Delete this file for/ })).toBeVisible();
  await expect(region.getByRole("button", { name: /Confirm deletion for/ })).toHaveCount(0);
});

test("GIT-11.3 a deleted-by-us row offers the incoming side and not ours", async ({ page }) => {
  // DU, the mirror image: stage 3 exists and stage 2 does not.
  const region = await panel(page, { state: "merge", status: "DU ours-gone.ts\0" });
  await expect(region.getByRole("button", { name: /Accept current change/ })).toHaveCount(0);
  await expect(region.getByRole("button", { name: /Accept incoming change/ })).toBeVisible();
  await expect(region.getByRole("button", { name: /Keep this file for/ })).toBeVisible();
});

test("GIT-11.3 a both-modified row still offers both sides and no file-level action", async ({
  page,
}) => {
  // The case with a real merge to do: gating must not have narrowed it.
  const region = await panel(page, { state: "merge", status: "UU conflict.ts\0" });
  await expect(region.getByRole("button", { name: /Accept current change/ })).toBeVisible();
  await expect(region.getByRole("button", { name: /Accept incoming change/ })).toBeVisible();
  await expect(region.getByRole("button", { name: /Confirm deletion for/ })).toHaveCount(0);
  await expect(region.getByRole("button", { name: /Keep this file for/ })).toHaveCount(0);
  await expect(region.getByRole("button", { name: /Delete this file for/ })).toHaveCount(0);
});

test("GIT-11.3 confirming a both-deleted conflict clears it and unblocks Continue", async ({
  page,
}) => {
  // This is what the issue is for: before, a both-deleted conflict could not be cleared from
  // anywhere, so Continue stayed disabled and the merge could only be aborted.
  const region = await panel(page, { state: "merge", status: "DD gone.ts\0" });
  const banner = region.getByRole("alert").filter({ hasText: "in progress" });
  await expect(banner.getByRole("button", { name: "Continue" })).toBeDisabled();

  await region.getByRole("button", { name: /Confirm deletion for/ }).click();

  // `git rm --cached`, and never a bare `rm`: the allow-list is unchanged by this flow.
  await expect
    .poll(() =>
      page.evaluate(() =>
        (window as unknown as { __calls: { args: { args?: string[] } }[] }).__calls.some(
          (call) => call.args.args?.[0] === "rm" && call.args.args?.includes("--cached") === true,
        ),
      ),
    )
    .toBe(true);
  await expect
    .poll(() =>
      page.evaluate(() =>
        (window as unknown as { __calls: { args: { args?: string[] } }[] }).__calls.some(
          (call) => call.args.args?.[0] === "rm" && !call.args.args?.includes("--cached"),
        ),
      ),
    )
    .toBe(false);

  // With nothing unmerged left, the merge can be finished.
  await update(page, { status: "" });
  await expect(banner.getByRole("button", { name: "Continue" })).toBeEnabled();
});

test("GIT-11.3 deleting the file in a conflict sends it to the Recycle Bin", async ({ page }) => {
  // The working-tree half goes through `delete_path`, not `git rm`, so agreeing to a deletion in
  // a merge is still one act the user can take back (GIT-11.2).
  const region = await panel(page, { state: "merge", status: "UD theirs-gone.ts\0" });
  await region.getByRole("button", { name: /Delete this file for/ }).click();
  await expect
    .poll(() => deletedPaths(page))
    .toEqual([{ path: "/work/theirs-gone.ts", permanent: false }]);
});

test("GIT-12.2 a repository left mid-`am` offers the patch actions, not Abort Rebase", async ({
  page,
}) => {
  // `git am` and `git rebase --apply` share the `rebase-apply` directory, so an interrupted
  // patch application used to be reported as a rebase. The banner then offered "Abort Rebase",
  // which ran `git rebase --abort`, failed, and left the `am` exactly where it was.
  const region = await panel(page, { state: "am", status: "UU conflict.ts\0" });

  const banner = region.getByRole("alert").filter({ hasText: "in progress" });
  await expect(banner).toContainText(/patch application in progress/i);
  await expect(banner).not.toContainText(/rebase/i);
  await expect(banner).toContainText("Resolve 1 conflicted file, stage each one, then continue.");

  // All three, because an `am` does process a sequence of patches.
  await expect(banner.getByRole("button", { name: "Abort" })).toBeEnabled();
  await expect(banner.getByRole("button", { name: "Skip" })).toBeEnabled();
  await expect(banner.getByRole("button", { name: "Continue" })).toBeDisabled();

  await update(page, { status: "M  conflict.ts\0" });
  await expect(banner.getByRole("button", { name: "Continue" })).toBeEnabled();
  await banner.getByRole("button", { name: "Continue" }).click();
  await expect.poll(() => gitCalls(page, "continue")).toBe(1);
  expect(await gitArgv(page, "am"), "the resolution runs `git am`, not `git rebase`").toContain(
    "--continue",
  );
});

test("GIT-12.2 a running bisect offers only a reset, and says what it does", async ({ page }) => {
  // There is no "continue" for a bisect: the next step is marking the current commit good or
  // bad, which this panel does not collect. A button that cannot work is worse than none.
  const region = await panel(page, { state: "bisect", status: "" });

  const banner = region.getByRole("alert").filter({ hasText: "in progress" });
  await expect(banner).toContainText(/bisect in progress/i);
  await expect(banner).toContainText("A bisect is running.");
  await expect(banner.getByRole("button", { name: "Continue" })).toHaveCount(0);
  await expect(banner.getByRole("button", { name: "Skip" })).toHaveCount(0);

  // Named for what it runs, and its confirmation does not claim to undo resolved conflicts --
  // a bisect has none.
  const reset = banner.getByRole("button", { name: "Reset bisect" });
  await expect(reset).toBeEnabled();
  await reset.click();
  const dialog = page.getByRole("dialog", { name: "Reset bisect" });
  await expect(dialog).toContainText("the branch goes back to where the search started", {
    ignoreCase: true,
  });
  await expect(dialog).not.toContainText(/conflicts you have already resolved/i);
  await dialog.getByRole("button", { name: "Reset Bisect" }).click();
  await expect.poll(() => gitCalls(page, "abort")).toBe(1);
  expect(await gitArgv(page, "bisect"), "leaving a bisect is `bisect reset`").toContain("reset");
});

test("GIT-12.2 the gap between picks of a range is not an idle repository", async ({ page }) => {
  // The user resolved a conflicted pick and pressed the ordinary Commit, which clears
  // CHERRY_PICK_HEAD while `sequencer/todo` still lists picks to do. That read as idle, so the
  // panel offered a normal commit on top of a half-applied sequence.
  const region = await panel(page, { state: "sequencer", status: "" });

  const banner = region.getByRole("alert").filter({ hasText: "in progress" });
  await expect(banner).toContainText(/cherry-pick sequence in progress/i);
  await expect(banner).toContainText("still waiting to be applied");
  // Nothing is mid-apply, so there is no commit to skip past.
  await expect(banner.getByRole("button", { name: "Skip" })).toHaveCount(0);

  await banner.getByRole("button", { name: "Continue" }).click();
  await expect.poll(() => gitCalls(page, "continue")).toBe(1);
  expect(await gitArgv(page, "cherry-pick")).toContain("--continue");
});
