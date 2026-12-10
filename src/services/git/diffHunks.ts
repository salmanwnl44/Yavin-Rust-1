/**
 * A single `@@ ... @@` hunk from a unified diff, kept as raw lines (each still
 * prefixed with its leading ' '/'+'/'-'/'\' marker) so it can be fed back to
 * `git apply` byte-for-byte unchanged -- see `buildPatch`.
 */
export interface DiffHunk {
  header: string;
  lines: string[];
  additions: number;
  deletions: number;
  /**
   * The line this hunk starts at on each side, read from its own `@@ -a,b +c,d @@`
   * header. A side that does not exist -- the old side of a new file, the new side of a
   * deleted one -- starts at 0, which is what Git itself writes there.
   */
  oldStart: number;
  newStart: number;
}

/**
 * A shape of diff this parser does not read. Naming it lets the view say so instead of
 * showing numbers and lines it has guessed at:
 *
 * - `combined` -- a merge's own diff format, one marker column per parent.
 * - `severalFiles` -- a whole patch handed to the one-file parser; use `parseFileDiffs`.
 * - `hunkHeader` -- an `@@` line whose line ranges could not be read.
 */
export type UnreadableDiff = "combined" | "severalFiles" | "hunkHeader";

export interface ParsedDiff {
  /** `diff --git`/`index`/`---`/`+++` lines that precede the first hunk. */
  headerLines: string[];
  hunks: DiffHunk[];
  /**
   * Set when the diff is a shape this parser does not read. Then `hunks` is empty --
   * half-read hunks are worse than none -- and `buildPatch` refuses to patch from it.
   */
  unreadable?: UnreadableDiff;
}

/** What to tell the user about a diff that was refused. */
export function unreadableDiffReason(kind: UnreadableDiff): string {
  switch (kind) {
    case "combined":
      return "This is a merge's combined diff: Git marks every line once per parent, and Yavin cannot show it line by line. Open the merge's parents to see what each side changed.";
    case "severalFiles":
      return "This diff covers several files, and has to be read one file at a time.";
    case "hunkHeader":
      return "This diff has a hunk header Yavin does not recognise, so none of its line numbers can be trusted.";
  }
}

/**
 * Splits one file's unified diff (as returned by `git diff -- <file>`) into its
 * leading header block and each `@@ ... @@` hunk. Pure and lossless: re-joining
 * every hunk's header + lines reproduces the hunk's original text exactly, which is
 * what lets `buildPatch` construct a valid sub-patch from a chosen subset.
 *
 * One file only, and it now says so (GIT-10): handed a patch of several files, or a
 * merge's combined diff, it returns `unreadable` and no hunks rather than reading the
 * next file's header as changed lines or a `@@@` header's two columns as content. Use
 * `parseFileDiffs` for a patch that may hold more than one file.
 */
export function parseUnifiedDiff(text: string): ParsedDiff {
  const lines = text.split("\n");
  const headerLines: string[] = [];
  const hunks: DiffHunk[] = [];
  let current: DiffHunk | null = null;
  let unreadable: UnreadableDiff | undefined;
  let files = 0;

  for (const line of lines) {
    // Checked before anything else, and whether or not a hunk is open: inside a hunk
    // every line of content carries its own marker first, so a bare `diff --git` at the
    // start of a line is always the next file beginning, never text.
    if (FILE_START.test(line)) {
      files++;
      if (files > 1) {
        unreadable = "severalFiles";
        break;
      }
      if (COMBINED_FILE_START.test(line)) unreadable = "combined";
      headerLines.push(line);
      continue;
    }
    if (line.startsWith("@@")) {
      if (COMBINED_HUNK_HEADER.test(line)) {
        unreadable = "combined";
        break;
      }
      const range = HUNK_HEADER.exec(line);
      if (!range) {
        unreadable = "hunkHeader";
        break;
      }
      if (current) hunks.push(current);
      current = {
        header: line,
        lines: [],
        additions: 0,
        deletions: 0,
        oldStart: Number(range[1]),
        newStart: Number(range[2]),
      };
      continue;
    }
    if (!current) {
      headerLines.push(line);
      continue;
    }
    current.lines.push(line);
    if (line.startsWith("+") && !line.startsWith("+++")) current.additions++;
    else if (line.startsWith("-") && !line.startsWith("---")) current.deletions++;
  }
  if (unreadable) return { headerLines, hunks: [], unreadable };
  if (current) hunks.push(current);

  return { headerLines, hunks };
}

/** A line that starts one file's diff inside a patch of several. */
const FILE_START = /^diff --(?:git|cc|combined) /;

/** The same line, when the file's diff is a merge's combined one. */
const COMBINED_FILE_START = /^diff --(?:cc|combined) /;

/** `@@ -oldStart[,oldLines] +newStart[,newLines] @@`, optionally followed by a heading. */
const HUNK_HEADER = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/;

/** A combined diff's hunk header: one `-` column per parent, and three `@` either side. */
const COMBINED_HUNK_HEADER = /^@@@+ /;

/**
 * Splits a patch into one diff per file (GIT-10).
 *
 * `parseUnifiedDiff` reads one file's diff. A stash or a commit touching several files is
 * several of them end to end, and read as one, every later file's `diff --git`, `index`,
 * `---` and `+++` lines fell inside the hunk before them: shown as context, removed and
 * added lines, counted in the statistics, and numbered on from the previous file.
 *
 * A line of file content never starts a file here: inside a hunk every line carries its
 * space, plus, minus or backslash marker first. Anything before the first file (a commit's
 * own header) stays with the first part; a patch of one file comes back as it was. Joining
 * the parts reproduces the text exactly.
 */
export function splitFileDiffs(text: string): string[] {
  const parts: string[] = [];
  let start = 0;
  let seen = false;
  let at = 0;
  while (at <= text.length) {
    const end = text.indexOf("\n", at);
    const line = text.slice(at, end === -1 ? text.length : end);
    if (FILE_START.test(line)) {
      if (seen) {
        parts.push(text.slice(start, at));
        start = at;
      }
      seen = true;
    }
    if (end === -1) break;
    at = end + 1;
  }
  parts.push(text.slice(start));
  return parts;
}

/** One file's diff out of a patch, with the path it describes. */
export interface FileDiff extends ParsedDiff {
  /**
   * The file the diff is about: its name on the new side, or the name it had on the old
   * side when there is no new side (a deletion). Empty only for text that holds no file
   * header at all, such as the plain-content view of an untracked file.
   */
  path: string;
  /** The name the file had before: the same as `path`, except for a rename, a copy, or "" for a new file. */
  oldPath: string;
  /** This file's own slice of the patch, exactly as it appeared there. */
  text: string;
}

/**
 * Reads a whole patch -- a commit, a stash, anything `git diff` prints -- as one diff per
 * file, each with the path it changes and with its own line numbers (GIT-10).
 *
 * This is what a view should use. `parseUnifiedDiff` answers for one file and refuses
 * anything else, which is right for staging a hunk of a single file's diff but useless for
 * "View Stash…", where the patch covers everything the stash touched.
 */
export function parseFileDiffs(text: string): FileDiff[] {
  return splitFileDiffs(text).map((part) => {
    const parsed = parseUnifiedDiff(part);
    return { ...parsed, ...diffPaths(parsed.headerLines), text: part };
  });
}

/**
 * The paths a file's diff is about, taken from its header block.
 *
 * `--- a/old` and `+++ b/new` are the reliable pair and are preferred, but a change with
 * no content -- a mode change, a binary file, a pure rename -- has no such lines, so the
 * `rename from`/`rename to` pair and then the `diff --git a/old b/new` line stand in. That
 * last line cannot be split with certainty when a name itself contains a space followed by
 * another prefix, which is exactly when the ---/+++ lines preferred here are present; a
 * name Git had to quote is left quoted, as Git spelt it, since nothing resolves these paths
 * against the disk.
 */
function diffPaths(headerLines: readonly string[]): { path: string; oldPath: string } {
  const named = (marker: string): string | undefined => {
    const line = headerLines.find((candidate) => candidate.startsWith(marker));
    return line === undefined ? undefined : stripPathPrefix(line.slice(marker.length));
  };
  const oldSide = named("--- ") ?? named("rename from ") ?? named("copy from ");
  const newSide = named("+++ ") ?? named("rename to ") ?? named("copy to ");
  if (oldSide !== undefined || newSide !== undefined)
    return { path: newSide || oldSide || "", oldPath: oldSide ?? "" };

  const start = headerLines.find((line) => FILE_START.test(line));
  if (!start) return { path: "", oldPath: "" };
  // `diff --cc <path>` names the file once; `diff --git a/<old> b/<new>` names it twice.
  const rest = start.replace(FILE_START, "");
  const split = PREFIXED_SECOND_PATH.exec(rest);
  if (!PATH_PREFIX.test(rest) || !split) return { path: rest, oldPath: rest };
  const oldPath = stripPathPrefix(rest.slice(0, split.index));
  const newPath = stripPathPrefix(rest.slice(split.index + 1));
  return { path: newPath, oldPath };
}

/**
 * Git's own one-letter diff prefix: `a/` and `b/` by default, `i/`, `w/`, `c/` or `o/` when
 * `diff.mnemonicPrefix` is set. A repository with `diff.noprefix` has none, which is why
 * only a single-letter first component is taken for one -- `src/app.ts` keeps its `src/`.
 */
const PATH_PREFIX = /^[A-Za-z]\//;

/** The start of the second path on a `diff --git <old> <new>` line. */
const PREFIXED_SECOND_PATH = / [A-Za-z]\//;

/**
 * Drops the prefix Git puts on each side of a diff. `/dev/null` is Git's way of saying the
 * side does not exist, and comes back empty.
 */
function stripPathPrefix(name: string): string {
  if (name === "/dev/null") return "";
  return PATH_PREFIX.test(name) ? name.slice(2) : name;
}

/**
 * Rebuilds a valid patch containing only the selected hunks (by index into
 * `parsed.hunks`), keeping every other hunk's header/lines untouched. This mirrors
 * how `git add -p`/`git checkout -p` themselves select hunks: each hunk's own
 * `@@ -a,b +c,d @@` line already describes its position self-sufficiently, and `git
 * apply` locates it via context lines, so omitting other hunks needs no rewriting.
 *
 * A diff that could not be read has no hunks to choose from, and a patch built out of
 * what was left of it would apply something other than what was asked for, so it is
 * refused outright.
 */
export function buildPatch(parsed: ParsedDiff, selected: ReadonlySet<number>): string {
  if (parsed.unreadable) throw new Error(unreadableDiffReason(parsed.unreadable));
  if (selected.size === 0) return "";
  const parts = [...parsed.headerLines];
  parsed.hunks.forEach((hunk, index) => {
    if (!selected.has(index)) return;
    parts.push(hunk.header, ...hunk.lines);
  });
  // `parseUnifiedDiff` kept the trailing "" element `split("\n")` leaves for a
  // string ending in a newline, so `join` alone reconstructs the original text
  // exactly *when the last hunk is selected*. When it isn't, that trailing marker
  // is missing and the patch would end without a newline -- which `git apply`
  // rejects outright as corrupt. Always ensure exactly one trailing newline.
  const body = parts.join("\n");
  return body.endsWith("\n") ? body : `${body}\n`;
}

/**
 * Rebuilds a patch of only the selected hunks out of a patch of any number of files
 * (GIT-10). Hunks are numbered right through the patch, file after file, which is how the
 * diff view numbers the hunks it offers to stage: index 0 is the first file's first hunk,
 * and the count carries on into the next file. A file whose diff could not be read offers
 * no hunks and so takes up no numbers, on this side and in the view alike.
 *
 * A selection that matches nothing would otherwise build an empty patch, which `git apply`
 * accepts and does nothing with -- a staging click that silently did nothing. Refused.
 */
export function buildFilePatch(files: readonly FileDiff[], selected: ReadonlySet<number>): string {
  if (selected.size === 0) return "";
  const parts: string[] = [];
  let base = 0;
  for (const file of files) {
    const own = new Set<number>();
    file.hunks.forEach((_, index) => {
      if (selected.has(base + index)) own.add(index);
    });
    if (own.size > 0) parts.push(buildPatch(file, own));
    base += file.hunks.length;
  }
  if (parts.length === 0)
    throw new Error("That hunk is no longer part of this diff. Reload it and try again.");
  return parts.join("");
}
