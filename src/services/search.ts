import { native } from "./native.ts";
import type { SearchOptions, SearchOutput } from "./native";
import { fileUri, resourceId } from "./resource.ts";

export interface SearchHit {
  path: string;
  line: number;
  text: string;
  start: number;
  end: number;
}
export interface SearchResult {
  hits: SearchHit[];
  warning: string;
  /** Some results are missing, for any of the reasons below. */
  truncated: boolean;
  /**
   * Why the list stopped short, if it did: `hits`, the first `MAX_HITS` are shown; `output`,
   * ripgrep's output passed what is read (very long lines, very many matches).
   */
  limit?: "hits" | "output" | null;
  /** Some files could not be searched (locked, unreadable); the rest were. */
  unreadable?: boolean;
  /**
   * The search ran out of time: how many seconds it ran before it was stopped (WS-5.2). What
   * is in `hits` is what it had found by then -- a shorter answer, not a failed search.
   */
  stoppedAfterSeconds?: number | null;
}

/** How many matches a search lists. */
export const MAX_HITS = 10000;

export const EMPTY_RESULT: SearchResult = { hits: [], warning: "", truncated: false };

/**
 * One identity per file, as the rest of Yavin compares them (`resource.ts`): ripgrep spells a
 * path one way, the editor's document may be keyed by another spelling of the same file.
 */
function fileKey(path: string): string {
  try {
    return resourceId(fileUri(path));
  } catch {
    return path;
  }
}

/** The status line for a finished search: how many, and -- exactly -- why any are missing. */
export function describeSearchResult(result: SearchResult): string {
  const stopped = result.stoppedAfterSeconds;
  if (!result.hits.length) {
    // Never a bare "No matches found" for a search that ran out of time: it did not look
    // everywhere, and saying nothing is there would be saying something false.
    if (stopped != null)
      return `No matches found before the search was stopped after ${stopped} seconds`;
    return result.unreadable
      ? "No matches found in the files that could be searched"
      : result.limit === "output"
        ? "No matches found before the search output limit"
        : "No matches found";
  }
  const files = new Set(result.hits.map((hit) => fileKey(hit.path))).size;
  const notes = [
    stopped != null ? `stopped after ${stopped} seconds; results incomplete` : "",
    result.limit === "hits" ? `first ${MAX_HITS.toLocaleString("en-US")} shown` : "",
    result.limit === "output" ? "output limit reached; results incomplete" : "",
    result.unreadable ? "some files could not be searched" : "",
  ].filter(Boolean);
  return `${result.hits.length} matches in ${files} files${notes.length ? ` (${notes.join("; ")})` : ""}`;
}

/**
 * What the panel says above the results about why they are incomplete, one message per reason
 * (WS-5.2). The deadline and the output limit are different things and are fixed differently --
 * one wants a narrower search, the other a smaller one -- so neither is folded into the other
 * or into a blanket "truncated".
 */
export function searchNotices(result: SearchResult): string[] {
  const narrow = "narrow the search with a folder or a file pattern.";
  return [
    result.stoppedAfterSeconds != null
      ? `Stopped after ${result.stoppedAfterSeconds} seconds — ${narrow}`
      : "",
    result.limit === "output" ? `Results truncated at the output limit — ${narrow}` : "",
  ].filter(Boolean);
}
// `ignoreBOM` keeps a leading U+FEFF in the decoded text instead of dropping it (ED-3.2):
// `byteToColumn` decodes the start of a reported line to count characters, and a mark silently
// swallowed there made every column on that line one too small -- the splice then ate the
// character before the match.
const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const encoder = new TextEncoder();

/** Joins a ripgrep path (relative to `folder`) onto the folder with forward slashes. */
export function joinSearchPath(folder: string, relative: string): string {
  return `${folder.replace(/\/$/, "")}/${relative.replace(/\\/g, "/").replace(/^\.\//, "")}`;
}

export function parseFileList(
  output: SearchOutput,
  folder: string,
): { files: string[]; truncated: boolean } {
  const stopped = output.stoppedAfterSeconds ?? null;
  // A listing stopped at its deadline is not a failed one, whatever exit code being killed
  // left behind: the names it had written are real names, and they are all whole (the native
  // side cuts its partial output back to the last complete one).
  if (output.code > 1 && !output.stdout && stopped == null)
    throw new Error(output.stderr || "Cannot list workspace files");
  const names = output.stdout.split("\0").filter(Boolean);
  if (output.truncated) names.pop(); // The last name may be cut off.
  return {
    files: names.map((name) => joinSearchPath(folder, name)).sort(),
    // Incomplete either way, which is all a file list's callers (quick open, an extension's
    // `findFiles`) can act on.
    truncated: output.truncated || stopped != null || output.code > 1,
  };
}

/** Every workspace file for quick open: full depth, .gitignore aware, dotfiles included. */
export async function listFiles(workspace: string) {
  const output = await native("search_project", {
    workspace,
    id: crypto.randomUUID(),
    options: {
      query: "",
      caseSensitive: false,
      wholeWord: false,
      regex: false,
      hidden: true,
      ignored: false,
      include: [],
      exclude: [],
      folder: workspace,
      buffer: null,
      filesOnly: true,
    },
  });
  return parseFileList(output, workspace);
}

/**
 * EXT-33 E0: the workspace's files matching `include` and none of `exclude` (ripgrep globs, as
 * the search view's), for an extension's `workspace.findFiles`: full depth, hidden files and
 * ignored files included (as VS Code's), `.git` never. `signal` stops the search (`cancel_search`).
 * The native side refuses a `workspace` that is not the one open.
 */
export async function findFiles(
  workspace: string,
  include: string,
  exclude: readonly string[],
  signal: AbortSignal,
): Promise<{ files: string[]; truncated: boolean }> {
  const id = crypto.randomUUID();
  const stop = () => void native("cancel_search", { id }).catch(() => undefined);
  if (signal.aborted) return { files: [], truncated: false };
  signal.addEventListener("abort", stop, { once: true });
  try {
    const output = await native("search_project", {
      workspace,
      id,
      options: {
        query: "",
        caseSensitive: false,
        wholeWord: false,
        regex: false,
        hidden: true,
        ignored: true,
        include: [include],
        exclude: [...exclude],
        folder: workspace,
        buffer: null,
        filesOnly: true,
      },
    });
    return signal.aborted ? { files: [], truncated: false } : parseFileList(output, workspace);
  } finally {
    signal.removeEventListener("abort", stop);
  }
}

export function byteToColumn(text: string, byte: number): number {
  return decoder.decode(encoder.encode(text).slice(0, byte)).length;
}
export function parseSearch(
  output: SearchOutput,
  folder: string,
  bufferPath?: string,
): SearchResult {
  const hits: SearchHit[] = [];
  let skipped = 0;
  let completed = false;
  for (const record of output.stdout.split("\n")) {
    if (!record.trim()) continue;
    let event;
    try {
      event = JSON.parse(record);
    } catch {
      if (output.truncated) break;
      throw new Error("Invalid search output");
    }
    if (event.type === "summary") completed = true;
    if (event.type === "end" && event.data.binary_offset != null) skipped++;
    if (event.type !== "match") continue;
    const data = event.data;
    if (
      typeof data.lines?.text !== "string" ||
      (!bufferPath && typeof data.path?.text !== "string")
    ) {
      skipped++;
      continue;
    }
    const text: string = data.lines.text;
    const path = bufferPath ?? joinSearchPath(folder, data.path.text);
    for (const match of data.submatches) {
      hits.push({
        path,
        line: data.line_number,
        text,
        start: byteToColumn(text, match.start),
        end: byteToColumn(text, match.end),
      });
    }
  }
  const stopped = output.stoppedAfterSeconds ?? null;
  // Exit code 2 with a summary means some paths failed (e.g. locked files); without one, rg stopped early.
  // A search stopped at its deadline has no summary and whatever exit code the kill left: it
  // is reported as the shorter answer it is, never as a search that failed.
  if (output.code > 1 && !completed && !output.truncated && stopped == null)
    throw new Error(output.stderr || "Search failed");
  return {
    hits,
    // Something is missing either way; `limit` and `stoppedAfterSeconds` say which.
    truncated: output.truncated || stopped != null || output.code > 1,
    limit: output.truncated ? "output" : null,
    // A killed search's exit code is the kill's, not ripgrep's verdict on the files it read,
    // so it is not read as "some files could not be searched": the deadline is what happened.
    unreadable: output.code > 1 && stopped == null,
    stoppedAfterSeconds: stopped,
    warning: [
      output.stderr.trim(),
      skipped ? `${skipped} binary or unsupported records skipped.` : "",
    ]
      .filter(Boolean)
      .join(" "),
  };
}

/** How many unsaved buffers are searched at once (each is a ripgrep process). */
const BUFFER_SEARCHES = 4;

/**
 * Searches the workspace (`openOnly`: only the open documents), with every open document that
 * differs from its file searched as the editor holds it.
 *
 * - `buffers`: the open documents' text, by path (`DocumentService.buffers`).
 * - `modified`: which of them differ from the disk (unsaved edits). Only those need their own
 *   text searched -- a clean document's file says the same, so its disk results stand -- unless
 *   `openOnly`, which searches every open document. Without it, every buffer counts as modified.
 *
 * Files are matched by resource identity, so a document opened under another spelling of its
 * path still replaces its file's results.
 */
export async function searchWorkspace(
  workspace: string,
  options: SearchOptions,
  buffers: Record<string, string>,
  openOnly: boolean,
  signal: AbortSignal,
  modified: (path: string) => boolean = () => true,
): Promise<SearchResult> {
  const call = async (request: SearchOptions) => {
    if (signal.aborted) throw new Error("Cancelled");
    const id = crypto.randomUUID();
    const cancel = () => {
      void native("cancel_search", { id }).catch(() => {});
    };
    signal.addEventListener("abort", cancel, { once: true });
    try {
      const result = await native("search_project", { workspace, id, options: request });
      if (signal.aborted) throw new Error("Cancelled");
      return result;
    } finally {
      signal.removeEventListener("abort", cancel);
    }
  };
  const paths = Object.keys(buffers).filter((path) => openOnly || modified(path));
  // The scope's own search and, when buffers are searched, its file list (which of them are
  // in scope -- folder, globs, ignore rules) run side by side.
  const [disk, listed] = await Promise.all([
    openOnly ? null : call(options),
    paths.length ? call({ ...options, filesOnly: true }) : null,
  ]);
  let result: SearchResult = disk
    ? parseSearch(disk, options.folder)
    : { ...EMPTY_RESULT, limit: null, unreadable: false };
  if (listed) {
    const listingStopped = listed.stoppedAfterSeconds ?? null;
    // A list cut off mid-name cannot be told from a complete one, so it still fails the
    // search; one stopped at its deadline ends on a whole name, so what it holds is used and
    // the result says the search was cut short.
    if (listed.truncated || (listed.code > 1 && !listed.stdout && listingStopped == null))
      throw new Error(listed.stderr || "File list is incomplete; narrow search scope");
    if (listingStopped != null) {
      result.truncated = true;
      result.stoppedAfterSeconds = Math.max(result.stoppedAfterSeconds ?? 0, listingStopped);
    }
    if (listed.code > 1 && listingStopped == null) {
      result.truncated = true;
      result.unreadable = true;
    }
    const allowed = new Set(
      listed.stdout
        .split("\0")
        .filter(Boolean)
        .map((p) => fileKey(joinSearchPath(options.folder, p))),
    );
    const searched = new Set(paths.map(fileKey));
    result.hits = result.hits.filter((hit) => !searched.has(fileKey(hit.path)));
    const inScope = paths.filter((path) => allowed.has(fileKey(path)));
    for (let at = 0; at < inScope.length; at += BUFFER_SEARCHES) {
      const batch = inScope.slice(at, at + BUFFER_SEARCHES);
      const overlays = await Promise.all(
        batch.map(async (path) =>
          parseSearch(
            await call({ ...options, include: [], exclude: [], buffer: buffers[path] }),
            options.folder,
            path,
          ),
        ),
      );
      for (const overlay of overlays) {
        result.hits.push(...overlay.hits);
        result.warning = [result.warning, overlay.warning].filter(Boolean).join(" ");
        result.truncated ||= overlay.truncated;
        if (overlay.limit) result.limit = overlay.limit;
        if (overlay.stoppedAfterSeconds != null)
          result.stoppedAfterSeconds = Math.max(
            result.stoppedAfterSeconds ?? 0,
            overlay.stoppedAfterSeconds,
          );
      }
    }
  }
  result.hits.sort((a, b) => a.path.localeCompare(b.path) || a.line - b.line || a.start - b.start);
  if (result.hits.length > MAX_HITS) {
    result.hits.length = MAX_HITS;
    result.truncated = true;
    // Cut here, unless ripgrep's output limit already cut it short (that one says more).
    if (result.limit !== "output") result.limit = "hits";
  }
  return result;
}

/**
 * A search result's line as it reads without its line ending: ripgrep reports a line from disk
 * with its own ending (`\n` or `\r\n`), the editor holds documents with `\n` only, and a CRLF
 * file's text read from disk keeps the `\r` on each line. The same line, however it ended.
 */
function lineBody(text: string): string {
  return text.replace(/\n$/, "").replace(/\r$/, "");
}

/**
 * A file's byte order mark split off its first line (ED-3.2). ripgrep reads with `--encoding
 * utf-8`, which drops a leading U+FEFF before it reports anything: the line 1 it reports -- and
 * every offset into it -- is a character short of line 1 of the file's own text. The mark
 * belongs to the file, not to the line, so it is taken off here, once, where the search's view
 * of a file meets ours; every offset below then counts in the same text ripgrep searched, and
 * the mark is put back exactly as it was found.
 */
function withoutMark(content: string): { mark: string; body: string } {
  return content.charCodeAt(0) === 0xfeff
    ? { mark: content.slice(0, 1), body: content.slice(1) }
    : { mark: "", body: content };
}

/**
 * Where a hit is in a document's text (always `\n` line endings), or null when that line no
 * longer reads as it did. A hit found on disk in a CRLF file carries its `\r\n`.
 */
export function hitOffset(content: string, hit: SearchHit): number | null {
  const { mark, body } = withoutMark(content);
  const lines = body.split("\n");
  const line = lines[hit.line - 1];
  if (line === undefined || lineBody(line) !== lineBody(hit.text)) return null;
  return (
    mark.length +
    lines.slice(0, hit.line - 1).reduce((n, line) => n + line.length + 1, 0) +
    hit.start
  );
}

/**
 * Apply a replacement across a content's hits, where the replacement for each hit is produced by
 * `replacementFor(matchedText, hit)` — a literal string for a plain replace, or a capture-group
 * expansion for a regex replace (WS8). Hits are spliced from the end so earlier offsets never
 * shift; a line that changed since it was found (its ending aside) is **stale** and refuses the
 * whole replace, and overlapping matches are refused — so a stale or conflicting result never
 * produces a partial write.
 */
export function replaceHitsWith(
  content: string,
  hits: SearchHit[],
  replacementFor: (matchedText: string, hit: SearchHit) => string,
): string {
  const { mark, body } = withoutMark(content);
  let text = body;
  const lines = text.split("\n");
  const offsets = [0];
  for (let i = 0; i < lines.length - 1; i++) offsets.push(offsets[i] + lines[i].length + 1);
  const ranges = hits
    .map((hit) => {
      const line = lines[hit.line - 1];
      // The line must read as it did when it was found -- its ending aside: a CRLF file's
      // results replace in its open (LF) document, and in its own CRLF text on disk.
      if (line === undefined || lineBody(line) !== lineBody(hit.text))
        throw new Error("Search results are stale. Search again before replacing.");
      const start = offsets[hit.line - 1] + hit.start;
      const end = offsets[hit.line - 1] + hit.end;
      return { start, end, matched: text.slice(start, end), hit };
    })
    .sort((a, b) => b.start - a.start);
  let previous = text.length + 1;
  for (const range of ranges) {
    if (range.end > previous) throw new Error("Overlapping search matches");
    text =
      text.slice(0, range.start) + replacementFor(range.matched, range.hit) + text.slice(range.end);
    previous = range.start;
  }
  return mark + text;
}

/** Apply a single literal replacement string across a content's hits. */
export function replaceHits(content: string, hits: SearchHit[], replacement: string): string {
  return replaceHitsWith(content, hits, () => replacement);
}

/**
 * Expand a regex replacement template against a match (WS8): `$1`…`$99` and `$<name>` for capture
 * groups, `$&` for the whole match, `$$` for a literal `$`, and `\n`/`\t`/`\r`/`\\` escapes — the
 * same syntax the editor's find/replace uses. A reference to a group that did not participate
 * expands to the empty string.
 */
export function expandReplacement(
  template: string,
  match: ReadonlyArray<string | undefined> & { groups?: Record<string, string | undefined> },
): string {
  let out = "";
  for (let i = 0; i < template.length; i++) {
    const ch = template[i]!;
    if (ch === "\\" && i + 1 < template.length) {
      const n = template[i + 1]!;
      const mapped =
        n === "n" ? "\n" : n === "t" ? "\t" : n === "r" ? "\r" : n === "\\" ? "\\" : null;
      if (mapped !== null) {
        out += mapped;
        i++;
        continue;
      }
      out += ch;
      continue;
    }
    if (ch === "$" && i + 1 < template.length) {
      const n = template[i + 1]!;
      if (n === "$") {
        out += "$";
        i++;
        continue;
      }
      if (n === "&") {
        out += match[0] ?? "";
        i++;
        continue;
      }
      if (n === "<") {
        const close = template.indexOf(">", i + 2);
        if (close !== -1) {
          out += match.groups?.[template.slice(i + 2, close)] ?? "";
          i = close;
          continue;
        }
      }
      if (n >= "0" && n <= "9") {
        const n2 = template[i + 2];
        // Two digits only when that group exists; else a single-digit group, then a literal digit.
        if (n2 && n2 >= "0" && n2 <= "9" && Number(n + n2) < match.length) {
          out += match[Number(n + n2)] ?? "";
          i += 2;
        } else {
          out += match[Number(n)] ?? "";
          i += 1;
        }
        continue;
      }
    }
    out += ch;
  }
  return out;
}

/** The inputs that decide how a replacement is produced (mirrors the search's own mode). */
export interface ReplaceMode {
  readonly regex: boolean;
  readonly caseSensitive: boolean;
  /** The regex pattern that was searched — used to recover capture groups per match. */
  readonly query: string;
}

/**
 * Build the per-hit replacement function for a replace (WS8). A plain replace inserts the literal
 * text. A **regex** replace recovers each match's capture groups by re-running the pattern against
 * the matched span (anchored, so the whole span is one match) and expands the template with
 * {@link expandReplacement}. If the template references groups but the pattern cannot be compiled
 * as a JS RegExp (a ripgrep-only construct), this throws so Apply is refused rather than writing a
 * wrong replacement; a group-free template falls back to the literal (escapes aside).
 */
export function compileReplacer(
  mode: ReplaceMode,
  replacement: string,
): (matchedText: string, hit: SearchHit) => string {
  if (!mode.regex) return () => replacement;
  const usesGroups = /\$(?:\d|&|<)/.test(replacement);
  let re: RegExp | null = null;
  try {
    re = new RegExp(`^(?:${mode.query})$`, mode.caseSensitive ? "s" : "is");
  } catch {
    re = null;
  }
  if (!re) {
    if (usesGroups)
      throw new Error(
        "Capture groups can't be expanded for this pattern; use plain replace or simplify the pattern.",
      );
    const literal = expandReplacement(replacement, [""]); // escapes only (no group refs present)
    return () => literal;
  }
  return (matchedText) => {
    const m = re!.exec(matchedText);
    // The search matched this text and JavaScript's engine does not (its `\w` is ASCII, its
    // case folding differs). Expanding the groups as empty and writing that deleted the text;
    // a template that names groups is refused instead.
    if (!m && usesGroups) throw new Error(DISAGREE);
    return expandReplacement(replacement, m ?? [matchedText]);
  };
}

const DISAGREE =
  "The pattern does not match one of the results the way the search did, so its capture groups cannot be filled in. Nothing was replaced; search again, or simplify the pattern.";

/** One match's capture groups, from the engine that searched (`search_captures`). */
export interface MatchCaptures {
  /** Group 0 (the whole match) first; null for a group that took no part. */
  readonly groups: readonly (string | null)[];
  readonly names: Readonly<Record<string, string>>;
}

/** The capture groups of each matched text, or null where the pattern does not match it. */
export type CaptureLookup = (
  query: string,
  caseSensitive: boolean,
  texts: string[],
) => Promise<(MatchCaptures | null)[]>;

/**
 * The per-hit replacement function for the `hits` about to be replaced (ED-3). As
 * {@link compileReplacer}, but a regex replacement that names capture groups gets them from
 * `lookup` -- the search's own engine -- so what is written is what that engine matched. A hit
 * the engine does not match whole (the file changed, say) refuses the replace.
 *
 * Without a `lookup` (the browser preview has no native side) this is `compileReplacer`.
 */
export async function prepareReplacer(
  mode: ReplaceMode,
  replacement: string,
  hits: readonly SearchHit[],
  lookup: CaptureLookup | null,
): Promise<(matchedText: string, hit: SearchHit) => string> {
  if (!mode.regex) return () => replacement;
  const usesGroups = /\$(?:\d|&|<)/.test(replacement);
  if (!usesGroups || !lookup) return compileReplacer(mode, replacement);
  const texts = [...new Set(hits.map((hit) => lineBody(hit.text).slice(hit.start, hit.end)))];
  let found: (MatchCaptures | null)[];
  try {
    found = await lookup(mode.query, mode.caseSensitive, texts);
  } catch {
    // No answer from the engine: the strict JavaScript path, which refuses what it cannot match.
    return compileReplacer(mode, replacement);
  }
  if (!Array.isArray(found) || found.length !== texts.length)
    return compileReplacer(mode, replacement);
  const captures = new Map(texts.map((text, index) => [text, found[index] ?? null]));
  return (matchedText) => {
    const match = captures.get(matchedText);
    if (!match) throw new Error(DISAGREE);
    const groups: (string | undefined)[] & { groups?: Record<string, string> } = match.groups.map(
      (group) => group ?? undefined,
    );
    groups.groups = { ...match.names };
    return expandReplacement(replacement, groups);
  };
}

/**
 * ED-3.1: which of the files a replace is about to rewrite may be rewritten, and which are
 * marked read-only on disk. Replacing in a read-only file cannot end well -- an open document
 * is left dirty with a save that will be refused, a closed one fails its guarded write -- so
 * those files are left out of the replace entirely and reported, rather than attempted.
 *
 * `readOnly` is the native check (`is_read_only`, the same one the Document Model opens files
 * with). A probe that cannot answer never blocks a replace: the write itself decides then, as
 * it did before.
 */
export async function withoutReadOnlyFiles(
  paths: Iterable<string>,
  readOnly: (path: string) => Promise<boolean>,
): Promise<{ allowed: string[]; skipped: string[] }> {
  const files = [...paths];
  const locked = await Promise.all(files.map((path) => readOnly(path).then(Boolean, () => false)));
  return {
    allowed: files.filter((_, index) => !locked[index]),
    skipped: files.filter((_, index) => locked[index]),
  };
}

/** How many files a replace left alone, and which -- for the line the panel reports. */
export function describeSkippedFiles(names: readonly string[]): string {
  if (!names.length) return "";
  const shown = names.slice(0, 3);
  const rest = names.length - shown.length;
  const list = rest ? `${shown.join(", ")} and ${rest} more` : shown.join(", ");
  return `${names.length} ${names.length === 1 ? "file" : "files"} skipped (read-only): ${list}.`;
}
