#!/usr/bin/env node
/**
 * Generates `docs/menus.md` from the command registry, so the menu reference cannot drift from
 * the menus.
 *
 * `MENUS.md` went stale by being written by hand: it described a single terminal, omitted the Run
 * menu, Go to Definition, Back/Forward, Settings, Keyboard Shortcuts and Manage Workspace Trust,
 * and was still being read as current (REL-4, #120). #230 reframed that file as the historical
 * plan it is. This writes a new file instead, and `--check` makes `npm test` fail when a command
 * is added without regenerating it.
 *
 * **Where the registry actually is.** #334's plan says to read `src/services/commands.ts`. That
 * file holds `menuNames`, the shortcut parser and the shortcut labels -- but not one command: all
 * of them are object literals built inside `src/App.tsx`, because each one closes over the window's
 * own state and handlers. So the menu order comes from `commands.ts` and the commands come from
 * `App.tsx`.
 *
 * **Why a reader and not an import.** `src/App.tsx` is a React component: importing it would pull
 * in Monaco, the services and the whole window. The literal fields this needs -- `id`, `menu`,
 * `label`, `shortcut` -- are plain strings on their own lines, so they are read as source. The
 * reader is deliberately strict: anything it cannot make sense of is an error that stops the
 * build, never a command silently left out of the document.
 */

import { readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const REGISTRY = join(root, "src", "App.tsx");
const MENU_NAMES = join(root, "src", "services", "commands.ts");
const DOCUMENT = join(root, "docs", "menus.md");

/** The menu bar's menus, in the order it shows them. */
export function readMenuNames(source) {
  const line = /export const menuNames = \[([^\]]*)\]/.exec(source);
  if (!line) throw new Error("`export const menuNames = [...]` was not found in commands.ts");
  const names = [...line[1].matchAll(/"([^"]+)"/g)].map((match) => match[1]);
  if (names.length === 0) throw new Error("menuNames is empty");
  return names;
}

/**
 * The flag a command is registered behind, or null when it is always there.
 *
 * A command inside `...(flag ? [...] : [])` exists only when that flag is on, and a document that
 * lists it unqualified overstates the product -- which is the fault this file exists to prevent.
 * The AI panel command is the one today, behind an off-by-default flag (#16), so the menu bar does
 * not show it and neither should the reference.
 *
 * Each conditional spread's real extent is found by counting parentheses from its own `(`, rather
 * than by guessing at line shapes: a command is behind the flag when its literal starts inside
 * that extent.
 */
export function guardOf(source, at) {
  for (const found of source.matchAll(/\n\s*\.\.\.\(\s*([A-Za-z$_][\w$.]*)\s*\?/g)) {
    const from = source.indexOf("(", found.index);
    let depth = 0;
    let to = from;
    for (; to < source.length; to++) {
      if (source[to] === "(") depth++;
      else if (source[to] === ")" && --depth === 0) break;
    }
    if (at > from && at < to) return found[1];
  }
  return null;
}

/**
 * Every command the window registers, in registry order.
 *
 * Reads each object literal that has a `menu:` field, taking the string fields beside it. A
 * literal with a `menu` but no `id` or no `label` is an error rather than a skipped row: it means
 * either the registry grew a shape this reader does not understand, or a real command would have
 * gone undocumented, and both deserve a failure.
 */
export function readCommands(source) {
  const commands = [];
  const field = (text, name) => {
    // Only a plain string literal counts, optionally with a type assertion after it (`as const`
    // appears on one command today). A computed label must be a loud failure rather than a guess
    // at what the menu shows.
    const match = new RegExp(
      `(?:^|\\n)\\s*${name}:\\s*"((?:[^"\\\\]|\\\\.)*)"(?:\\s+as\\s+[A-Za-z$_][\\w$.]*)?\\s*,`,
    ).exec(text);
    return match ? match[1] : null;
  };

  for (const found of source.matchAll(/\n(\s*)menu:\s*"([^"]+)"(?:\s+as\s+[A-Za-z$_][\w$.]*)?,/g)) {
    const [, indent, menu] = found;
    // The literal around this field: back to the `{` that opens it, forward to its match.
    const open = source.lastIndexOf("{", found.index);
    if (open < 0) throw new Error(`a \`menu: "${menu}"\` field with no object around it`);
    let depth = 0;
    let close = open;
    for (; close < source.length; close++) {
      if (source[close] === "{") depth++;
      else if (source[close] === "}" && --depth === 0) break;
    }
    const body = source.slice(open, close + 1);
    const id = field(body, "id");
    const label = field(body, "label");
    const at = source.slice(0, found.index).split("\n").length + 1;
    if (!id) throw new Error(`the command in the \`${menu}\` menu at App.tsx:${at} has no id`);
    if (!label) throw new Error(`\`${id}\` (App.tsx:${at}) has no label a menu could show`);
    const flag = guardOf(source, open);
    commands.push({
      id,
      menu,
      label,
      flag,
      shortcut: field(body, "shortcut"),
      // A command the palette does not list is still in its menu; one behind a preview flag is
      // marked, because the document would otherwise promise something a build may not show.
      preview: /\n\s*preview:\s*true\s*,/.test(body) || /PREVIEW/.test(body),
      indent: indent.length,
    });
  }
  if (commands.length === 0) throw new Error("no commands were found in App.tsx");

  // Two sites build commands from literal data instead of writing each one out, and a reader of
  // object literals alone would leave sixteen real commands out of the document.
  //
  // The first is Monaco's own line commands, spread from a tuple list whose menu is decided by
  // the id's prefix. That rule is duplicated here, which is the one piece of knowledge this script
  // holds twice -- flagged rather than hidden, because the honest fix is for the registry to carry
  // its labels as data a Node script can import (see the PR; it belongs with ED-7's decomposition
  // of App.tsx, not here).
  const lineCommands =
    /\n\s*\[\s*(\[\s*"selection\.copyLineUp"[\s\S]*?)\]\s*as const\s*\n\s*\)\.map\(\(\[id, label, shortcut, action\]\)/.exec(
      source,
    );
  if (lineCommands) {
    for (const tuple of lineCommands[1].matchAll(/\[\s*"([^"]+)",\s*"([^"]+)",\s*"([^"]+)",/g)) {
      const [, id, label, shortcut] = tuple;
      commands.push({
        id,
        // `menu: id.startsWith("edit.") ? "Edit" : "Selection"` at the call site.
        menu: id.startsWith("edit.") ? "Edit" : "Selection",
        label,
        shortcut,
        preview: false,
      });
    }
  }

  // The second is the language-server actions, each an `action(id, menu, label, actionId,
  // available, shortcut?)` call with literal id, menu and label.
  for (const call of source.matchAll(
    /\n\s*action\(\s*"([^"]+)",\s*"([^"]+)",\s*"([^"]+)",\s*"[^"]*",\s*[^,]*,?\s*(?:"([^"]*)")?\s*,?\s*\)/g,
  )) {
    const [, id, menu, label, shortcut] = call;
    commands.push({ id, menu, label, shortcut: shortcut ?? null, preview: false });
  }

  // The reader's own blind-spot check, and it has already earned its keep: the first version of
  // this script matched `menu: "View",` but not `menu: "View" as const,`, and so left one command
  // out of the document without saying a word. Counting every `menu:` field in the file against
  // the ones that parsed means a shape this reader does not understand stops the build instead.
  const written = [...source.matchAll(/(?:^|\n)\s*menu:\s*"/g)].length;
  const generated = commands.length - written;
  const calls = [...source.matchAll(/\n\s*action\(\s*"/g)].length;
  const tuples = lineCommands
    ? [...lineCommands[1].matchAll(/\[\s*"[^"]+",\s*"[^"]+",/g)].length
    : 0;
  if (generated !== calls + tuples) {
    throw new Error(
      `${calls + tuples} commands are built from literal data but ${generated} could be read. A ` +
        `command's fields are written in a form this reader does not understand; teach it the new ` +
        `shape rather than letting the command go undocumented.`,
    );
  }
  const fields = [...source.matchAll(/(?:^|\n)\s*menu:\s*/g)].length;
  // Every `menu:` field is either one this reader parsed or one of the two factories' own.
  if (fields > written + 2) {
    throw new Error(
      `${fields} \`menu:\` fields but only ${written} written-out commands and two factories. One ` +
        `is in a shape this reader does not understand; teach it rather than losing the command.`,
    );
  }
  return commands;
}

/** `Mod` is the platform's own modifier; the document is written for Windows. */
export function shortcutText(shortcut) {
  return shortcut ? shortcut.replace(/\bMod\b/g, "Ctrl") : "";
}

export function render(menuNames, commands) {
  const escape = (text) => text.replace(/\|/g, "\\|");
  const row = (command) => {
    const label =
      escape(command.label) +
      (command.preview ? " (preview)" : "") +
      (command.flag ? ` (only when \`${command.flag}\` is on)` : "");
    const shortcut = shortcutText(command.shortcut);
    return `| ${label} | ${shortcut ? `\`${shortcut}\`` : "—"} | \`${command.id}\` |`;
  };
  const lines = [
    "<!-- Generated by scripts/build-menus.mjs. Do not edit by hand: run `node scripts/build-menus.mjs`. -->",
    "",
    "# Menus",
    "",
    "Every command the menu bar shows, read from the registry in `src/App.tsx`. The command palette",
    "offers the same commands (bar the few it is told to leave out), and an extension may contribute",
    "more at runtime, which a generated document cannot know about.",
    "",
    "A command marked *only when … is on* is registered behind a flag, so a default build does not",
    "show it at all -- it is absent from the menus, the palette and the shortcuts rather than",
    "present and inert.",
    "",
    "Shortcuts are written for Windows: `Ctrl` here is `⌘` on macOS.",
    "",
  ];
  for (const menu of menuNames) {
    const mine = commands.filter((command) => command.menu === menu);
    lines.push(`## ${menu}`, "");
    if (mine.length === 0) {
      lines.push("Nothing in this menu yet.", "");
      continue;
    }
    lines.push("| Command | Shortcut | Id |", "| --- | --- | --- |");
    for (const command of mine) lines.push(row(command));
    lines.push("");
  }

  // Commands registered to a menu the menu bar does not show. Documented rather than hidden or
  // treated as an error: this is the state of the product, which is what this file is for, and
  // leaving them out would make the document wrong in the same way the one it replaces was.
  const homeless = commands.filter((command) => !menuNames.includes(command.menu));
  if (homeless.length > 0) {
    const names = [...new Set(homeless.map((command) => command.menu))];
    lines.push(
      "## Not in the menu bar",
      "",
      `These commands name a menu that \`menuNames\` does not list (${names.map((name) => `\`${name}\``).join(", ")}),`,
      "so the menu bar cannot show them. They still run from the command palette and from their",
      "shortcuts. Tracked as #304, which adds the menu.",
      "",
      "| Command | Shortcut | Id | Names menu |",
      "| --- | --- | --- | --- |",
    );
    for (const command of homeless) lines.push(`${row(command)} \`${command.menu}\` |`);
    lines.push("");
  }

  lines.push(
    `_${commands.length} commands across ${menuNames.length} menus._`,
    "",
    "For the original menu plan and its verification notes, see [MENUS.md](../MENUS.md), which is",
    "kept as history.",
    "",
  );
  return lines.join("\n");
}

export function generate() {
  return render(
    readMenuNames(readFileSync(MENU_NAMES, "utf8")),
    readCommands(readFileSync(REGISTRY, "utf8")),
  );
}

function main() {
  const wanted = generate();
  if (!process.argv.includes("--check")) {
    writeFileSync(DOCUMENT, wanted);
    process.stdout.write(`docs/menus.md written\n`);
    return;
  }
  let current = "";
  try {
    current = readFileSync(DOCUMENT, "utf8");
  } catch {
    process.stderr.write("docs/menus.md is missing. Run `node scripts/build-menus.mjs`.\n");
    process.exit(1);
  }
  if (current === wanted) {
    process.stdout.write("docs/menus.md is up to date\n");
    return;
  }
  const was = current.split("\n");
  const is = wanted.split("\n");
  process.stderr.write(
    "docs/menus.md is out of date. Run `node scripts/build-menus.mjs` and commit it.\n\n",
  );
  for (let at = 0; at < Math.max(was.length, is.length); at++) {
    if (was[at] !== is[at]) {
      if (was[at] !== undefined) process.stderr.write(`- ${was[at]}\n`);
      if (is[at] !== undefined) process.stderr.write(`+ ${is[at]}\n`);
    }
  }
  process.exit(1);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) main();
