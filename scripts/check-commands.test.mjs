// Each rule in `check-commands.mjs` with a case that passes and a case that fails, so the check
// cannot quietly stop checking -- and the repository itself, so a command that drifts out of
// `interface Commands` fails `npm test` rather than waiting for the next audit.

import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  check,
  listedCommands,
  typedCommands,
  invokedCommands,
  parityFaults,
  uncalled,
  uncalledReport,
  NATIVE_ONLY,
} from "./check-commands.mjs";

test("the two sides of the command surface agree", () => {
  assert.deepEqual(check().faults, []);
});

test("the native list is read from commands.rs, names only", () => {
  const rust = `// A comment mentioning "not_a_command".
pub const COMMANDS: &[&str] = &[
    "open_workspace",
    // A commented-out one is not a command.
    "read_file_content",
];

pub const SOMETHING_ELSE: &[&str] = &["nor_this"];
`;
  assert.deepEqual(listedCommands(rust), ["open_workspace", "read_file_content"]);
});

test("a commands.rs this cannot read is said so, not read as an empty list", () => {
  // An empty list would make every typed command a fault and every native one vanish: loud in
  // the wrong direction, and the message would be about the commands rather than the parsing.
  assert.throws(() => listedCommands("pub const COMMANDS: &[&str] = &[];\n"), /no longer holds/);
});

test("the window's type gives its own keys and not the ones nested inside them", () => {
  const ts = `interface Commands {
  get_default_workspace: { args: undefined; result: string | null };
  /** A doc comment, and a nested shape whose names are not commands. */
  lsp_send: {
    args: { session: number; message: string };
    result: void;
  };
  terminal_open: { args: { profile: string }; result: { id: string } };
}

export interface NotCommands {
  nope: string;
}
`;
  assert.deepEqual(typedCommands(ts), ["get_default_workspace", "lsp_send", "terminal_open"]);
});

test("a command on one side and not the other is a fault, each way round", () => {
  assert.deepEqual(parityFaults(["a_command", "only_native"], ["a_command", "only_typed"], []), [
    "only_native is in src-tauri/src/commands.rs and not in `interface Commands` " +
      "(src/services/native.ts): the window cannot invoke it. Wire it up, remove it, or name " +
      "it in NATIVE_ONLY in scripts/check-commands.mjs with the reason.",
    "only_typed is in `interface Commands` (src/services/native.ts) and not in " +
      "src-tauri/src/commands.rs: invoking it would fail at runtime.",
  ]);
  // Both sides holding the same names is the whole requirement.
  assert.deepEqual(parityFaults(["a", "b"], ["b", "a"], []), []);
});

test("a native-only command passes when it is named, and only then", () => {
  assert.deepEqual(parityFaults(["window_focused"], [], ["window_focused"]), []);
  assert.equal(parityFaults(["window_focused"], [], []).length, 1);
});

test("an allow-list entry for a command that is gone is a fault of its own", () => {
  // Otherwise the entry sits there and covers the next command to take the name -- the same
  // trap `check-skips.mjs` closes for a skip that no longer happens.
  assert.deepEqual(parityFaults([], [], ["was_a_command"]), [
    "was_a_command is in NATIVE_ONLY in scripts/check-commands.mjs and no longer a command: " +
      "remove the entry, or it will cover the next command that takes the name.",
  ]);
});

test("a command is invoked through the typed helper or through a raw invoke", () => {
  const sources = [
    ["src/App.tsx", `const text = await native("read_file_content", { path });`],
    [
      "src/services/windowFocus.ts",
      `(await import("@tauri-apps/api/core")).invoke<boolean>("window_focused")`,
    ],
    ["src/services/other.ts", `invoke("plain_invoke");\n// native("in_a_comment") counts too`],
  ];
  assert.deepEqual([...invokedCommands(sources)].sort(), [
    "in_a_comment",
    "plain_invoke",
    "read_file_content",
    "window_focused",
  ]);
});

test("a typed command nothing invokes is reported, and a family with a reason is one line", () => {
  const typed = ["read_file_content", "run_test", "localgit_open", "localgit_commit"];
  const quiet = uncalled(typed, new Set(["read_file_content"]));
  assert.deepEqual(quiet, ["run_test", "localgit_open", "localgit_commit"]);
  assert.deepEqual(uncalledReport(quiet, [{ prefix: "localgit_", why: "not wired yet (#135)" }]), [
    "2 localgit_* commands are typed and invoked nowhere: not wired yet (#135).",
    "typed in src/services/native.ts and invoked nowhere in src/: run_test -- each either a " +
      "command waiting to be wired up, or one nothing needs any more.",
  ]);
  // Nothing uncalled says nothing at all.
  assert.deepEqual(uncalledReport([]), []);
});

test("every allow-list entry has a reason written above it", () => {
  // The list is read by whoever is deciding whether an entry is still true, and an entry with
  // no reason beside it is one nobody can judge. So the reason is checked, not asked for: this
  // reads the script's own source and requires a comment line above each name.
  const source = readFileSync(new URL("./check-commands.mjs", import.meta.url), "utf8");
  const block = /export const NATIVE_ONLY = \[([\s\S]*?)\n\];/.exec(source);
  assert.ok(block, "the allow-list is still a literal this can read");
  const lines = block[1].split(/\r?\n/);
  for (const name of NATIVE_ONLY) {
    const at = lines.findIndex((line) => line.trim().startsWith(`"${name}"`));
    assert.notEqual(at, -1, `${name} is written in the list literal`);
    assert.match(
      lines[at - 1]?.trim() ?? "",
      /^(\/\/|\*)/,
      `${name} has a reason on the line above it`,
    );
  }
});

test("WS-7.1 the partial-copy hint is the same sentence on both sides of the boundary", () => {
  // `copy_path` reports an entry it could not take by putting this sentence in the error, and
  // the window offers "copy what can be read" only on seeing it -- because every other refusal
  // is decided before anything is created and would fail identically on a retry.
  //
  // Two constants in two languages with no build-time link between them. Each side has a test
  // pinning its own literal; this is the one that compares them, which is the only check that
  // can actually catch a rename of one without the other.
  const rust = readFileSync(
    new URL("../src-tauri/crates/ide-workspace/src/file_tree.rs", import.meta.url),
    "utf8",
  );
  const ts = readFileSync(new URL("../src/services/native.ts", import.meta.url), "utf8");

  const inRust = /pub const PARTIAL_COPY_HINT: &str = "([^"]*)";/.exec(rust);
  const inTs = /export const PARTIAL_COPY_HINT = "([^"]*)";/.exec(ts);
  assert.ok(inRust, "file_tree.rs still declares PARTIAL_COPY_HINT as a literal this can read");
  assert.ok(inTs, "native.ts still declares PARTIAL_COPY_HINT as a literal this can read");
  assert.equal(
    inTs[1],
    inRust[1],
    "the window checks for the exact sentence the native side sends; these have drifted apart",
  );
  assert.ok(inRust[1].length > 0, "and it is not empty, which would match every error");

  // The window really does gate on it, rather than offering the retry for any failure.
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  assert.match(
    app,
    /if \(!report\.includes\(PARTIAL_COPY_HINT\)\) throw new Error\(report\);/,
    "App.tsx offers the forgiving copy only on the hint",
  );
});
