import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import {
  EMPTY_RESULT,
  MAX_HITS,
  compileReplacer,
  describeSearchResult,
  describeSkippedFiles,
  expandReplacement,
  hitOffset,
  parseFileList,
  parseSearch,
  prepareReplacer,
  replaceHits,
  replaceHitsWith,
  searchNotices,
  searchWorkspace,
  withoutReadOnlyFiles,
  type SearchResult,
} from "./search.ts";
import { fakeRipgrep } from "./search.fake.ts";
import type { SearchOptions } from "./native.ts";

const match = JSON.stringify({
  type: "match",
  data: {
    path: { text: "./a.ts" },
    lines: { text: "a needle\n" },
    line_number: 1,
    submatches: [{ start: 2, end: 8 }],
  },
});
const summary = JSON.stringify({ type: "summary", data: {} });

test("search keeps partial results when some paths cannot be read", () => {
  const result = parseSearch(
    {
      stdout: `${match}\n${summary}\n`,
      stderr: "rg: locked.db: Access denied",
      code: 2,
      truncated: false,
    },
    "/work",
  );
  assert.deepEqual(result.hits, [
    { path: "/work/a.ts", line: 1, text: "a needle\n", start: 2, end: 8 },
  ]);
  assert.equal(result.truncated, true);
  assert.match(result.warning, /Access denied/);
});

test("file lists map ripgrep paths and drop a cut-off final name", () => {
  assert.deepEqual(
    parseFileList(
      { stdout: ".\\src\\b.ts\0./a.ts\0", stderr: "", code: 0, truncated: false },
      "/work/",
    ),
    { files: ["/work/a.ts", "/work/src/b.ts"], truncated: false },
  );
  assert.deepEqual(
    parseFileList({ stdout: "a.ts\0parti", stderr: "", code: 0, truncated: true }, "/work").files,
    ["/work/a.ts"],
  );
});

test("search reports fatal errors such as an invalid regex", () => {
  assert.throws(
    () =>
      parseSearch(
        { stdout: "", stderr: "rg: regex parse error", code: 2, truncated: false },
        "/work",
      ),
    /regex parse error/,
  );
});

test("a hit is found in its document whatever the file's line endings", () => {
  const content = "one\ntwo words\nthree";
  const hit = { path: "/w/a.txt", line: 2, start: 4, end: 9 };
  // Found on disk: ripgrep reports the line with its own ending, CRLF or LF.
  assert.equal(hitOffset(content, { ...hit, text: "two words\r\n" }), 8);
  assert.equal(hitOffset(content, { ...hit, text: "two words\n" }), 8);
  // Found in an open document's text, the last line has no ending.
  assert.equal(hitOffset(content, { ...hit, line: 3, start: 0, end: 5, text: "three" }), 14);
  // The line has changed since: no position.
  assert.equal(hitOffset(content, { ...hit, text: "two other words\r\n" }), null);
  assert.equal(hitOffset(content, { ...hit, line: 9, text: "two words\n" }), null);
});

// --- IDE-02: the whole TypeScript side, against the native boundary --------------------------

/**
 * The native side as the window reaches it (`window.__TAURI_INTERNALS__.invoke`), answering
 * searches from files held in memory (`fakeRipgrep`). Only the IPC boundary is stood in for:
 * `searchWorkspace` runs as it does in the app.
 */
function nativeSearch(
  disk: Record<string, string>,
  options: {
    hold?: Promise<void>;
    answer?: (request: Record<string, unknown>) => unknown;
  } = {},
) {
  const calls: { command: string; args: Record<string, unknown> }[] = [];
  Object.assign(globalThis, {
    isTauri: true,
    window: globalThis,
    __TAURI_INTERNALS__: {
      invoke: async (command: string, args: Record<string, unknown>) => {
        calls.push({ command, args });
        if (command === "cancel_search") return null;
        if (options.hold) await options.hold;
        const request = args.options as Record<string, unknown>;
        const answer = options.answer?.(request);
        if (answer !== undefined) return answer;
        return fakeRipgrep(disk, request as unknown as Parameters<typeof fakeRipgrep>[1]);
      },
    },
  });
  return {
    calls,
    searches: () => calls.filter((call) => call.command === "search_project"),
    buffers: () =>
      calls.filter(
        (call) =>
          call.command === "search_project" &&
          (call.args.options as { buffer: string | null }).buffer !== null,
      ),
  };
}

const DISK = {
  "C:/work/src/a.ts": "const needle = 1;\nneedle();\n",
  "C:/work/src/b.ts": "no match here\n",
  "C:/work/lib/c.rs": "fn needle() {}\r\n",
};

const request = (query: string, extra: Partial<SearchOptions> = {}): SearchOptions => ({
  query,
  caseSensitive: false,
  wholeWord: false,
  regex: false,
  hidden: false,
  ignored: false,
  include: [],
  exclude: [],
  folder: "C:/work",
  buffer: null,
  filesOnly: false,
  ...extra,
});

const live = () => new AbortController().signal;
const where = (result: SearchResult) =>
  result.hits.map((hit) => `${hit.path}:${hit.line}:${hit.start}`);

test("workspace, folder and glob scopes, regex, case and whole word reach the native search", async () => {
  nativeSearch(DISK);
  const all = await searchWorkspace("C:/work", request("needle"), {}, false, live());
  assert.deepEqual(where(all), [
    "C:/work/lib/c.rs:1:3",
    "C:/work/src/a.ts:1:6",
    "C:/work/src/a.ts:2:0",
  ]);
  const folder = await searchWorkspace(
    "C:/work",
    request("needle", { folder: "C:/work/src" }),
    {},
    false,
    live(),
  );
  assert.deepEqual(where(folder), ["C:/work/src/a.ts:1:6", "C:/work/src/a.ts:2:0"]);
  const included = await searchWorkspace(
    "C:/work",
    request("needle", { include: ["*.rs"] }),
    {},
    false,
    live(),
  );
  assert.deepEqual(where(included), ["C:/work/lib/c.rs:1:3"]);
  const excluded = await searchWorkspace(
    "C:/work",
    request("needle", { exclude: ["lib/**"] }),
    {},
    false,
    live(),
  );
  assert.equal(excluded.hits.length, 2);
  const regex = await searchWorkspace(
    "C:/work",
    request("need.e\\(", { regex: true }),
    {},
    false,
    live(),
  );
  assert.deepEqual(where(regex), ["C:/work/lib/c.rs:1:3", "C:/work/src/a.ts:2:0"]);
  const cased = await searchWorkspace(
    "C:/work",
    request("NEEDLE", { caseSensitive: true }),
    {},
    false,
    live(),
  );
  assert.equal(cased.hits.length, 0);
  const word = await searchWorkspace(
    "C:/work",
    request("need", { wholeWord: true }),
    {},
    false,
    live(),
  );
  assert.equal(word.hits.length, 0);
  assert.equal(describeSearchResult(all), "3 matches in 2 files");
});

test("unsaved edits are searched as the editor holds them; saved documents are not searched twice", async () => {
  const native = nativeSearch(DISK);
  // The editor holds a.ts under another spelling of its path, with an unsaved edit.
  const buffers = {
    "c:\\work\\src\\a.ts": "const other = 1;\nstill a needle\n",
    "C:/work/src/b.ts": "no match here\n",
  };
  const modified = (path: string) => path === "c:\\work\\src\\a.ts";
  const result = await searchWorkspace(
    "C:/work",
    request("needle"),
    buffers,
    false,
    live(),
    modified,
  );
  // a.ts's disk results are replaced by its buffer's -- whatever the spelling -- and listed
  // under the document's own path; c.rs (not open) keeps its disk result.
  assert.deepEqual(where(result), ["C:/work/lib/c.rs:1:3", "c:\\work\\src\\a.ts:2:8"]);
  // One disk search, one listing, one buffer: the saved b.ts is not searched again.
  assert.equal(native.buffers().length, 1);
  assert.equal(native.searches().length, 3);
});

test("an unsaved edit that removes every match removes the file's disk results", async () => {
  nativeSearch(DISK);
  const result = await searchWorkspace(
    "C:/work",
    request("needle"),
    { "C:/work/src/a.ts": "nothing left\n" },
    false,
    live(),
  );
  assert.deepEqual(where(result), ["C:/work/lib/c.rs:1:3"]);
});

test("'Open files only' searches every open document, and an out-of-scope one not at all", async () => {
  const native = nativeSearch(DISK);
  const buffers = {
    "C:/work/src/a.ts": "needle\n",
    "C:/work/lib/c.rs": "needle\n",
  };
  const result = await searchWorkspace(
    "C:/work",
    request("needle", { include: ["*.ts"] }),
    buffers,
    true,
    live(),
    () => false, // both saved: still searched, they are what "open files" means
  );
  assert.deepEqual(where(result), ["C:/work/src/a.ts:1:0"]);
  // No disk search; the listing kept c.rs (excluded by the glob) out.
  assert.equal(native.buffers().length, 1);
});

test("a listing that cannot complete fails the search rather than guessing", async () => {
  nativeSearch(DISK, {
    answer: (options) =>
      options.filesOnly
        ? { stdout: "", stderr: "rg: too many files", code: 2, truncated: false }
        : undefined,
  });
  await assert.rejects(
    searchWorkspace("C:/work", request("needle"), { "C:/work/src/a.ts": "x\n" }, false, live()),
    /too many files/,
  );
});

test("the status line says exactly why results are missing", async () => {
  const many: Record<string, string> = {};
  for (let i = 0; i < 101; i++) many[`C:/work/f${i}.txt`] = "x ".repeat(100) + "\n";
  nativeSearch(many);
  const capped = await searchWorkspace("C:/work", request("x"), {}, false, live());
  assert.equal(capped.hits.length, MAX_HITS);
  assert.equal(capped.limit, "hits");
  assert.match(describeSearchResult(capped), /^10000 matches in 100 files \(first 10,000 shown\)$/);

  const summary = JSON.stringify({ type: "summary", data: {} });
  const one = JSON.stringify({
    type: "match",
    data: {
      path: { text: "a.ts" },
      lines: { text: "x\n" },
      line_number: 1,
      submatches: [{ start: 0, end: 1 }],
    },
  });
  const output = parseSearch(
    { stdout: `${one}\n{"type":"ma`, stderr: "", code: 0, truncated: true },
    "C:/w",
  );
  assert.match(describeSearchResult(output), /\(output limit reached; results incomplete\)$/);
  const unreadable = parseSearch(
    { stdout: `${one}\n${summary}\n`, stderr: "locked", code: 2, truncated: false },
    "C:/w",
  );
  assert.match(describeSearchResult(unreadable), /\(some files could not be searched\)$/);
  const complete = parseSearch(
    { stdout: `${one}\n${summary}\n`, stderr: "", code: 0, truncated: false },
    "C:/w",
  );
  assert.equal(describeSearchResult(complete), "1 matches in 1 files");
  assert.equal(describeSearchResult({ ...EMPTY_RESULT }), "No matches found");
  assert.equal(
    describeSearchResult({ ...EMPTY_RESULT, unreadable: true, truncated: true }),
    "No matches found in the files that could be searched",
  );
});

test("WS-5.2 a search stopped at its deadline keeps its matches and says it was cut short", () => {
  // The native side hands over whole records only, and the seconds it ran before it stopped.
  const stopped = parseSearch(
    { stdout: `${match}\n`, stderr: "", code: 1, truncated: false, stoppedAfterSeconds: 120 },
    "/work",
  );
  assert.deepEqual(stopped.hits, [
    { path: "/work/a.ts", line: 1, text: "a needle\n", start: 2, end: 8 },
  ]);
  assert.equal(stopped.stoppedAfterSeconds, 120);
  // Some results are missing -- but not because of the output limit, which has its own word.
  assert.equal(stopped.truncated, true);
  assert.equal(stopped.limit, null);
  assert.match(describeSearchResult(stopped), /stopped after 120 seconds/);

  // A cut-short search is not a failure: there is no summary record to say ripgrep finished,
  // and the exit code is whatever being killed left behind.
  const nothing = parseSearch(
    { stdout: "", stderr: "", code: 2, truncated: false, stoppedAfterSeconds: 120 },
    "/work",
  );
  assert.equal(nothing.hits.length, 0);
  // Nor is it empty: "No matches found" would say the search had looked everywhere.
  assert.notEqual(describeSearchResult(nothing), "No matches found");
  assert.match(describeSearchResult(nothing), /stopped after 120 seconds/);

  // The deadline and the output limit are two different things, each with its own message.
  assert.deepEqual(searchNotices(stopped), [
    "Stopped after 120 seconds — narrow the search with a folder or a file pattern.",
  ]);
  assert.deepEqual(searchNotices({ ...EMPTY_RESULT, truncated: true, limit: "output" }), [
    "Results truncated at the output limit — narrow the search with a folder or a file pattern.",
  ]);
  assert.equal(searchNotices({ ...stopped, limit: "output" }).length, 2);
  assert.deepEqual(searchNotices(EMPTY_RESULT), []);
});

test("WS-5.2 a workspace search whose deadline passes reports its matches, not an error", async () => {
  nativeSearch(DISK, {
    answer: (options) =>
      options.filesOnly
        ? undefined
        : { stdout: `${match}\n`, stderr: "", code: 1, truncated: false, stoppedAfterSeconds: 120 },
  });
  const result = await searchWorkspace("C:/work", request("needle"), {}, false, live());
  assert.deepEqual(where(result), ["C:/work/a.ts:1:2"]);
  assert.equal(result.stoppedAfterSeconds, 120);
  assert.match(describeSearchResult(result), /stopped after 120 seconds/);
  // A file listing cut short is the same: what it named is used, and the result says so.
  nativeSearch(DISK, {
    answer: (options) =>
      options.filesOnly
        ? {
            stdout: ".\\src\\a.ts\0",
            stderr: "",
            code: 1,
            truncated: false,
            stoppedAfterSeconds: 120,
          }
        : undefined,
  });
  const listed = await searchWorkspace(
    "C:/work",
    request("needle"),
    { "C:/work/src/a.ts": "a needle here\n" },
    false,
    live(),
  );
  assert.equal(listed.stoppedAfterSeconds, 120);
  // The names it did write are used: the unsaved a.ts is searched as the editor holds it, and
  // the disk result for the file it never named stands.
  assert.deepEqual(where(listed), ["C:/work/lib/c.rs:1:3", "C:/work/src/a.ts:1:2"]);
});

test("cancelling before it starts asks nothing; while it runs, cancels it natively and drops its answer", async () => {
  const before = new AbortController();
  before.abort();
  const idle = nativeSearch(DISK);
  await assert.rejects(
    searchWorkspace("C:/work", request("needle"), {}, false, before.signal),
    /Cancelled/,
  );
  assert.equal(idle.calls.length, 0);

  let release!: () => void;
  const native = nativeSearch(DISK, { hold: new Promise<void>((resolve) => (release = resolve)) });
  const running = new AbortController();
  const search = searchWorkspace("C:/work", request("needle"), {}, false, running.signal);
  await new Promise((resolve) => setTimeout(resolve, 0));
  running.abort(); // a newer query, or the workspace closing (its signal is combined in)
  const [started] = native.searches();
  const cancelled = native.calls.find((call) => call.command === "cancel_search");
  assert.equal(cancelled?.args.id, started.args.id, "the running search is the one cancelled");
  release();
  await assert.rejects(search, /Cancelled/); // its late answer is not a result
});

test("a search refused for a workspace that changed reports it, and returns nothing", async () => {
  Object.assign(globalThis, {
    isTauri: true,
    window: globalThis,
    __TAURI_INTERNALS__: {
      invoke: async () => {
        throw "Workspace changed; search again";
      },
    },
  });
  await assert.rejects(
    searchWorkspace("C:/old", request("needle"), {}, false, live()),
    /Workspace changed/,
  );
});

test("replacing: LF, CRLF on disk, CRLF results in an LF editor, mixed endings", () => {
  const hit = (line: number, text: string, start: number, end: number) => ({
    path: "C:/w/a.ts",
    line,
    text,
    start,
    end,
  });
  // LF file, closed: read from disk.
  assert.equal(
    replaceHits("a foo\nfoo b\n", [hit(1, "a foo\n", 2, 5), hit(2, "foo b\n", 0, 3)], "bar"),
    "a bar\nbar b\n",
  );
  // CRLF file, closed: its own text keeps its CRLF.
  assert.equal(replaceHits("a foo\r\nb\r\n", [hit(1, "a foo\r\n", 2, 5)], "bar"), "a bar\r\nb\r\n");
  // CRLF file, open: found on disk (CRLF), replaced in the editor's LF text -- not "stale".
  assert.equal(replaceHits("a foo\nb\n", [hit(1, "a foo\r\n", 2, 5)], "bar"), "a bar\nb\n");
  // Mixed endings: each line compared as it reads.
  assert.equal(
    replaceHits("x foo\r\ny foo\nz", [hit(1, "x foo\r\n", 2, 5), hit(2, "y foo\n", 2, 5)], "bar"),
    "x bar\r\ny bar\nz",
  );
  // The last line, with no ending.
  assert.equal(replaceHits("a\nfoo", [hit(2, "foo", 0, 3)], "bar"), "a\nbar");
});

test("expandReplacement: numbered and named groups, whole match, literal $, and escapes (WS8)", () => {
  const m = /(?<first>\w+)_(?<second>\w+)/.exec("foo_bar")!;
  assert.equal(expandReplacement("$2-$1", m), "bar-foo");
  assert.equal(expandReplacement("$<second><$<first>", m), "bar<foo");
  assert.equal(expandReplacement("[$&]", m), "[foo_bar]", "$& is the whole match");
  assert.equal(expandReplacement("50$$", m), "50$", "$$ is a literal dollar");
  assert.equal(expandReplacement("a\\nb\\t$1", m), "a\nb\tfoo", "\\n and \\t escapes expand");
  assert.equal(expandReplacement("$9", m), "", "a group that did not participate is empty");
  // Two-digit group index only when that group exists, else single digit + a literal digit.
  const ten = /(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)/.exec("abcdefghij")!;
  assert.equal(expandReplacement("$10", ten), "j", "$10 uses group 10 when it exists");
  assert.equal(expandReplacement("$10", m), "foo0", "with <10 groups, $10 is $1 then a literal 0");
});

test("compileReplacer: literal vs regex capture-group expansion, and validation (WS8)", () => {
  const hit = { path: "C:/w/a.ts", line: 1, text: "foo_bar baz\n", start: 0, end: 7 };
  // Plain (non-regex) replace inserts the literal text, `$1` included, verbatim.
  const literal = compileReplacer({ regex: false, caseSensitive: true, query: "foo_bar" }, "$1x");
  assert.equal(replaceHitsWith("foo_bar baz\n", [hit], literal), "$1x baz\n");
  // Regex replace recovers the match's groups and expands the template.
  const swap = compileReplacer(
    { regex: true, caseSensitive: true, query: "(\\w+)_(\\w+)" },
    "$2-$1",
  );
  assert.equal(replaceHitsWith("foo_bar baz\n", [hit], swap), "bar-foo baz\n");
  // Named groups, case-insensitive.
  const named = compileReplacer(
    { regex: true, caseSensitive: false, query: "(?<a>[a-z]+)_(?<b>[a-z]+)" },
    "$<b>$<a>",
  );
  assert.equal(
    replaceHitsWith("FOO_bar baz\n", [{ ...hit, text: "FOO_bar baz\n" }], named),
    "barFOO baz\n",
  );
  // A template referencing groups the pattern can't provide (uncompilable in JS) is refused.
  assert.throws(
    () => compileReplacer({ regex: true, caseSensitive: true, query: "(?P<x>a)" }, "$1"),
    /Capture groups can't be expanded/,
  );
});

test("replacing never touches a line that changed since it was found", () => {
  const found = { path: "C:/w/a.ts", line: 1, text: "a foo\r\n", start: 2, end: 5 };
  for (const content of ["a fool\n", "a foo extra\r\n", "", "b\na foo\n"])
    assert.throws(() => replaceHits(content, [found], "bar"), /stale/, JSON.stringify(content));
  // Only the ending differs: the same line.
  assert.equal(replaceHits("a foo", [found], "bar"), "a bar");
  // Overlapping matches are refused rather than half-applied.
  assert.throws(
    () =>
      replaceHits(
        "aaaa\n",
        [
          { ...found, text: "aaaa\n", start: 0, end: 3 },
          { ...found, text: "aaaa\n", start: 1, end: 4 },
        ],
        "b",
      ),
    /Overlapping/,
  );
});

// ED-3. The search (ripgrep: Unicode classes) matched the whole of this word; JavaScript's
// ASCII-only class does not match it at all. The groups were then expanded as empty strings and the
// file was written with the word gone.
const UNICODE_WORD = "h" + String.fromCodePoint(0xe9) + "llo_x";
const WORD_PATTERN = "(" + String.fromCodePoint(0x5c) + "w+)_x";
const unicodeHit = { path: "/w/a.ts", line: 1, text: UNICODE_WORD + "!", start: 0, end: 7 };

test("ED-3 a regex replacement the JavaScript engine cannot match is refused, never written empty", () => {
  const mode = { regex: true, caseSensitive: true, query: WORD_PATTERN };
  const replace = compileReplacer(mode, "$1_y");
  assert.throws(
    () => replaceHitsWith(UNICODE_WORD + "!", [unicodeHit], replace),
    /Nothing was replaced/,
  );
  // A template that names no group needs no second match: it is still written.
  assert.equal(replaceHitsWith(UNICODE_WORD + "!", [unicodeHit], compileReplacer(mode, "z")), "z!");
});

test("ED-3 capture groups come from the search's own engine when it can be asked", async () => {
  const { prepareReplacer } = await import("./search.ts");
  const mode = { regex: true, caseSensitive: true, query: WORD_PATTERN };
  const asked: string[][] = [];
  const stem = UNICODE_WORD.slice(0, 5);
  const engine = async (_query: string, _case: boolean, texts: string[]) => {
    asked.push(texts);
    return texts.map((text) =>
      text === UNICODE_WORD ? { groups: [text, stem], names: { word: stem } } : null,
    );
  };
  const replace = await prepareReplacer(mode, "$1_y $<word>", [unicodeHit, unicodeHit], engine);
  assert.deepEqual(asked, [[UNICODE_WORD]], "each distinct matched text is asked about once");
  assert.equal(
    replaceHitsWith(UNICODE_WORD + "!", [unicodeHit], replace),
    stem + "_y " + stem + "!",
  );
  // A result the engine does not match whole (the line changed under it) refuses the replace.
  const other = { ...unicodeHit, text: "other_x!", end: 7 };
  const refused = await prepareReplacer(mode, "$1_y", [other], engine);
  assert.throws(() => replaceHitsWith("other_x!", [other], refused), /Nothing was replaced/);
  // No engine to ask (the browser preview), or no answer: the strict JavaScript path.
  for (const lookup of [null, async () => Promise.reject(new Error("no native side"))]) {
    const fallback = await prepareReplacer(mode, "$1_y", [unicodeHit], lookup);
    assert.throws(
      () => replaceHitsWith(UNICODE_WORD + "!", [unicodeHit], fallback),
      /Nothing was replaced/,
    );
  }
  // A plain replacement, and a regex one without groups, never ask.
  asked.length = 0;
  await prepareReplacer({ ...mode, regex: false }, "$1", [unicodeHit], engine);
  await prepareReplacer(mode, "plain", [unicodeHit], engine);
  assert.deepEqual(asked, []);
});

// ED-3.2. ripgrep reads with `--encoding utf-8`, which drops a leading byte order mark before
// anything is reported: line 1 of a file that has one comes back a character short, offsets
// included. The mark is the file's, not the line's, and replacing must put it back untouched.
const BOM = String.fromCharCode(0xfeff);

test("ED-3.2 a byte order mark on line 1 does not make a result stale", () => {
  const raw = `${BOM}let needle = 1;\nlet needle = 2;\n`;
  // As ripgrep reports it: no mark on line 1, so `start` counts from `let`.
  const hit = (line: number) => ({
    path: "C:/w/a.ts",
    line,
    text: `let needle = ${line};\n`,
    start: 4,
    end: 10,
  });
  assert.equal(replaceHits(raw, [hit(1)], "pin"), `${BOM}let pin = 1;\nlet needle = 2;\n`);
  assert.equal(replaceHits(raw, [hit(2)], "pin"), `${BOM}let needle = 1;\nlet pin = 2;\n`);
  assert.equal(replaceHits(raw, [hit(1), hit(2)], "pin"), `${BOM}let pin = 1;\nlet pin = 2;\n`);
  // Revealing the hit lands on the match, not a character before it.
  assert.equal(hitOffset(raw, hit(1)), 5);
  assert.equal(raw.slice(5, 11), "needle");
  assert.equal(hitOffset(raw, hit(2)), 21);
  // A mark and CRLF together: both survive, and line 1 is still not stale.
  const crlf = `${BOM}let needle = 1;\r\nlet needle = 2;\r\n`;
  const ending = (line: number) => ({ ...hit(line), text: `let needle = ${line};\r\n` });
  assert.equal(
    replaceHits(crlf, [ending(1), ending(2)], "pin"),
    `${BOM}let pin = 1;\r\nlet pin = 2;\r\n`,
  );
  // A line that really did change is still stale, mark or no mark.
  assert.throws(() => replaceHits(`${BOM}let pin = 1;\n`, [hit(1)], "pin"), /stale/);
});

test("ED-3.1 replace-in-files leaves a read-only file alone instead of dirtying it", async () => {
  const locked = new Set(["C:/w/locked.ts"]);
  const probed: string[] = [];
  const readOnly = async (path: string) => {
    probed.push(path);
    return locked.has(path);
  };
  assert.deepEqual(
    await withoutReadOnlyFiles(["C:/w/a.ts", "C:/w/locked.ts", "C:/w/b.ts"], readOnly),
    { allowed: ["C:/w/a.ts", "C:/w/b.ts"], skipped: ["C:/w/locked.ts"] },
  );
  assert.deepEqual(probed, ["C:/w/a.ts", "C:/w/locked.ts", "C:/w/b.ts"], "each file asked once");
  // Every file locked: nothing is written, and nothing is lost either.
  assert.deepEqual(await withoutReadOnlyFiles(["C:/w/locked.ts"], readOnly), {
    allowed: [],
    skipped: ["C:/w/locked.ts"],
  });
  // A probe that cannot answer must not block a replace the write itself would allow.
  assert.deepEqual(
    await withoutReadOnlyFiles(["C:/w/a.ts"], () => Promise.reject(new Error("gone"))),
    { allowed: ["C:/w/a.ts"], skipped: [] },
  );
});

test("ED-3.1 the report names the files that were skipped", () => {
  assert.equal(describeSkippedFiles([]), "");
  assert.equal(describeSkippedFiles(["a.ts"]), "1 file skipped (read-only): a.ts.");
  assert.equal(describeSkippedFiles(["a.ts", "b.ts"]), "2 files skipped (read-only): a.ts, b.ts.");
  assert.equal(
    describeSkippedFiles(["a.ts", "b.ts", "c.ts", "d.ts", "e.ts"]),
    "5 files skipped (read-only): a.ts, b.ts, c.ts and 2 more.",
  );
});

/**
 * ED-3.2 against the real engine. The finding was that ripgrep's view of line 1 and the file's
 * own text disagree; what ripgrep actually does cannot be assumed, so the bundled binary --
 * the one the app runs -- is asked, with the arguments `search_args` passes it, and the
 * replace path is driven from its answer. Skipped where the binary is not in the checkout.
 */
const ripgrep = resolve("src-tauri/resources/search/rg.exe");

test(
  "ED-3.2 real ripgrep drops the byte order mark, and the result it reports still replaces",
  { skip: existsSync(ripgrep) ? false : "ripgrep is not in this checkout" },
  async () => {
    const folder = mkdtempSync(join(tmpdir(), "yavin-search-bom-"));
    try {
      const files = {
        "lf.txt": `${BOM}let needle = 1;\nlet needle = 2;\n`,
        "crlf.txt": `${BOM}let needle = 1;\r\nlet needle = 2;\r\n`,
      };
      for (const [name, text] of Object.entries(files))
        writeFileSync(join(folder, name), text, "utf8");
      const search = (name: string) => {
        const run = spawnSync(
          ripgrep,
          // `search_args`: --encoding utf-8 is what drops the mark.
          [
            "--no-config",
            "--json",
            "--encoding",
            "utf-8",
            "--color",
            "never",
            "--fixed-strings",
            "--ignore-case",
            "--regexp",
            "needle",
            name,
          ],
          { cwd: folder, encoding: "utf8" },
        );
        return parseSearch(
          { stdout: run.stdout, stderr: run.stderr, code: run.status ?? 0, truncated: false },
          folder.replace(/\\/g, "/"),
        ).hits;
      };

      const lf = search("lf.txt");
      assert.equal(lf.length, 2);
      // The engine's own answer: line 1 has no mark, so its offsets start at `let`.
      assert.equal(lf[0].text, "let needle = 1;\n");
      assert.deepEqual([lf[0].start, lf[0].end], [4, 10]);

      // The whole replace path, driven by what the engine reported, against the bytes on disk.
      for (const [name, hits] of [
        ["lf.txt", lf],
        ["crlf.txt", search("crlf.txt")],
      ] as const) {
        const raw = files[name as keyof typeof files];
        const matched: string[] = [];
        const written = replaceHitsWith(raw, hits, (text) => {
          matched.push(text);
          return "pin";
        });
        // Every span we splice out is the text the engine said it matched: the two agree.
        assert.deepEqual(matched, ["needle", "needle"], name);
        assert.equal(written, raw.replace(/needle/g, "pin"), name);
        assert.equal(written.charCodeAt(0), 0xfeff, `${name} keeps its byte order mark`);

        // And the capture-group path: the text handed to the engine that fills the groups in
        // is the same span, so a line-1 result is expanded rather than refused.
        const asked: string[] = [];
        const replace = await prepareReplacer(
          { regex: true, caseSensitive: false, query: "need(le)" },
          "<$1>",
          hits,
          async (_query, _case, texts) => {
            asked.push(...texts);
            return texts.map((text) => ({ groups: [text, text.slice(4)], names: {} }));
          },
        );
        assert.deepEqual(asked, ["needle"], name);
        assert.equal(replaceHitsWith(raw, hits, replace), raw.replace(/needle/g, "<le>"), name);
      }
    } finally {
      rmSync(folder, { recursive: true, force: true });
    }
  },
);

test("ED-3.2 a line that itself begins with a byte order mark keeps its true columns", () => {
  // Not the file's mark (ripgrep drops that one) but a stray U+FEFF at the start of a later
  // line, which the engine does report. Decoding the line's bytes must not swallow it, or the
  // column is one short and the splice eats the character before the match.
  const record = JSON.stringify({
    type: "match",
    data: {
      path: { text: "./a.ts" },
      lines: { text: `${BOM}foo bar\n` },
      line_number: 2,
      // Bytes: three for the mark, then `foo `; `bar` is bytes 7 to 10.
      submatches: [{ start: 7, end: 10 }],
    },
  });
  const hits = parseSearch(
    { stdout: `${record}\n${summary}\n`, stderr: "", code: 0, truncated: false },
    "/work",
  ).hits;
  assert.deepEqual([hits[0].start, hits[0].end], [5, 8]);
  assert.equal(replaceHits(`x\n${BOM}foo bar\n`, hits, "pin"), `x\n${BOM}foo pin\n`);
});
