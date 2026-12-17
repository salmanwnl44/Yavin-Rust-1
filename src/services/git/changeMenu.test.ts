import assert from "node:assert/strict";
import test from "node:test";
import { buildChangeMenu, gitignoreLine, withIgnored } from "./changeMenu.ts";
import type { ChangeMenuActions } from "./changeMenu.ts";
import type { GitEntry } from "./parsers/status.ts";

const entry = (index: string, worktree: string, extra: Partial<GitEntry> = {}): GitEntry => ({
  path: "/r/src/a.ts",
  index,
  worktree,
  untracked: false,
  conflict: false,
  ...extra,
});
const calls: string[] = [];
const actions: ChangeMenuActions = {
  openChanges: (staged) => void calls.push(`open:${staged}`),
  openFile: () => void calls.push("file"),
  stage: () => void calls.push("stage"),
  unstage: () => void calls.push("unstage"),
  discard: () => void calls.push("discard"),
  deleteUntracked: () => void calls.push("deleteUntracked"),
  acceptSide: (side) => void calls.push(side),
  ignore: () => void calls.push("ignore"),
  reveal: () => void calls.push("reveal"),
  copyPath: () => void calls.push("copy"),
  copyRelativePath: () => void calls.push("copyRelative"),
};
const labels = (items: ReturnType<typeof buildChangeMenu>) =>
  items.filter((item) => !item.divider).map((item) => item.label);

test("each group's rows offer what applies there", () => {
  const partly = entry("M", "M");
  assert.deepEqual(labels(buildChangeMenu(partly, "staged", actions, false)), [
    "Open Staged Changes",
    "Open File",
    "Unstage",
    "Reveal in File Explorer",
    "Copy Path",
    "Copy Relative Path",
  ]);
  assert.deepEqual(labels(buildChangeMenu(partly, "unstaged", actions, false)), [
    "Open Changes",
    "Open File",
    "Stage",
    "Discard Changes",
    "Reveal in File Explorer",
    "Copy Path",
    "Copy Relative Path",
  ]);
  // The single list: a partly staged file offers both diffs and both directions.
  const flat = labels(buildChangeMenu(partly, "all", actions, false));
  assert.ok(flat.includes("Open Staged Changes") && flat.includes("Stage"));
  assert.ok(flat.includes("Unstage"));
});

test("Discard is live for a file deleted or retyped in the working tree", () => {
  for (const worktree of ["D", "T"]) {
    const item = buildChangeMenu(entry(" ", worktree), "unstaged", actions, false).find(
      (one) => one.label === "Discard Changes",
    )!;
    assert.equal(item.disabled, false, `${worktree}: a state Discard restores`);
    assert.equal(item.reason, undefined);
  }
  // A staged-only change offers no Discard at all: it is not in the Unstaged group, and the
  // single list leaves the item out rather than disabling it.
  const stagedOnly = buildChangeMenu(entry("A", " "), "all", actions, false);
  assert.ok(!labels(stagedOnly).includes("Discard Changes"));
});

test("a conflict offers its sides; an untracked file offers .gitignore, not Discard", () => {
  const conflict = labels(
    buildChangeMenu(entry("U", "U", { conflict: true }), "conflicts", actions, false),
  );
  assert.ok(conflict.includes("Accept Current (Ours)") && conflict.includes("Stage as Resolved"));
  assert.ok(!conflict.includes("Discard Changes"));

  const untracked = buildChangeMenu(
    entry("?", "?", { untracked: true }),
    "unstaged",
    actions,
    false,
  );
  const discard = untracked.find((item) => item.label === "Discard Changes")!;
  assert.equal(discard.disabled, true);
  assert.match(discard.reason!, /untracked/);
  assert.ok(labels(untracked).includes("Add to .gitignore"));

  // Without a way to open or reveal files, those items are simply not there.
  const bare = buildChangeMenu(
    entry(" ", "M"),
    "unstaged",
    { ...actions, openFile: undefined, reveal: undefined },
    false,
  );
  assert.ok(
    !labels(bare).includes("Open File") && !labels(bare).includes("Reveal in File Explorer"),
  );
});

test("while Git is busy the actions that change something are off", () => {
  const items = buildChangeMenu(entry(" ", "M"), "unstaged", actions, true);
  assert.equal(items.find((item) => item.label === "Stage")!.disabled, true);
  assert.notEqual(items.find((item) => item.label === "Open Changes")!.disabled, true);
});

test(".gitignore gains the file once, anchored, keeping the file's line endings", () => {
  assert.equal(gitignoreLine("src\\build\\out.log"), "/src/build/out.log");
  assert.equal(withIgnored("", "/a.log"), "/a.log\n");
  assert.equal(withIgnored("node_modules", "/a.log"), "node_modules\n/a.log\n");
  assert.equal(withIgnored("dist\r\n", "/a.log"), "dist\r\n/a.log\r\n");
  assert.equal(withIgnored("/a.log\n", "/a.log"), "/a.log\n", "already there: unchanged");
});

test("GIT-11.2 an untracked file can be deleted, and a wholly untracked folder cannot", () => {
  const file = buildChangeMenu(entry("?", "?", { untracked: true }), "unstaged", actions, false);
  const item = file.find((entry) => entry.label === "Delete Untracked File\u2026")!;
  assert.ok(item, "an untracked file offers the delete");
  assert.equal(item.danger, true, "it is a destructive action and reads as one");
  assert.notEqual(item.disabled, true);

  // It sits after Discard -- which for an untracked file is disabled and says why -- so the
  // reader meets the reason before the thing that acts on it.
  const order = labels(file);
  assert.ok(
    order.indexOf("Discard Changes") < order.indexOf("Delete Untracked File\u2026"),
    "the delete comes after the Discard it explains",
  );

  // A `dir/` entry -- what `-unormal` produces for a wholly untracked folder -- must not be
  // offered: that would mean deleting a tree from something that reads as being about one file.
  // `Repository.status()` passes `-uall`, so no such entry reaches the panel today; this pins
  // the guard that keeps a later change to `-unormal` from widening the delete silently.
  const folder = buildChangeMenu(
    entry("?", "?", { untracked: true, path: "build/" }),
    "unstaged",
    actions,
    false,
  );
  assert.ok(
    !labels(folder).includes("Delete Untracked File\u2026"),
    "a folder Git reports as a whole is not offered",
  );
  assert.ok(labels(folder).includes("Add to .gitignore"), "but it can still be ignored");
});

test("GIT-11.2 only an untracked file gets the delete, and never while Git is busy", () => {
  for (const [x, y] of [
    [" ", "M"],
    ["M", " "],
    ["A", " "],
    ["D", " "],
  ] as const) {
    assert.ok(
      !labels(buildChangeMenu(entry(x, y), "unstaged", actions, false)).includes(
        "Delete Untracked File\u2026",
      ),
      `${x}${y} is tracked: Discard is what applies to it, not a delete`,
    );
  }

  // A conflicted file takes the conflict menu, which has no delete at all.
  assert.ok(
    !labels(
      buildChangeMenu(
        entry("U", "U", { untracked: true, conflict: true }),
        "unstaged",
        actions,
        false,
      ),
    ).includes("Delete Untracked File\u2026"),
  );

  // Staged group: an untracked file cannot be in it, but `all` can show either side, and a
  // delete belongs to the unstaged half.
  assert.ok(
    !labels(
      buildChangeMenu(entry("?", "?", { untracked: true }), "staged", actions, false),
    ).includes("Delete Untracked File\u2026"),
  );

  const busy = buildChangeMenu(entry("?", "?", { untracked: true }), "unstaged", actions, true);
  assert.equal(
    busy.find((item) => item.label === "Delete Untracked File\u2026")!.disabled,
    true,
    "a delete while another Git operation runs is off, like Stage and Discard",
  );
});

test("GIT-11.2 the delete calls its own action, not discard", () => {
  calls.length = 0;
  const items = buildChangeMenu(entry("?", "?", { untracked: true }), "unstaged", actions, false);
  items.find((item) => item.label === "Delete Untracked File\u2026")!.onClick!();
  assert.deepEqual(calls, ["deleteUntracked"], "never the discard action");
});
