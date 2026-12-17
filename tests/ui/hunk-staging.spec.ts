import { test, expect } from "@playwright/test";
import type { Page } from "@playwright/test";
import { openApp } from "./app-harness";

const TWO_HUNK_DIFF = [
  "diff --git a/a.ts b/a.ts",
  "index abc..def 100644",
  "--- a/a.ts",
  "+++ b/a.ts",
  "@@ -1,2 +1,2 @@",
  " one",
  "-two",
  "+TWO",
  "@@ -10,2 +10,3 @@",
  " ten",
  "+eleven",
  " twelve",
].join("\n");

const SECOND_HUNK_ONLY = [
  "diff --git a/a.ts b/a.ts",
  "index abc..def 100644",
  "--- a/a.ts",
  "+++ b/a.ts",
  "@@ -10,2 +10,3 @@",
  " ten",
  "+eleven",
  " twelve",
].join("\n");

const FIRST_HUNK_ONLY = [
  "diff --git a/a.ts b/a.ts",
  "index abc..def 100644",
  "--- a/a.ts",
  "+++ b/a.ts",
  "@@ -1,2 +1,2 @@",
  " one",
  "-two",
  "+TWO",
].join("\n");

async function panel(page: Page, bothDiff: string = TWO_HUNK_DIFF) {
  await page.addInitScript(
    (diffs) => {
      const calls: { command: string; args: Record<string, unknown> }[] = [];
      const ok = (stdout: string) => ({ stdout, stderr: "", code: 0, truncated: false });
      let applied = false;
      Object.assign(window, {
        __calls: calls,
        isTauri: true,
        __TAURI_INTERNALS__: {
          metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
          transformCallback: () => 1,
          unregisterCallback: () => {},
          invoke: async (command: string, args: Record<string, unknown> = {}) => {
            calls.push({ command, args });
            if (command === "get_default_workspace") return "/work";
            if (command === "list_workspace_files")
              return {
                path: "/work",
                name: "work",
                is_dir: true,
                children: [{ path: "/work/a.ts", name: "a.ts", is_dir: false, children: null }],
              };
            if (command === "read_file_content") return "contents";
            if (command === "git_open_repo") return { repoId: "/work", root: "/work" };
            if (command === "git_repo_state") return "";
            if (command === "git_exec") {
              const argv = (args.args as string[] | undefined) ?? [];
              if (argv[0] === "status" && argv.includes("--porcelain=v2"))
                return ok("# branch.head main\n");
              if (argv[0] === "status") return ok(applied ? " M a.ts\0" : " M a.ts\0");
              if (argv[0] === "for-each-ref" || argv[0] === "remote") return ok("");
              if (argv[0] === "diff") {
                if (argv.includes("--cached")) return ok(applied ? diffs.first : "");
                return ok(applied ? diffs.second : diffs.both);
              }
              // GIT-12.4: the two reads that name a file's bytes. `__blob` lets a test move them
              // under the diff, which is how "the file changed since this diff was shown" is
              // spelled without a real Git.
              if (argv[0] === "hash-object") {
                const blob = (window as unknown as { __blob?: string }).__blob ?? "aaa";
                return ok(`${blob}\n`);
              }
              if (argv[0] === "ls-files" && argv.includes("-s")) {
                const blob = (window as unknown as { __blob?: string }).__blob ?? "aaa";
                return ok(`100644 ${blob} 0\ta.ts\n`);
              }
              if (argv[0] === "apply" && argv.includes("--cached")) {
                applied = true;
                return ok("");
              }
              return ok("");
            }
            return null;
          },
        },
        __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
      });
    },
    { both: bothDiff, first: FIRST_HUNK_ONLY, second: SECOND_HUNK_ONLY },
  );
  await openApp(page);
  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  const region = page.getByRole("complementary", { name: "Source control" });
  await expect(region).toBeVisible();
  return region;
}

const applyCalls = (page: Page) =>
  page.evaluate(() =>
    (
      window as unknown as { __calls: { command: string; args: { args?: string[] } }[] }
    ).__calls.filter((c) => c.command === "git_exec" && c.args.args?.[0] === "apply"),
  );

test("staging one hunk sends only that hunk's patch and leaves the other unstaged", async ({
  page,
}) => {
  const region = await panel(page);
  await region.getByText("a.ts").click();

  const diffView = page.locator("section[aria-label='Git diff editor']");
  await expect(diffView).toBeVisible();
  await expect(diffView.getByText("TWO", { exact: true })).toBeVisible();
  await expect(diffView.getByText("eleven")).toBeVisible();

  await diffView.getByRole("button", { name: "Stage Hunk" }).first().click();

  const calls = await applyCalls(page);
  assertPatchContainsOnlyFirstHunk(calls);

  // After staging, the (now unstaged-only) diff refreshes to show just the second hunk.
  await expect(diffView.getByText("eleven")).toBeVisible();
  await expect(diffView.getByText("TWO", { exact: true })).toHaveCount(0);
});

test("ED-4.3 Discard Hunk asks through the app's dialog, and a reflexive Enter does not discard", async ({
  page,
}) => {
  const region = await panel(page);
  await region.getByText("a.ts").click();

  const diffView = page.locator("section[aria-label='Git diff editor']");
  const discard = diffView.getByRole("button", { name: "Discard Hunk" }).first();
  await discard.click();

  // The question used to be the platform's `confirm`, which puts its default on OK: the one
  // confirmation in the diff view whose own text said "This cannot be undone" was the one a
  // reflexive Enter did. Now it is the app's dialog, and focus starts on Cancel.
  const dialog = page.getByRole("dialog", { name: "Discard hunk" });
  await expect(dialog).toContainText("cannot be got back");
  await expect(dialog.getByRole("button", { name: "Cancel" })).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(dialog).toHaveCount(0);
  expect(await applyCalls(page)).toEqual([]);

  // Asked for deliberately, it discards exactly the hunk whose button was clicked.
  await discard.click();
  await dialog.getByRole("button", { name: "Discard Hunk" }).click();
  await expect.poll(async () => (await applyCalls(page)).length).toBe(1);
  assertPatchContainsOnlyFirstHunk(await applyCalls(page));
});

test("a file open in an editor keeps its hunk actions until it has unsaved edits", async ({
  page,
}) => {
  const region = await panel(page);
  await page.getByTitle("Explorer (Ctrl+Shift+E)").click();
  await page.getByRole("treeitem", { name: "a.ts" }).click();
  await expect(page.getByRole("textbox", { name: "a.ts", exact: true })).toBeFocused();

  // Open but clean: the diff describes exactly what the editor holds.
  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  await region.getByText("a.ts").click();
  const diffView = page.locator("section[aria-label='Git diff editor']");
  await expect(diffView.getByRole("button", { name: "Stage Hunk" }).first()).toBeVisible();
  await expect(diffView.getByRole("note")).toHaveCount(0);

  // Edited and unsaved: the diff no longer describes the editor, so hunks cannot be staged.
  await page.getByTitle("Explorer (Ctrl+Shift+E)").click();
  await page.getByRole("treeitem", { name: "a.ts" }).click();
  await expect(page.getByRole("textbox", { name: "a.ts", exact: true })).toBeFocused();
  await page.keyboard.type("x");
  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  await region.getByText("a.ts").click();
  await expect(diffView.getByRole("note")).toContainText("unsaved edits");
  await expect(diffView.getByRole("button", { name: "Stage Hunk" })).toHaveCount(0);
});

test("split view shows the old and new lines side by side and still stages hunks", async ({
  page,
}) => {
  const region = await panel(page);
  await region.getByText("a.ts").click();

  const diffView = page.locator("section[aria-label='Git diff editor']");
  await diffView.getByRole("button", { name: "Toggle split view" }).click();

  const split = diffView.locator("[aria-label='Split diff view']");
  await expect(split).toBeVisible();
  await expect(split.getByText("two", { exact: true })).toBeVisible();
  await expect(split.getByText("TWO", { exact: true })).toBeVisible();
  await expect(split.getByText("eleven")).toBeVisible();

  await split.getByRole("button", { name: "Stage Hunk" }).first().click();
  const calls = await applyCalls(page);
  assertPatchContainsOnlyFirstHunk(calls);
});

test("a staged file's diff offers Unstage Hunk, not Stage or Discard", async ({ page }) => {
  await page.addInitScript((diff) => {
    const ok = (stdout: string) => ({ stdout, stderr: "", code: 0, truncated: false });
    Object.assign(window, {
      isTauri: true,
      __TAURI_INTERNALS__: {
        metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
        transformCallback: () => 1,
        unregisterCallback: () => {},
        invoke: async (command: string, args: Record<string, unknown> = {}) => {
          if (command === "get_default_workspace") return "/work";
          if (command === "list_workspace_files")
            return {
              path: "/work",
              name: "work",
              is_dir: true,
              children: [{ path: "/work/a.ts", name: "a.ts", is_dir: false, children: null }],
            };
          if (command === "git_open_repo") return { repoId: "/work", root: "/work" };
          if (command === "git_repo_state") return "";
          if (command === "git_exec") {
            const argv = (args.args as string[] | undefined) ?? [];
            if (argv[0] === "status" && argv.includes("--porcelain=v2"))
              return ok("# branch.head main\n");
            if (argv[0] === "status") return ok("M  a.ts\0");
            if (argv[0] === "for-each-ref" || argv[0] === "remote") return ok("");
            if (argv[0] === "diff") return ok(diff);
            return ok("");
          }
          return null;
        },
      },
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
    });
  }, FIRST_HUNK_ONLY);
  await openApp(page);
  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  const region = page.getByRole("complementary", { name: "Source control" });
  await region.getByText("a.ts").click();

  const diffView = page.locator("section[aria-label='Git diff editor']");
  await expect(diffView.getByRole("button", { name: "Unstage This Hunk" })).toBeVisible();
  await expect(diffView.getByRole("button", { name: "Stage Hunk" })).toHaveCount(0);
  await expect(diffView.getByRole("button", { name: "Discard Hunk" })).toHaveCount(0);
});

test("a staged renamed-and-modified file's diff shows the actual change, not a full-file add", async ({
  page,
}) => {
  const RENAME_DIFF = [
    "diff --git a/a.ts b/b.ts",
    "similarity index 80%",
    "rename from a.ts",
    "rename to b.ts",
    "--- a/a.ts",
    "+++ b/b.ts",
    "@@ -1,3 +1,3 @@",
    " one",
    "-two",
    "+TWO",
    " three",
  ].join("\n");
  await page.addInitScript((diff) => {
    const ok = (stdout: string) => ({ stdout, stderr: "", code: 0, truncated: false });
    Object.assign(window, {
      isTauri: true,
      __TAURI_INTERNALS__: {
        metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
        transformCallback: () => 1,
        unregisterCallback: () => {},
        invoke: async (command: string, args: Record<string, unknown> = {}) => {
          if (command === "get_default_workspace") return "/work";
          if (command === "list_workspace_files")
            return {
              path: "/work",
              name: "work",
              is_dir: true,
              children: [{ path: "/work/b.ts", name: "b.ts", is_dir: false, children: null }],
            };
          if (command === "git_open_repo") return { repoId: "/work", root: "/work" };
          if (command === "git_repo_state") return "";
          if (command === "git_exec") {
            const argv = (args.args as string[] | undefined) ?? [];
            if (argv[0] === "status" && argv.includes("--porcelain=v2"))
              return ok("# branch.head main\n");
            if (argv[0] === "status") return ok("R  b.ts\0a.ts\0");
            if (argv[0] === "for-each-ref" || argv[0] === "remote") return ok("");
            if (argv[0] === "diff") {
              // The fix requires -M plus BOTH paths as pathspecs; a call missing
              // either would (with real Git) produce a full-file-added diff instead.
              const hasBoth = argv.includes("b.ts") && argv.includes("a.ts");
              const hasRenameFlag = argv.includes("-M");
              return ok(hasBoth && hasRenameFlag ? diff : "");
            }
            return ok("");
          }
          return null;
        },
      },
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
    });
  }, RENAME_DIFF);
  await openApp(page);
  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  const region = page.getByRole("complementary", { name: "Source control" });
  await region.getByText("b.ts").click();

  const diffView = page.locator("section[aria-label='Git diff editor']");
  await expect(diffView).toBeVisible();
  await expect(diffView.getByText("TWO", { exact: true })).toBeVisible();
  await expect(diffView.getByText("diff --git a/a.ts b/b.ts")).toBeVisible();
});

test("after a hunk action on a renamed file the reloaded diff is still the rename diff", async ({
  page,
}) => {
  const RENAME_TWO_HUNKS = [
    "diff --git a/a.ts b/b.ts",
    "similarity index 80%",
    "rename from a.ts",
    "rename to b.ts",
    "--- a/a.ts",
    "+++ b/b.ts",
    "@@ -1,3 +1,3 @@",
    " one",
    "-two",
    "+TWO",
    " three",
    "@@ -20,2 +20,3 @@",
    " twenty",
    "+twenty-one",
    " twenty-two",
  ].join("\n");
  await page.addInitScript((diff) => {
    const calls: string[][] = [];
    const ok = (stdout: string) => ({ stdout, stderr: "", code: 0, truncated: false });
    Object.assign(window, {
      __diffCalls: calls,
      isTauri: true,
      __TAURI_INTERNALS__: {
        metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
        transformCallback: () => 1,
        unregisterCallback: () => {},
        invoke: async (command: string, args: Record<string, unknown> = {}) => {
          if (command === "get_default_workspace") return "/work";
          if (command === "list_workspace_files")
            return {
              path: "/work",
              name: "work",
              is_dir: true,
              children: [{ path: "/work/b.ts", name: "b.ts", is_dir: false, children: null }],
            };
          if (command === "git_open_repo") return { repoId: "/work", root: "/work" };
          if (command === "git_repo_state") return "";
          if (command === "git_exec") {
            const argv = (args.args as string[] | undefined) ?? [];
            if (argv[0] === "status" && argv.includes("--porcelain=v2"))
              return ok("# branch.head main\n");
            if (argv[0] === "status") return ok("R  b.ts\0a.ts\0");
            if (argv[0] === "for-each-ref" || argv[0] === "remote") return ok("");
            if (argv[0] === "diff") {
              calls.push(argv);
              // Without BOTH paths real Git shows the rename as a whole new file, which
              // the mock models as an empty result (the view then closes).
              return ok(argv.includes("b.ts") && argv.includes("a.ts") ? diff : "");
            }
            return ok("");
          }
          return null;
        },
      },
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
    });
  }, RENAME_TWO_HUNKS);
  await openApp(page);
  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  const region = page.getByRole("complementary", { name: "Source control" });
  await region.getByText("b.ts").click();

  const diffView = page.locator("section[aria-label='Git diff editor']");
  await expect(diffView.getByText("diff --git a/a.ts b/b.ts")).toBeVisible();
  const before = await page.evaluate(
    () => (window as unknown as { __diffCalls: string[][] }).__diffCalls.length,
  );

  await diffView.getByRole("button", { name: "Unstage This Hunk" }).first().click();

  // The reload after the action asked for both sides of the rename...
  await expect
    .poll(() =>
      page.evaluate(
        (n) => (window as unknown as { __diffCalls: string[][] }).__diffCalls.slice(n),
        before,
      ),
    )
    .toContainEqual(expect.arrayContaining(["-M", "b.ts", "a.ts"]));
  // ...so the view is still the rename diff instead of collapsing to "no diff".
  await expect(diffView.getByText("diff --git a/a.ts b/b.ts")).toBeVisible();
});

test("a failed hunk stage shows a clear message and reloads the now-provably-stale diff", async ({
  page,
}) => {
  await page.addInitScript((diff) => {
    const ok = (stdout: string) => ({ stdout, stderr: "", code: 0, truncated: false });
    let diffCalls = 0;
    Object.assign(window, {
      isTauri: true,
      __diffCalls: () => diffCalls,
      __TAURI_INTERNALS__: {
        metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
        transformCallback: () => 1,
        unregisterCallback: () => {},
        invoke: async (command: string, args: Record<string, unknown> = {}) => {
          if (command === "get_default_workspace") return "/work";
          if (command === "list_workspace_files")
            return {
              path: "/work",
              name: "work",
              is_dir: true,
              children: [{ path: "/work/a.ts", name: "a.ts", is_dir: false, children: null }],
            };
          if (command === "git_open_repo") return { repoId: "/work", root: "/work" };
          if (command === "git_repo_state") return "";
          if (command === "git_exec") {
            const argv = (args.args as string[] | undefined) ?? [];
            if (argv[0] === "status" && argv.includes("--porcelain=v2"))
              return ok("# branch.head main\n");
            if (argv[0] === "status") return ok(" M a.ts\0");
            if (argv[0] === "for-each-ref" || argv[0] === "remote") return ok("");
            if (argv[0] === "diff") {
              diffCalls++;
              return ok(diff);
            }
            if (argv[0] === "apply") throw "error: a.ts: patch does not apply";
            return ok("");
          }
          return null;
        },
      },
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
    });
  }, FIRST_HUNK_ONLY);
  await openApp(page);
  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  const region = page.getByRole("complementary", { name: "Source control" });
  await region.getByText("a.ts").click();

  const diffView = page.locator("section[aria-label='Git diff editor']");
  const callsBefore = await page.evaluate(() =>
    (window as unknown as { __diffCalls: () => number }).__diffCalls(),
  );
  await diffView.getByRole("button", { name: "Stage Hunk" }).first().click();

  await expect(region.getByText(/no longer matches the file/)).toBeVisible();
  await expect
    .poll(() =>
      page.evaluate(() => (window as unknown as { __diffCalls: () => number }).__diffCalls()),
    )
    .toBeGreaterThan(callsBefore);
});

function assertPatchContainsOnlyFirstHunk(calls: { args: { args?: string[]; input?: string } }[]) {
  expect(calls.length).toBe(1);
  const patch = calls[0].args.input ?? "";
  expect(patch).toContain("@@ -1,2 +1,2 @@");
  expect(patch).not.toContain("@@ -10,2 +10,3 @@");
  expect(patch).not.toContain("eleven");
}

test("a diff with one enormous changed line opens promptly and keeps the whole line", async ({
  page,
}) => {
  const long = "word ".repeat(10000);
  const bigDiff = [
    "diff --git a/a.ts b/a.ts",
    "index abc..def 100644",
    "--- a/a.ts",
    "+++ b/a.ts",
    "@@ -1,1 +1,1 @@",
    `-${long}`,
    `+${long}changed`,
  ].join("\n");
  const region = await panel(page, bigDiff);
  await region.getByText("a.ts").click();

  const diffView = page.locator("section[aria-label='Git diff editor']");
  // Word-level LCS on 20,000 tokens per side would need minutes and gigabytes.
  await expect(diffView.getByText("changed", { exact: false }).first()).toBeVisible({
    timeout: 10000,
  });
});

// GIT-10. A patch of two files (what "View Stash..." and a commit's diff are): the second
// file's own header lines used to be read as lines of the first file's last hunk.
const TWO_FILE_DIFF = [
  "diff --git a/a.ts b/a.ts",
  "index abc..def 100644",
  "--- a/a.ts",
  "+++ b/a.ts",
  "@@ -1,2 +1,2 @@",
  " one",
  "-two",
  "+TWO",
  "diff --git a/b.ts b/b.ts",
  "index 123..456 100644",
  "--- a/b.ts",
  "+++ b/b.ts",
  "@@ -40,1 +40,2 @@",
  " forty",
  "+forty-one",
].join("\n");

test("GIT-10 a diff of two files counts and numbers each file's own lines", async ({ page }) => {
  const region = await panel(page, TWO_FILE_DIFF);
  await region.getByText("a.ts").click();
  const diffView = page.locator("section[aria-label='Git diff editor']");
  await expect(diffView.getByText("forty-one")).toBeVisible();
  // Two lines added and one removed in all: `+++ b/b.ts` and `--- a/b.ts` are not changes.
  await expect(diffView.getByText("+2", { exact: true })).toBeVisible();
  await expect(diffView.getByText("-1", { exact: true })).toBeVisible();
  await expect(diffView.getByText("+3", { exact: true })).toHaveCount(0);
  // The second file's lines are numbered from its own hunk header, not on from the first's.
  await expect(diffView.getByText("41", { exact: true }).first()).toBeVisible();
});

test("GIT-12.4 a hunk action on a diff that is no longer current is refused before any apply", async ({
  page,
}) => {
  // `git apply`'s own context matching cannot catch this: the patch would apply cleanly against
  // bytes the user never saw. So the refusal has to happen before `apply` is reached, and the
  // assertion that matters is that no `apply` was sent at all.
  const region = await panel(page);
  await region.getByText("a.ts").click();
  const diffView = page.locator("section[aria-label='Git diff editor']");
  await expect(diffView.getByText("TWO", { exact: true })).toBeVisible();

  // The file changes under the open diff, as a save from another editor or a terminal would
  // leave it: Git now names different bytes than when this diff was computed.
  await page.evaluate(() => {
    (window as unknown as { __blob?: string }).__blob = "bbb";
  });

  await diffView.getByRole("button", { name: "Stage Hunk" }).first().click();

  await expect(region.getByText(/out of date/i)).toBeVisible();
  await expect(region.getByText(/Reopen the diff and try again/i)).toBeVisible();
  expect(await applyCalls(page), "nothing was applied").toEqual([]);
});

test("GIT-12.4 a hunk action goes through when the diff is still current", async ({ page }) => {
  // The other half: the guard must not refuse ordinary work. Same flow, nothing changed
  // underneath, and the apply still happens -- so a passing refusal test above is about
  // staleness and not about the guard refusing everything.
  const region = await panel(page);
  await region.getByText("a.ts").click();
  const diffView = page.locator("section[aria-label='Git diff editor']");
  await expect(diffView.getByText("TWO", { exact: true })).toBeVisible();

  await diffView.getByRole("button", { name: "Stage Hunk" }).first().click();

  await expect.poll(async () => (await applyCalls(page)).length).toBe(1);
  await expect(region.getByText(/out of date/i)).toHaveCount(0);
});
