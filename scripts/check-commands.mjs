// The window's side of the command surface, checked against the native side.
//
// `commands.rs` already cross-checks three things against each other: its own `COMMANDS` list,
// the names `lib.rs` registers with Tauri, and the permissions `capabilities/default.json`
// grants. Nothing checked any of them against `interface Commands` in `src/services/native.ts`,
// which is the type the window invokes through -- and that gap is what let eight commands sit
// registered, permitted and called by nobody until an audit found them (#29).
//
// Two rules, and the difference between them is deliberate:
//
//   * **Parity is an error.** A name on one side and not the other is a mistake in every case.
//     A native command the window cannot reach is dead weight with a permission; a name in the
//     window's type with nothing behind it is a call that fails at runtime.
//   * **Uncalled is a warning.** A command typed but never invoked may be a command added in
//     one change and wired up in the next, which is normal and should not fail a build. It is
//     still worth saying, so the next unused command is noticed when it arrives rather than in
//     the audit after.

import { readFileSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { join } from "node:path";

const ROOT = join(import.meta.dirname, "..");

/**
 * Commands the native side has on purpose without the window invoking them through
 * `interface Commands`.
 *
 * Each entry says why. This is not a place to put a command whose caller is missing: it is for
 * the few whose caller is somewhere this check cannot see.
 */
export const NATIVE_ONLY = [
  // Invoked by `windowFocus.ts`, through a raw `invoke` behind a dynamic import rather than
  // through `native()`. That module has to load where Tauri does not exist -- tests, workers,
  // a browser -- and `native.ts` imports `@tauri-apps/api/core` at its top, so reaching the
  // typed helper would pull Tauri into its static graph. The eight commands #29 found are not
  // here: they were removed instead.
  "window_focused",
];

/**
 * Families of commands typed and not yet invoked, with where that is tracked.
 *
 * Only to keep the report readable: a family with a known reason is one line instead of sixty,
 * and what is left is the handful worth looking at. Nothing here is excused -- the count is
 * still printed, and a family that gets wired up simply stops being reported.
 */
export const UNWIRED_FAMILIES = [
  {
    prefix: "localgit_",
    why: "Local History is hidden and nothing wires it yet (#135, LH-0 and LH-12)",
  },
];

/** The names in `COMMANDS`, in the order the list gives them. */
export function listedCommands(rust) {
  const list = /pub const COMMANDS: &\[&str\] = &\[([\s\S]*?)\n\];/.exec(rust);
  if (!list) throw new Error("commands.rs no longer holds a COMMANDS list this can read");
  return [...list[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1]);
}

/**
 * The keys of `interface Commands`, which are the commands the window may invoke.
 *
 * Only keys at the interface's own level: a nested `args`/`result` shape holds names of its own
 * (`session`, `path`, `message`) and none of them is a command. Depth is counted in braces,
 * which is enough for a TypeScript interface of this shape and says so if it ever is not.
 */
export function typedCommands(ts) {
  const start = ts.indexOf("interface Commands {");
  if (start < 0) throw new Error("native.ts no longer holds an `interface Commands`");
  const names = [];
  let depth = 0;
  for (const raw of ts.slice(start).split(/\r?\n/)) {
    const line = raw.trim();
    if (depth === 1) {
      const name = /^([a-z][a-z0-9_]*)\??\s*:/.exec(line);
      if (name) names.push(name[1]);
    }
    depth += (line.match(/\{/g) ?? []).length - (line.match(/\}/g) ?? []).length;
    if (depth === 0 && names.length) break;
  }
  return names;
}

/**
 * Every command name the window invokes, outside tests: through `native("name", …)`, and
 * through a raw `invoke("name")` for the few modules that cannot reach the typed helper.
 */
export function invokedCommands(sources) {
  const names = new Set();
  for (const [, text] of sources) {
    for (const m of text.matchAll(/\bnative\(\s*"([a-z0-9_]+)"/g)) names.add(m[1]);
    for (const m of text.matchAll(/\binvoke(?:<[^>]*>)?\(\s*"([a-z0-9_]+)"/g)) names.add(m[1]);
  }
  return names;
}

/** Names on one side and not the other: a mistake either way round. */
export function parityFaults(listed, typed, nativeOnly = NATIVE_ONLY) {
  const faults = [];
  const allowed = new Set(nativeOnly);
  const window = new Set(typed);
  for (const name of listed)
    if (!window.has(name) && !allowed.has(name))
      faults.push(
        `${name} is in src-tauri/src/commands.rs and not in \`interface Commands\` ` +
          `(src/services/native.ts): the window cannot invoke it. Wire it up, remove it, or ` +
          `name it in NATIVE_ONLY in scripts/check-commands.mjs with the reason.`,
      );
  const native = new Set(listed);
  for (const name of typed)
    if (!native.has(name))
      faults.push(
        `${name} is in \`interface Commands\` (src/services/native.ts) and not in ` +
          `src-tauri/src/commands.rs: invoking it would fail at runtime.`,
      );
  // An allow-list entry whose command is gone would quietly cover the next command of that name.
  for (const name of allowed)
    if (!native.has(name))
      faults.push(
        `${name} is in NATIVE_ONLY in scripts/check-commands.mjs and no longer a command: ` +
          `remove the entry, or it will cover the next command that takes the name.`,
      );
  return faults;
}

/** Commands the window can invoke and never does. Worth saying; not worth failing. */
export function uncalled(typed, invoked) {
  return typed.filter((name) => !invoked.has(name));
}

/**
 * The uncalled commands as lines to print: one per family with a tracked reason, then the rest
 * by name, which are the ones worth a look.
 */
export function uncalledReport(names, families = UNWIRED_FAMILIES) {
  const lines = [];
  let rest = [...names];
  for (const { prefix, why } of families) {
    const family = rest.filter((name) => name.startsWith(prefix));
    if (!family.length) continue;
    rest = rest.filter((name) => !name.startsWith(prefix));
    lines.push(`${family.length} ${prefix}* commands are typed and invoked nowhere: ${why}.`);
  }
  if (rest.length)
    lines.push(
      `typed in src/services/native.ts and invoked nowhere in src/: ${rest.join(", ")} -- ` +
        `each either a command waiting to be wired up, or one nothing needs any more.`,
    );
  return lines;
}

/** The window's sources, tests aside: a test may name a command without the product using it. */
export function windowSources() {
  return execFileSync("git", ["ls-files", "src"], { cwd: ROOT, encoding: "utf8" })
    .split(/\r?\n/)
    .filter((name) => /\.(ts|tsx)$/.test(name) && !/\.test\.tsx?$|\/testing\//.test(name))
    .map((name) => [name, readFileSync(join(ROOT, name), "utf8")]);
}

export function check() {
  const rust = readFileSync(join(ROOT, "src-tauri", "src", "commands.rs"), "utf8");
  const ts = readFileSync(join(ROOT, "src", "services", "native.ts"), "utf8");
  const listed = listedCommands(rust);
  const typed = typedCommands(ts);
  const quiet = uncalled(typed, invokedCommands(windowSources()));
  return {
    faults: parityFaults(listed, typed),
    uncalled: quiet,
    warnings: uncalledReport(quiet),
  };
}

if (process.argv[1] && import.meta.url.endsWith(process.argv[1].replaceAll("\\", "/"))) {
  const { faults, uncalled: quiet, warnings } = check();
  for (const warning of warnings) console.warn(`uncalled: ${warning}`);
  if (faults.length) {
    console.error(
      `The window's command type and the native command list disagree:\n  ${faults.join("\n  ")}`,
    );
    process.exit(1);
  }
  console.log(
    `The command surface agrees on both sides` +
      (quiet.length
        ? `, with ${quiet.length} of ${quiet.length === 1 ? "it" : "them"} invoked nowhere.`
        : `, and all of it is invoked.`),
  );
}
