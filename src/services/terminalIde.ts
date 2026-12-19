/**
 * The terminal as an IDE subsystem (TERMINAL-06): how the Explorer, the editor, Git and the
 * commands meet the workspace's terminals, without any of them owning another's state.
 *
 * ```text
 * Explorer / editor ──(a resource)──> terminalCwdFor / editorTerminalCwd ──> TerminalUi.openIn
 * focused terminal ──(view.shell, T05A)──> revealableFolder ──> ExplorerStore.reveal
 * terminal output ──(a clicked line)──> findPathLinks -> resolvePathLink ──> the editor's open
 * TerminalService ──(a command finished, T05A)──> watchFinishedCommands ──> Git's refresh
 * ```
 *
 * Everything here is pure: paths go through `resource.ts` (never assembled from strings), and
 * terminal output -- untrusted -- only ever becomes a candidate that must resolve, inside the
 * workspace, before anything is opened, and then only on the user's click.
 */
import { containsPath, dirname, fileUri, fsPath } from "./resource.ts";
import { msysDrivePath, type TerminalShellState } from "./terminalShell.ts";
import type { TerminalService } from "./terminalService.ts";

// --- Explorer and editor -> terminal ------------------------------------------------------------

/**
 * Where a terminal opened "here" starts: a folder is itself, a file is the folder holding it.
 * `null` when the path cannot be read as a resource.
 */
export function terminalCwdFor(target: { path: string; isDir: boolean }): string | null {
  try {
    const uri = fileUri(target.path);
    return fsPath(target.isDir ? uri : dirname(uri));
  } catch {
    return null;
  }
}

/**
 * Where "Open Integrated Terminal Here" starts for the document in the editor: a file on disk
 * is in its folder. An untitled or proposed document has no folder of its own (a proposed
 * file's folder may not exist yet): the workspace root, or the native default without one.
 */
export function editorTerminalCwd(
  document: { source: { kind: string }; path: string | null } | undefined,
  root: string | null,
): string | null {
  if (document?.source.kind === "disk" && document.path)
    return terminalCwdFor({ path: document.path, isDir: false }) ?? root;
  return root;
}

// --- Terminal -> Explorer -----------------------------------------------------------------------

export type RevealFolder = { ok: true; path: string } | { ok: false; reason: string };

/**
 * The folder "Reveal Current Folder in Explorer" shows: the one the shell itself reported
 * (OSC 7), when it is local and inside the workspace. Never the folder the terminal started in
 * -- the shell may have left it, and saying so would be a guess -- and never a remote or
 * unmapped one made local.
 */
export function revealableFolder(
  shell: TerminalShellState,
  folders: readonly string[],
): RevealFolder {
  const reported = shell.reported;
  if (!reported)
    return {
      ok: false,
      reason:
        shell.integration === "active"
          ? "The terminal's shell has not reported its folder yet."
          : "The terminal's shell does not report its folder (shell integration, OSC 7, is not set up in it).",
    };
  if (reported.kind === "remote")
    return {
      ok: false,
      reason: `The terminal's folder is on another machine (${reported.host}), not in this workspace.`,
    };
  if (reported.kind === "unmapped")
    return { ok: false, reason: "The terminal's folder has no Windows path Yavin can show." };
  if (!folders.some((folder) => containsPath(folder, reported.path)))
    return { ok: false, reason: `${reported.path} is outside the workspace.` };
  return { ok: true, path: reported.path };
}

/** Asks the disk whether a folder is there. Injected, so the checks above stay unit-testable. */
export type FolderProbe = (path: string) => Promise<boolean>;

/**
 * `revealableFolder`, and then: is it still there? (TERM-5.3)
 *
 * The shape checks belong in the pure path above, where the state is kept. Existence does not:
 * it is a question about the disk *now*, and the answer goes stale the moment it is given -- a
 * shell reports a folder, the user deletes it in another window, and the state still names it.
 * So it is asked at the point of use, and what the caller gets back is still only as true as
 * the instant it was asked.
 *
 * Without this, revealing a folder that had gone failed inside the Explorer with "could not be
 * shown", which describes the Explorer's trouble rather than the folder's, and "new terminal
 * here" started a shell in a folder that was not there.
 */
export async function revealableFolderOnDisk(
  shell: TerminalShellState,
  folders: readonly string[],
  exists: FolderProbe,
): Promise<RevealFolder> {
  const folder = revealableFolder(shell, folders);
  if (!folder.ok) return folder;
  // A probe that itself fails is not evidence the folder is gone, and saying it is would turn
  // a transient error into a wrong statement about the disk. Reported as what it is.
  let there: boolean;
  try {
    there = await exists(folder.path);
  } catch (error) {
    return { ok: false, reason: `${folder.path} could not be checked: ${String(error)}` };
  }
  return there
    ? folder
    : { ok: false, reason: `${folder.path} is where the terminal's shell is, but it is gone.` };
}

// --- Terminal output -> editor ------------------------------------------------------------------

/** A path-looking piece of one line of terminal output: a candidate, not yet a resource. */
export interface PathLink {
  /** Offsets in the line, `end` exclusive. */
  start: number;
  end: number;
  /** The whole match, `:line:column` included. */
  text: string;
  /** The path as printed. */
  path: string;
  line?: number;
  column?: number;
}

/** Runs of text that may hold a path: broken at whitespace, quotes, brackets and the like. */
const RUN = /[^\s"'`<>|*?()[\]{},;]+/g;
/** `path`, `path:line`, `path:line:column`; the drive's own colon is part of the path. */
const SHAPE = /^((?:[A-Za-z]:[\\/])?[^:]+?)(?::(\d+)(?::(\d+))?)?$/;
/**
 * The last segment has an extension starting with a letter: a bare `src/components` is a
 * folder, or not a path, and `100/200.5` is arithmetic.
 */
const FILE = /(?:^|[\\/])[^\\/]*[^\\/.]\.[A-Za-z][A-Za-z0-9]{0,11}$/;

/**
 * The file paths in one line of output that are unambiguous enough to offer:
 * - absolute (`C:\work\a.ts`, `/home/me/a.ts`), or relative with a separator (`src/a.ts`,
 *   `./a.ts`, `../lib/a.rs`) -- a bare `a.ts` could be anything and is left alone;
 * - naming a file (with an extension);
 * - optionally `:line` or `:line:column` right after, nothing else (`(12,5)`, `line 12` and
 *   other compilers' forms are not read: that is a diagnostics parser, not this);
 * - never a URL (the web-link addon has those) or a UNC path (opening one from output could
 *   reach a remote host).
 */
export function findPathLinks(line: string): PathLink[] {
  const links: PathLink[] = [];
  for (const run of line.matchAll(RUN)) {
    // Sentence punctuation after a path is not part of it.
    const text = run[0].replace(/[.:]+$/, "");
    if (!text || text.includes("://") || /^(\\\\|\/\/)/.test(text)) continue;
    const shape = SHAPE.exec(text);
    if (!shape) continue;
    const [, path, line, column] = shape;
    const absolute = /^[A-Za-z]:[\\/]/.test(path) || path.startsWith("/");
    const relative = /^\.{1,2}[\\/]/.test(path) || /[\\/]/.test(path);
    if (!absolute && !relative) continue;
    if (!FILE.test(path)) continue;
    const start = run.index;
    links.push({
      start,
      end: start + text.length,
      text,
      path,
      ...(line ? { line: Number(line) } : {}),
      ...(column ? { column: Number(column) } : {}),
    });
  }
  return links;
}

/**
 * The workspace file a link names, or `null`: resolved with the resource rules (a relative
 * path against the terminal's folder, MSYS spellings mapped), and only inside one of the
 * workspace's folders. Whether the file exists is for the open to find out.
 */
export function resolvePathLink(
  link: PathLink,
  options: {
    /** The terminal's folder (`terminalFolder`): what a relative path is relative to. */
    base: string | null;
    folders: readonly string[];
    /** The shell writes MSYS paths (Git Bash): `/c/x` is `C:/x`. */
    msys?: boolean;
  },
): { path: string; line?: number; column?: number } | null {
  let printed = link.path;
  if (options.msys && printed.startsWith("/")) {
    const mapped = msysDrivePath(printed);
    if (!mapped) return null;
    printed = mapped;
  }
  const absolute = /^[A-Za-z]:[\\/]/.test(printed) || printed.startsWith("/");
  let path: string;
  try {
    if (absolute) path = fsPath(fileUri(printed));
    else if (options.base) path = fsPath(fileUri(printed, fileUri(options.base)));
    else return null;
  } catch {
    return null;
  }
  if (!options.folders.some((folder) => containsPath(folder, path))) return null;
  if ((link.line !== undefined && link.line < 1) || (link.column !== undefined && link.column < 1))
    return null;
  return {
    path,
    ...(link.line !== undefined ? { line: link.line } : {}),
    ...(link.column !== undefined ? { column: link.column } : {}),
  };
}

// --- Terminal output -> cell ranges (TERM-8.2) --------------------------------------------------

/**
 * One row of a terminal's buffer, as this module needs it.
 *
 * `widths` is one entry per *character* of `text`, giving the cells that character occupies: 2
 * for a wide character (CJK, most emoji), 0 for a combining mark that sits on the one before,
 * 1 otherwise. xterm knows this per cell; the component reads it out and hands it over, so the
 * mapping below is testable without a terminal, a DOM or a font.
 */
export interface TerminalRow {
  text: string;
  widths: readonly number[];
  /** Whether this row is the continuation of the one above rather than a line of its own. */
  isWrapped: boolean;
}

/** A row's text, and where it begins in the joined logical line. */
interface RowSpan {
  row: TerminalRow;
  /** The row's index in the buffer, relative to the first row of the logical line. */
  offset: number;
  /** Where this row's text starts in the joined string. */
  start: number;
}

/** A link's place in the buffer: a half-open range of cells on one row (`end` exclusive). */
export interface CellRange {
  /** Row index relative to the first row of the logical line. */
  row: number;
  /** One-based cell columns, as xterm's link ranges use. */
  startColumn: number;
  endColumn: number;
}

/**
 * The logical line a row belongs to: this row joined with the rows that continue it.
 *
 * A terminal wraps a long line across rows and marks each continuation `isWrapped`. Reading one
 * row and matching against it splits a wrapped path in two, and the tail can look enough like a
 * path to pass the shape test on its own -- `src/components/App.tsx` out of
 * `.../src/components/App.tsx` -- so a click opened a file that does not exist. The join is
 * where that stops being possible.
 *
 * `rows` is the buffer from the start of the logical line onwards. A row that is itself wrapped
 * is not the start of anything, so this answers `null` for it: the provider is asked about every
 * row the pointer touches, and only the first should produce the line's links.
 */
export function logicalLine(
  rows: readonly TerminalRow[],
): { text: string; spans: RowSpan[] } | null {
  const [first] = rows;
  if (!first || first.isWrapped) return null;
  const spans: RowSpan[] = [{ row: first, offset: 0, start: 0 }];
  let text = first.text;
  for (let index = 1; index < rows.length; index += 1) {
    const row = rows[index]!;
    if (!row.isWrapped) break;
    spans.push({ row, offset: index, start: text.length });
    text += row.text;
  }
  return { text, spans };
}

/**
 * Where a match in the joined text sits in the buffer: one range per row it crosses.
 *
 * Two conversions happen here, and the issue is about both. The rows come apart because a match
 * can span them; the columns come apart from the string offsets because a cell is not a
 * character -- a wide character takes two, a combining mark takes none. Using offsets as columns
 * shifted the underline and the click target on any line with CJK text before the path, which is
 * most of them in a non-Latin locale.
 */
export function cellRanges(spans: readonly RowSpan[], start: number, end: number): CellRange[] {
  const ranges: CellRange[] = [];
  for (const span of spans) {
    const rowEnd = span.start + span.row.text.length;
    // Half-open against half-open: a match ending exactly where a row ends does not reach into
    // the next one, and a zero-length overlap is not a range.
    const from = Math.max(start, span.start);
    const to = Math.min(end, rowEnd);
    if (from >= to) continue;
    ranges.push({
      row: span.offset,
      // One-based, as xterm's ranges are: the first cell is column 1.
      startColumn: cellsBefore(span.row.widths, from - span.start) + 1,
      endColumn: cellsBefore(span.row.widths, to - span.start),
    });
  }
  return ranges;
}

/** The cells the first `characters` characters of a row occupy. */
function cellsBefore(widths: readonly number[], characters: number): number {
  let cells = 0;
  for (let index = 0; index < characters; index += 1) cells += widths[index] ?? 1;
  return cells;
}

// --- Terminal -> Git ----------------------------------------------------------------------------

/**
 * Calls `finished` when a command run in one of the service's terminals finishes (OSC 133,
 * T05A): the moment files or the repository may have changed in ways the watcher does not
 * report (Git's own files). Once per change of the service's state, never per output chunk; a
 * shell without integration never calls it, and the watcher still covers the files.
 */
export function watchFinishedCommands(
  service: Pick<TerminalService, "getSnapshot" | "subscribe">,
  finished: () => void,
): () => void {
  const seen = new Map<string, number>();
  const read = () => {
    let any = false;
    const present = new Set<string>();
    for (const session of service.getSnapshot().sessions) {
      present.add(session.sessionId);
      const last = session.shell.last?.id ?? 0;
      const before = seen.get(session.sessionId);
      if (before !== undefined && last > before) any = true;
      seen.set(session.sessionId, last);
    }
    for (const id of [...seen.keys()]) if (!present.has(id)) seen.delete(id);
    return any;
  };
  read();
  return service.subscribe(() => {
    if (read()) finished();
  });
}
