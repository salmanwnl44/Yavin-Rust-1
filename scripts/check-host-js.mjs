// Type-checks the extension host's JavaScript (HOST-11).
//
//   node scripts/check-host-js.mjs
//
// The host's scripts are not modules: `runtime.rs` and `worker.rs` splice them into one script
// each (web.js, intl.js and vscode.js into bootstrap.js; part of bootstrap.js, web.js and intl.js
// into worker.js). Checked one file at a time, every name another file defines looks undefined.
// So this assembles the two scripts the way the host does, checks those with TypeScript's
// `checkJs`, and reports each problem at the file and line it came from.
//
// What is checked is what cannot be right in any reading: names that are not defined anywhere,
// redeclarations, calls of what is not callable, and syntax. Property and argument types are not
// (the code has no type annotations yet); see ALLOWED below.
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import ts from "typescript";

const dir = fileURLToPath(new URL("../src-tauri/crates/ide-plugin-host/src/", import.meta.url));

/** A script built from pieces, remembering where each of its lines came from. */
export function assembler() {
  const lines = [];
  const origin = [];
  const add = (file, text, firstLine = 1) => {
    text.split("\n").forEach((line, index) => {
      lines.push(line);
      origin.push({ file, line: firstLine + index });
    });
  };
  return { add, text: () => lines.join("\n"), origin: (line) => origin[line] };
}

/** `text` with `mark` (which must be a whole line of it, once) replaced by `pieces`. */
export function splice(out, file, text, marks) {
  const lines = text.split("\n");
  const seen = new Set();
  lines.forEach((line, index) => {
    const pieces = marks[line.trim()];
    if (!pieces) return out.add(file, line, index + 1);
    seen.add(line.trim());
    for (const [pieceFile, pieceText, firstLine] of pieces)
      out.add(pieceFile, pieceText, firstLine);
  });
  for (const mark of Object.keys(marks))
    if (!seen.has(mark)) throw new Error(`${file} has no line that is only ${mark}`);
}

/** The part of bootstrap.js a worker has too (`worker.rs`, `platform`), and its first line. */
export function platform(bootstrap) {
  const start = "// <yavin-platform>\n";
  const from = bootstrap.indexOf(start);
  const to = bootstrap.indexOf("// </yavin-platform>");
  if (from < 0 || to < from) throw new Error("bootstrap.js has no <yavin-platform> section");
  const begin = from + start.length;
  return [bootstrap.slice(begin, to), bootstrap.slice(0, begin).split("\n").length];
}

export function assemble(read) {
  const [bootstrap, vscode, web, intl, worker] = [
    "bootstrap.js",
    "vscode.js",
    "web.js",
    "intl.js",
    "worker.js",
  ].map((name) => read(name).replace(/\r\n/g, "\n"));
  const host = assembler();
  splice(host, "bootstrap.js", bootstrap, {
    "/*__YAVIN_VSCODE__*/": [
      ["web.js", web, 1],
      ["intl.js", intl, 1],
      ["vscode.js", vscode, 1],
    ],
  });
  const inWorker = assembler();
  const [platformText, platformLine] = platform(bootstrap);
  splice(inWorker, "worker.js", worker, {
    "/*__YAVIN_PLATFORM__*/": [["bootstrap.js", platformText, platformLine]],
    "/*__YAVIN_WEB__*/": [
      ["web.js", web, 1],
      ["intl.js", intl, 1],
    ],
  });
  return { "host.js": host, "worker-host.js": inWorker };
}

// What a script may name without defining it in scope: the values the host substitutes, and the
// globals that exist at run time -- put on `globalThis` by bootstrap.js (timers, microtasks,
// base64) and web.js (URL), or left to the engine and only used behind a `typeof` check
// (DOMException, performance). A new entry here needs the same justification.
const GLOBALS = `
declare const __YAVIN_INIT__: any;
declare const __YAVIN_WORKER_INIT__: any;
declare var setTimeout: any, clearTimeout: any, setInterval: any, clearInterval: any;
declare var queueMicrotask: any, btoa: any, atob: any, URL: any;
declare var DOMException: any, performance: any;
`;

/**
 * Diagnostics that are reported: a name nothing defines (2304, 2552, 18004), a redeclared
 * variable (2451), an assignment to a constant (2588), and anything syntactic. The rest need type
 * annotations the code does not have yet.
 */
const REPORTED = new Set([2304, 2552, 18004, 2451, 2588]);

export function check(scripts) {
  const files = { "globals.d.ts": GLOBALS };
  for (const [name, script] of Object.entries(scripts)) files[name] = script.text();
  const options = {
    allowJs: true,
    checkJs: true,
    noEmit: true,
    strict: false,
    target: ts.ScriptTarget.ES2022,
    lib: ["lib.es2022.d.ts"],
    types: [],
    // Each assembled script is a world of its own: nothing one defines is visible to the other.
    moduleDetection: ts.ModuleDetectionKind.Force,
  };
  const host = ts.createCompilerHost(options);
  const original = host.getSourceFile.bind(host);
  host.getSourceFile = (name, version) =>
    name in files ? ts.createSourceFile(name, files[name], version, true) : original(name, version);
  host.fileExists = (name) => name in files || ts.sys.fileExists(name);
  host.readFile = (name) => files[name] ?? ts.sys.readFile(name);
  const program = ts.createProgram(Object.keys(files), options, host);
  const problems = [];
  for (const name of Object.keys(scripts)) {
    const source = program.getSourceFile(name);
    const found = [
      ...program.getSyntacticDiagnostics(source),
      ...program.getSemanticDiagnostics(source).filter((one) => REPORTED.has(one.code)),
    ];
    for (const one of found) {
      const { line } = source.getLineAndCharacterOfPosition(one.start ?? 0);
      const from = scripts[name].origin(line);
      problems.push({
        file: from.file,
        line: from.line,
        code: one.code,
        message: ts.flattenDiagnosticMessageText(one.messageText, " "),
      });
    }
  }
  // A line both scripts contain is reported once.
  const key = (one) => `${one.file}:${one.line}:${one.code}:${one.message}`;
  return [...new Map(problems.map((one) => [key(one), one])).values()];
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  const problems = check(assemble((name) => readFileSync(join(dir, name), "utf8")));
  for (const one of problems) console.error(`${one.file}:${one.line} TS${one.code} ${one.message}`);
  if (problems.length) {
    console.error(
      `host JavaScript: ${problems.length} problem${problems.length === 1 ? "" : "s"}.`,
    );
    process.exit(1);
  }
  console.log("host JavaScript: no undefined names, redeclarations or syntax errors.");
}
