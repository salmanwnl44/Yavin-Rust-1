import {
  cancelRepoOperations,
  closeRepo,
  gitExec,
  openRepo,
  removeStaleLock,
  repoState,
  staleLock,
} from "./backend.ts";
import type { GitOperation, RepoInfo } from "./backend.ts";
import type { ToolOutput } from "../native.ts";
import { describeGitError, gitFailureText } from "./parsers/errors.ts";
import { parseStashList } from "./parsers/stash.ts";
import { buildFilePatch, parseFileDiffs } from "./diffHunks.ts";
import { relativePath } from "../resource.ts";

/**
 * Rust's `git_exec` no longer knows about the workspace tree, so pathspecs have to be
 * relative to the repository root by the time they reach it -- this recovers that from
 * an absolute path built by `parseGitEntries`/the file explorer.
 */
/** Mirrors the boundary's own rule, so a bad hash fails here with a readable message rather
 * than as an opaque validation refusal from Rust. */
const NOTHING_IN_PROGRESS =
  "No merge, rebase, cherry-pick, revert, patch application or bisect is in progress.";

function requireHash(hash: string): string {
  const trimmed = hash.trim();
  if (!/^[0-9a-fA-F]{7,64}$/.test(trimmed))
    throw new Error("A full commit hash is required for this operation.");
  return trimmed;
}

/**
 * Pins one file's patch to the `a/` and `b/` path prefixes `git apply` expects.
 *
 * The patch is `git diff` output, so its headers carry whatever prefixes the user's own
 * configuration asks for: `diff.noprefix` (or `--no-prefix`) writes none at all,
 * `diff.mnemonicPrefix` writes `i/` and `w/`, `diff.srcPrefix`/`diff.dstPrefix` write
 * anything. `git apply` reads none of those settings -- it always removes exactly one
 * leading component -- so with `diff.noprefix` set it cannot tell the file name from the
 * header at all, and every Stage, Unstage and Discard Hunk failed with "This change no
 * longer matches the file" (GIT-7, verified against real Git).
 *
 * Only the three lines that name the file are rewritten; the mode, index and similarity
 * lines are Git's own and are passed through untouched. A rename (whose two names differ)
 * and a name Git had to quote are both left exactly as Git wrote them: there is no prefix
 * to recover from them unambiguously, and with the ordinary `a/` and `b/` they already
 * apply.
 */
function pinPatchPrefixes(patch: string): string {
  const lines = patch.split("\n");
  // Inside a hunk every line of content carries its own ' ', '+' or '-' marker first, so a
  // bare `diff --git` at the start of a line is always a file's header, never file text.
  for (let at = 0; at < lines.length; at++)
    if (lines[at].startsWith(DIFF_GIT)) pinFileHeader(lines, at);
  return lines.join("\n");
}

const DIFF_GIT = "diff --git ";

/** Rewrites one file's `diff --git`, `---` and `+++` lines in place; `at` is its header. */
function pinFileHeader(lines: string[], at: number): void {
  if (lines[at].includes('"')) return;
  // `diff --git <src> <dst>` cannot be split on its space alone -- a path may contain one --
  // but Git writes the same path on both sides (prefixes apart) for everything that is not a
  // rename, so the two names are the same length and the space between them is in the middle.
  const names = lines[at].slice(DIFF_GIT.length);
  const half = (names.length - 1) / 2;
  if (!Number.isInteger(half) || names[half] !== " ") return;
  const src = names.slice(0, half);
  const dst = names.slice(half + 1);
  const withoutPrefix = (name: string) =>
    name.includes("/") ? name.slice(name.indexOf("/") + 1) : undefined;
  // Identical names mean Git wrote no prefix at all; otherwise the two prefixes differ and
  // the path is what is left of either name once its first component is removed.
  const path =
    src === dst ? src : withoutPrefix(src) === withoutPrefix(dst) ? withoutPrefix(src) : undefined;
  if (!path) return;

  lines[at] = `${DIFF_GIT}a/${path} b/${path}`;
  // Only this file's own `---`/`+++` pair, which sits between its header and its first hunk.
  // "/dev/null" is the side a new or deleted file does not have, and never takes a prefix.
  for (let line = at + 1; line < lines.length; line++) {
    if (lines[line].startsWith("@@") || lines[line].startsWith("diff --")) return;
    if (lines[line].startsWith("--- ") && lines[line] !== "--- /dev/null")
      lines[line] = `--- a/${path}`;
    else if (lines[line].startsWith("+++ ") && lines[line] !== "+++ /dev/null")
      lines[line] = `+++ b/${path}`;
  }
}

function relativeToRoot(root: string, absolutePath: string): string {
  const relative = relativePath(root, absolutePath);
  if (relative === undefined) throw new Error(`Path is outside the repository: ${absolutePath}`);
  return relative;
}

/**
 * One open repository. Every method builds a Git argv and runs it through the
 * generic, guarded `git_exec` native command -- all sequencing, pre-checks and error
 * interpretation live here, not in Rust.
 */
/**
 * How much of an untracked folder `status` should list (GIT-8.3).
 *
 * `all` names every file inside one, which is what the panel needs when the user expands it --
 * and what approaches the output cap on a repository with a large un-ignored tree. `normal`
 * names the folder once. Both forms are read by the same parser, which has a real-git test.
 */
export type StatusOptions = { untracked?: "all" | "normal" };

const untrackedFlag = (untracked: "all" | "normal") => (untracked === "all" ? "-uall" : "-unormal");

export class Repository {
  readonly repoId: string;
  readonly root: string;
  /** The repository this worktree belongs to -- see `RepoInfo.repositoryId` (GIT-12.1). */
  readonly repositoryId: string;

  // Not a parameter-property shorthand: Node's `--experimental-strip-types` test
  // runner (see package.json's "test" script) only erases type annotations, it does
  // not transform `constructor(private x: T)` into a field assignment.
  constructor(repoId: string, root: string, repositoryId: string = root) {
    this.repoId = repoId;
    this.root = root;
    // Defaulting to this worktree's own root means "its own repository", which is exactly what
    // the native side falls back to when the common-dir lookup fails. It is never a *guess* at
    // an identity derived from path text.
    this.repositoryId = repositoryId;
  }

  static async open(path: string): Promise<Repository> {
    const info: RepoInfo = await openRepo(path).catch((error) => {
      throw new Error(describeGitError(error));
    });
    return new Repository(info.repoId, info.root, info.repositoryId);
  }

  close(): Promise<void> {
    return closeRepo(this.repoId);
  }

  /** Stops whatever Git operation is currently running or lock-queued for this
   * worktree -- one still-spawned `git` process is actually killed, not merely
   * ignored; one still-queued operation never acquires its lock or spawns at all. */
  cancel(): Promise<void> {
    return cancelRepoOperations(this.repoId);
  }

  /**
   * Whether this worktree has a leftover `index.lock`, and whether it is old enough -- with
   * nothing of Yavin's running -- to offer removing it (GIT-03). Reports only.
   */
  staleLock(): ReturnType<typeof staleLock> {
    return staleLock(this.repoId);
  }

  /** Removes a leftover `index.lock`; the native side checks again that it is one. */
  removeStaleLock(): Promise<string> {
    return removeStaleLock(this.repoId);
  }

  private async run(args: string[]): Promise<string> {
    return (await this.execute(args)).stdout;
  }

  /** `run`, keeping the whole result for the one caller that needs more than the text. */
  private async execute(args: string[]): Promise<ToolOutput> {
    let output;
    try {
      output = await gitExec(this.repoId, args, crypto.randomUUID());
    } catch (error) {
      throw new Error(describeGitError(error));
    }
    if (output.code !== 0) throw new Error(describeGitError(gitFailureText(output)));
    return output;
  }

  /**
   * A probe whose *exit code* is the answer -- "does HEAD exist", "does HEAD~1 exist".
   *
   * Deliberately does NOT swallow a failure to run Git at all. It used to, and the two
   * outcomes are not interchangeable: `unstage` reads this as "the repository has no
   * commits yet" and falls back to `git rm --cached`, which in a repository that *does*
   * have commits does not just unstage the file, it untracks it. So a cancelled call, a
   * lock contention, or any transient IPC rejection during the probe silently turned a
   * routine unstage into an untrack. Letting the rejection through means the caller
   * reports a real error instead of quietly taking the destructive branch.
   */
  private async ok(args: string[]): Promise<boolean> {
    const output = await gitExec(this.repoId, args, crypto.randomUUID());
    return output.code === 0;
  }

  private async runWithInput(args: string[], input: string): Promise<string> {
    let output;
    try {
      output = await gitExec(this.repoId, args, crypto.randomUUID(), input);
    } catch (error) {
      throw new Error(describeGitError(error));
    }
    if (output.code !== 0) throw new Error(describeGitError(gitFailureText(output)));
    return output.stdout;
  }

  status({ untracked = "all" }: StatusOptions = {}): Promise<string> {
    return this.run(["status", "--porcelain=v1", "-z", untrackedFlag(untracked), "--", "."]);
  }

  /**
   * `status()`, with whether Git's own bytes were valid text (GIT-12.3).
   *
   * Separate from `status()` rather than a change to it, and separate from `run`, because only
   * this one call needs the answer: every other caller wants the text and nothing else, and
   * widening `run`'s return would make all of them handle a field they have no use for.
   *
   * `notUtf8` means a path in this output has had bytes replaced by U+FFFD, so the name shown
   * for it is not the name on disk and cannot be sent back as a pathspec.
   */
  async statusWithEncoding({ untracked = "all" }: StatusOptions = {}): Promise<{
    text: string;
    notUtf8: boolean;
  }> {
    const output = await this.execute([
      "status",
      "--porcelain=v1",
      "-z",
      untrackedFlag(untracked),
      "--",
      ".",
    ]);
    return { text: output.stdout, notUtf8: output.stdout_not_utf8 === true };
  }

  branchInfo(): Promise<string> {
    return this.run(["status", "--porcelain=v2", "--branch", "--untracked-files=no", "--", "."]);
  }

  /** Whether this repository's history has been truncated by a shallow clone --
   * so a full page load-more reaching the end doesn't get silently presented as
   * "this is really the first commit" when it's actually the shallow boundary. */
  async isShallow(): Promise<boolean> {
    const output = await this.run(["rev-parse", "--is-shallow-repository"]);
    return output.trim() === "true";
  }

  /**
   * Raw `git worktree list --porcelain` output; see `parsers/worktree.ts` for parsing.
   * Asks for `-z` (Git 2.36+) so a path or lock reason containing a newline survives;
   * an older Git rejects the flag, and the plain form is used instead.
   */
  async listWorktrees(): Promise<string> {
    try {
      return await this.run(["worktree", "list", "--porcelain", "-z"]);
    } catch {
      return this.run(["worktree", "list", "--porcelain"]);
    }
  }

  /**
   * Every branch this repository has: local heads and remote-tracking refs, in one process.
   *
   * `%(refname)` rather than the short form because the short form cannot tell a local
   * branch literally named `origin/main` from the remote-tracking ref of the same name --
   * and because one `for-each-ref` is one Git process, where asking twice doubled what the
   * five-second poll costs for every open worktree.
   */
  async refs(): Promise<{ local: string[]; remote: string[] }> {
    const out = await this.run([
      "for-each-ref",
      "--format=%(refname)",
      "refs/heads/",
      "refs/remotes/",
    ]);
    const local: string[] = [];
    const remote: string[] = [];
    for (const line of out.split(/\r?\n/)) {
      if (line.startsWith("refs/heads/")) local.push(line.slice("refs/heads/".length));
      else if (line.startsWith("refs/remotes/")) {
        const name = line.slice("refs/remotes/".length);
        // `origin/HEAD` is a pointer at the remote's default branch, not a branch anyone
        // means to pick: listing it would show the same history twice under two names.
        if (!name.endsWith("/HEAD")) remote.push(name);
      }
    }
    return { local, remote };
  }

  async remotes(): Promise<string[]> {
    const out = await this.run(["remote"]);
    return out.trim().split("\n").filter(Boolean);
  }

  addRemote(name: string, url: string): Promise<string> {
    return this.run(["remote", "add", name, url]);
  }
  removeRemote(name: string): Promise<string> {
    return this.run(["remote", "remove", name]);
  }
  /** The commit hover card's "Open on GitHub"/etc reads this to turn a remote name into a
   * web link (`remoteUrl.ts`'s `remoteUrlToWeb`). */
  async remoteUrl(name: string): Promise<string> {
    const out = await this.run(["remote", "get-url", name]);
    return out.trim();
  }

  state(): Promise<GitOperation> {
    return repoState(this.repoId).catch((error) => {
      throw new Error(describeGitError(error));
    });
  }

  indexContent(absolutePath: string): Promise<string> {
    // --filters applies checkout conversions (line endings, LFS smudge) like `git restore`.
    return this.run(["cat-file", "--filters", `:${relativeToRoot(this.root, absolutePath)}`]);
  }

  /**
   * Discard: the named files go back to what the index holds, byte for byte, and staged
   * changes are left alone (GIT-04).
   *
   * Git does this, rather than the editor writing text it read back through a decode. A file
   * committed in an encoding that is not UTF-8 lost its bytes to that decode -- every byte
   * that is not valid UTF-8 reached the disk as a replacement character -- and a file too
   * large for the text reader, or holding a NUL, could not be discarded at all. What makes it
   * undoable is a copy of the working-tree bytes, taken natively before this runs.
   *
   * The files are always named: the allow-list refuses the whole-tree form, which would
   * discard every unstaged change in the repository.
   */
  async discardWorktree(absolutePaths: readonly string[]): Promise<string> {
    const paths = absolutePaths.map((path) => relativeToRoot(this.root, path));
    if (!paths.length) throw new Error("Nothing to discard.");
    return this.run(["restore", "--worktree", "--", ...paths]);
  }

  /**
   * One side of a conflicted file, for "Accept Ours"/"Accept Theirs": stage 2 is the current
   * branch's version, stage 3 is the incoming one.
   *
   * Reading the blob and letting the caller write it through the app's own apply path is
   * deliberate. `git restore --ours/--theirs` would do this in one step, but on a path with
   * no merge stages Git silently restores from the index and exits 0 instead of refusing --
   * an unrecoverable working-tree discard, which is exactly what the allow-list refuses the
   * bare `restore -- <path>` shape for. Going through `apply` also makes the result undoable,
   * like every other change this panel writes.
   */
  conflictSide(absolutePath: string, side: "ours" | "theirs"): Promise<string> {
    const stage = side === "ours" ? 2 : 3;
    return this.run([
      "cat-file",
      "--filters",
      `:${stage}:${relativeToRoot(this.root, absolutePath)}`,
    ]);
  }

  /**
   * The common-ancestor (stage 1, "base") content of a conflicted file, for the three-way view
   * (WS10). Like {@link conflictSide}, it reads the index stage through `cat-file`; a conflict
   * without a base stage (e.g. both-added) has none, so this rejects and the caller shows the base
   * side as unavailable.
   */
  conflictBase(absolutePath: string): Promise<string> {
    return this.run(["cat-file", "--filters", `:1:${relativeToRoot(this.root, absolutePath)}`]);
  }

  /**
   * The unmerged index stages present for a path (WS10): the stage numbers (1 = base, 2 = ours,
   * 3 = theirs) Git still holds. Used to **verify** a resolution — an empty result means the path
   * is no longer conflicted in the index. Reads `git ls-files -u -z`, which prints one
   * `<mode> <sha> <stage>\t<path>` record per stage.
   */
  async unmergedStages(absolutePath: string): Promise<number[]> {
    const out = await this.run([
      "ls-files",
      "-u",
      "-z",
      "--",
      relativeToRoot(this.root, absolutePath),
    ]);
    const stages = new Set<number>();
    for (const record of out.split("\0")) {
      const match = /^\d+ [0-9a-f]+ ([123])\t/.exec(record);
      if (match) stages.add(Number(match[1]));
    }
    return [...stages].sort();
  }

  /**
   * `git blame --porcelain` for one file (WS9), for inline line annotations. Porcelain is the
   * stable machine format; the native allow-list pins this to a single repo-relative path (no
   * revision/range), so it only ever reads this file's working-tree history — a confined read.
   */
  blame(absolutePath: string): Promise<string> {
    return this.run(["blame", "--porcelain", "--", relativeToRoot(this.root, absolutePath)]);
  }

  /**
   * One file's unified diff, working tree or index.
   *
   * `-U3` is Git's own default and is pinned here rather than read from the repository
   * (GIT-15.2). A patch Yavin builds is internal plumbing between its own diff view and its own
   * `git apply`; the user's `diff.context` is a preference about *reading* diffs, and the two
   * should not be the same knob. With `diff.context = 0` set, `buildFilePatch` produced a
   * zero-context patch, which `git apply` refuses unless told `--unidiff-zero` -- so staging a
   * hunk failed, in a repository that had done nothing wrong.
   */
  diff(absolutePath: string, staged: boolean, oldAbsolutePath?: string): Promise<string> {
    const args = ["diff", "-U3", "--no-ext-diff", "--no-textconv", "--no-color", "-M"];
    if (staged) args.push("--cached");
    args.push("--", relativeToRoot(this.root, absolutePath));
    if (oldAbsolutePath) args.push(relativeToRoot(this.root, oldAbsolutePath));
    return this.run(args);
  }

  private async applyPatch(
    patch: string,
    options: { cached: boolean; reverse: boolean },
  ): Promise<string> {
    if (!patch) return "";
    const args = ["apply"];
    if (options.cached) args.push("--cached");
    if (options.reverse) args.push("-R");
    return this.runWithInput(args, pinPatchPrefixes(patch));
  }

  /**
   * The blob ids Git holds for a path, in the index and in the working tree (GIT-12.4).
   *
   * These name the exact bytes a hunk action would apply against, which is what tells a stale
   * diff from a current one. `git apply`'s own context matching catches a different class -- the
   * content moved -- and cannot catch this one, where the content is byte-identical to what the
   * patch expects but the diff on screen is not the current diff.
   *
   * Blob ids rather than a timestamp or a hash computed here: Git already names these bytes, and
   * asking it is two cheap reads. `hash-object` without `-w` writes nothing.
   *
   * An absent side is the empty string: a path that is untracked has no index entry, and one that
   * has been deleted from the working tree has nothing to hash. Both are real states a diff can
   * be stale *into*, so they compare as values rather than throwing.
   */
  async blobIds(absolutePath: string): Promise<{ index: string; worktree: string }> {
    const relative = relativeToRoot(this.root, absolutePath);
    const [staged, working] = await Promise.all([
      this.run(["ls-files", "-s", "--", relative]).catch(() => ""),
      this.run(["hash-object", "--", relative]).catch(() => ""),
    ]);
    // `<mode> <blob> <stage>\t<path>`; stage 0 is the ordinary, non-conflicted entry.
    const match = /^\d+ ([0-9a-f]+) 0\t/.exec(staged.trim());
    return { index: match ? match[1] : "", worktree: working.trim() };
  }

  /**
   * Refuses a hunk action whose diff is no longer the current one (GIT-12.4).
   *
   * Only the sides the action reads are compared, because only those can make it wrong:
   * staging and discarding read the working tree (and write or read the index), while unstaging
   * reads the index alone. Comparing a side an action never touches would refuse work that is
   * perfectly safe -- editing a file does not invalidate unstaging something already staged.
   */
  private async refuseIfStale(
    absolutePath: string,
    expected: { index: string; worktree: string },
    sides: readonly ("index" | "worktree")[],
  ): Promise<void> {
    const actual = await this.blobIds(absolutePath);
    if (sides.every((side) => actual[side] === expected[side])) return;
    throw new Error(
      "This change is out of date \u2014 the file changed since this diff was shown. Reopen the diff and try again.",
    );
  }

  /**
   * Stages only the given hunks (indexes into `diffText`'s hunks) into the index.
   *
   * Read one file at a time and numbered right through the patch, the same as the diff
   * view numbers the hunks it offers (GIT-10). A diff of one file is the usual case, but
   * when Git decides a rename is too dissimilar to pair up it prints a deletion and an
   * addition instead, and then the hunk clicked is in the file the view thinks it is.
   */
  async stageHunks(
    absolutePath: string,
    diffText: string,
    hunkIndexes: number[],
    expected: { index: string; worktree: string },
  ): Promise<string> {
    const patch = buildFilePatch(parseFileDiffs(diffText), new Set(hunkIndexes));
    // Re-read immediately before applying, not when the diff was produced: the window between
    // the two is exactly where the file can change, and this closes it as far as it can be
    // closed without a lock Git does not offer.
    await this.refuseIfStale(absolutePath, expected, ["index", "worktree"]);
    return this.applyPatch(patch, { cached: true, reverse: false });
  }

  /** Unstages only the given hunks, indexed into an already-*staged* diff. */
  async unstageHunks(
    absolutePath: string,
    stagedDiffText: string,
    hunkIndexes: number[],
    expected: { index: string; worktree: string },
  ): Promise<string> {
    const patch = buildFilePatch(parseFileDiffs(stagedDiffText), new Set(hunkIndexes));
    // The index only: a staged diff is a diff of HEAD against the index, and what is in the
    // working tree has no bearing on whether unstaging part of it is the right act.
    await this.refuseIfStale(absolutePath, expected, ["index"]);
    return this.applyPatch(patch, { cached: true, reverse: true });
  }

  /** Reverts only the given hunks, indexed into an *unstaged* diff, in the working tree. */
  async discardHunks(
    absolutePath: string,
    diffText: string,
    hunkIndexes: number[],
    expected: { index: string; worktree: string },
  ): Promise<string> {
    const patch = buildFilePatch(parseFileDiffs(diffText), new Set(hunkIndexes));
    await this.refuseIfStale(absolutePath, expected, ["index", "worktree"]);
    return this.applyPatch(patch, { cached: false, reverse: true });
  }

  stage(absolutePath: string): Promise<string> {
    return this.run(["add", "--", relativeToRoot(this.root, absolutePath)]);
  }

  /**
   * Mark a conflicted file resolved (WS10): stage the working-tree content with `git add` (which
   * replaces the unmerged stages 1/2/3 with a single stage-0 entry), then **verify** no unmerged
   * stage remains. Throws if the index still holds conflict stages — so a caller never reports a
   * resolution that did not take. The resolved, marker-free content must already have been written
   * through the app's own apply path; this only updates the index.
   */
  async resolveFile(absolutePath: string): Promise<void> {
    await this.stage(absolutePath);
    const remaining = await this.unmergedStages(absolutePath);
    if (remaining.length > 0)
      throw new Error(
        `Still conflicted: the index keeps unmerged ${
          remaining.length === 1 ? "stage" : "stages"
        } ${remaining.join(", ")} for this file. Resolve every region, then try again.`,
      );
  }

  /**
   * Takes a conflicted path out of the index without touching the working tree (GIT-11.3).
   *
   * `git rm --cached`, which replaces the unmerged stages 1/2/3 with no entry at all -- the
   * resolution for a conflict whose answer is "this file is deleted". Then the same verification
   * `resolveFile` does, so a caller never reports a resolution that did not take.
   *
   * `--cached` and never a bare `rm`: the working-tree half of "delete this file" goes through
   * `delete_path`, which sends it to the Recycle Bin, so the delete is one act the user can take
   * back. A bare `git rm` would remove the file with no undo and is not allow-listed.
   */
  async removeFromIndex(absolutePath: string): Promise<void> {
    await this.run(["rm", "--cached", "--", relativeToRoot(this.root, absolutePath)]);
    const remaining = await this.unmergedStages(absolutePath);
    if (remaining.length > 0)
      throw new Error(
        `Still conflicted: the index keeps unmerged ${
          remaining.length === 1 ? "stage" : "stages"
        } ${remaining.join(", ")} for this file.`,
      );
  }

  /**
   * `originalAbsolutePath` is where a staged rename came from. A rename is two index changes --
   * the new path added, the old one deleted -- and unstaging only the new path left the
   * deletion staged, to go into the next commit unseen (GIT-7).
   */
  async unstage(absolutePath: string, originalAbsolutePath?: string): Promise<string> {
    const paths = [relativeToRoot(this.root, absolutePath)];
    if (originalAbsolutePath) paths.push(relativeToRoot(this.root, originalAbsolutePath));
    const hasHead = await this.ok(["rev-parse", "--verify", "HEAD"]);
    return hasHead
      ? this.run(["restore", "--staged", "--", ...paths])
      : this.run(["rm", "--cached", "--", paths[0]]);
  }

  /**
   * `all` stages every tracked modification first (`-a`, matching "Commit All"), `amend`
   * replaces HEAD instead of adding a new commit, `signoff` appends a Signed-off-by trailer.
   * All three are ordinary Git commit modes; none of them can touch history beyond HEAD itself.
   */
  /** Whether the index holds anything to commit, asked of Git now rather than read from a snapshot. */
  async hasStagedChanges(): Promise<boolean> {
    return (await this.run(["diff", "--cached", "--name-only"])).trim() !== "";
  }

  /**
   * `all`: true commits every tracked change; `"if-nothing-staged"` does so only when the
   * index is empty -- decided here, from the index as it is now (GIT-5). A snapshot taken
   * before the user staged something would sweep their other work into the commit.
   *
   * An amend never takes that second meaning: with nothing staged it rewords the last commit
   * and leaves work in progress where it is. `all: true` with `amend` is still honoured.
   */
  async commit(
    message: string,
    options: { all?: boolean | "if-nothing-staged"; amend?: boolean; signoff?: boolean } = {},
  ): Promise<string> {
    if (!message.trim()) throw new Error("Enter a commit message");
    const conflicted = await this.run(["diff", "--name-only", "--diff-filter=U"]);
    if (conflicted.trim()) throw new Error("Resolve and stage conflicts before committing");
    const args = ["commit", "-m", message];
    const all =
      options.all === "if-nothing-staged"
        ? !options.amend && !(await this.hasStagedChanges())
        : options.all;
    if (all) args.push("-a");
    if (options.amend) args.push("--amend");
    if (options.signoff) args.push("-s");
    return this.run(args);
  }

  /**
   * "Undo Last Commit": a soft reset one commit back, so the undone commit's changes land
   * back in the index exactly as they were about to be committed, never discarded. Refuses
   * with a plain explanation instead of running a reset with nothing to land on when the
   * branch has no earlier commit.
   */
  async undoLastCommit(): Promise<string> {
    const hasParent = await this.ok(["rev-parse", "--verify", "HEAD~1"]);
    if (!hasParent) throw new Error("There is no earlier commit on this branch to undo into.");
    return this.run(["reset", "--soft", "HEAD~1"]);
  }

  switchBranch(name: string): Promise<string> {
    return this.run(["switch", "--", name]);
  }

  async createBranch(given: string): Promise<string> {
    // A pasted name often carries a space at either end, which is never part of it.
    const name = given.trim();
    await this.run(["check-ref-format", "--branch", name]);
    return this.run(["switch", "-c", name]);
  }
  /** "Create Branch From…": like `createBranch`, but starting from `startPoint` (an existing
   * branch) instead of HEAD. */
  async createBranchFrom(name: string, startPoint: string): Promise<string> {
    await this.run(["check-ref-format", "--branch", name]);
    return this.run(["switch", "-c", name, startPoint]);
  }

  /**
   * `force` selects Git's own two-tier safety: `-d` refuses an unmerged branch,
   * `-D` overrides that but never overrides Git's separate, unconditional refusal to
   * delete a branch checked out in any worktree (including this one) -- no client-side
   * pre-check is needed or added; Git's own refusal is authoritative (verified).
   */
  deleteBranch(name: string, force: boolean): Promise<string> {
    return this.run(["branch", force ? "-D" : "-d", name]);
  }

  /** Renames `oldName` to `newName` -- a local metadata change; the branch's history and
   * (if it was checked out here) current-branch status are unaffected. */
  async renameBranch(oldName: string, newName: string): Promise<string> {
    await this.run(["check-ref-format", "--branch", newName]);
    return this.run(["branch", "-m", oldName, newName]);
  }

  /**
   * `prune` is off unless it is asked for: pruning deletes this repository's record of every
   * remote branch the remote no longer has, which is "Fetch (Prune)"'s own job and not
   * something plain Fetch should do unasked (GIT-7). It used to default to on, so the Fetch
   * button, the Fetch menu items and Sync-when-even all pruned, and "Fetch (Prune)" named
   * something that happened anyway. `allRemotes` is "Fetch From All Remotes" (`--all`).
   */
  fetch(options: { prune?: boolean; allRemotes?: boolean } = {}): Promise<string> {
    const args = ["fetch"];
    if (options.prune) args.push("--prune");
    if (options.allRemotes) args.push("--all");
    return this.run(args);
  }

  // Reconciling a divergence is always the user's explicit choice, and never
  // stashes their work: --no-autostash overrides any rebase.autoStash config.
  pull(): Promise<string> {
    return this.run(["pull", "--ff-only"]);
  }
  pullRebase(): Promise<string> {
    return this.run(["pull", "--rebase", "--no-autostash"]);
  }
  pullMerge(): Promise<string> {
    return this.run(["pull", "--no-rebase", "--no-autostash", "--no-edit"]);
  }
  /** "Pull from…": an explicit remote and branch, once, instead of the branch's own
   * configured upstream. Still a plain, non-force, fast-forward-or-fail pull. */
  async pullFrom(remote: string, branch: string): Promise<string> {
    await this.knownRemote(remote);
    // Pinned, like every other pull: `pull.rebase` or `pull.ff` in the user's configuration
    // would otherwise make this merge or rebase (GIT-7).
    return this.run(["pull", "--ff-only", "--no-autostash", remote, branch]);
  }
  push(): Promise<string> {
    return this.run(["push"]);
  }
  /** "Push to…": an explicit remote and branch, once, instead of the current branch's
   * configured upstream (if any). Never sets upstream -- that is `publish`'s job. */
  async pushTo(remote: string, branch: string): Promise<string> {
    await this.knownRemote(remote);
    return this.run(["push", remote, branch]);
  }
  /** "Push Tags": every local tag the remote doesn't already have. */
  pushTags(): Promise<string> {
    return this.run(["push", "--tags"]);
  }
  /** "Delete Remote Branch…" / "Delete Remote Tag…": the same `push --delete` for both --
   * Git resolves `name` against whichever of refs/heads or refs/tags it unambiguously is. */
  async deleteRemoteRef(remote: string, name: string): Promise<string> {
    await this.knownRemote(remote);
    return this.run(["push", remote, "--delete", name]);
  }

  private async knownRemote(remote: string): Promise<void> {
    // Only a remote Git itself reports can be a target, so the name can never be read as
    // an option, a URL, or a refspec.
    const remotes = await this.remotes();
    if (!remotes.includes(remote))
      throw new Error("Unknown remote. Add one with git remote add first.");
  }

  async publish(remote: string): Promise<string> {
    await this.knownRemote(remote);
    let head;
    try {
      head = await gitExec(this.repoId, ["symbolic-ref", "--short", "HEAD"], crypto.randomUUID());
    } catch (error) {
      throw new Error(describeGitError(error));
    }
    if (head.code !== 0) throw new Error("Detached HEAD: switch to a branch before publishing.");
    return this.run(["push", "--set-upstream", remote, head.stdout.trim()]);
  }

  /** "Merge…": merges `branch` into the current branch (a normal, non-fast-forward-forced
   * merge commit unless Git fast-forwards on its own). "Rebase Branch…" replays the current
   * branch's commits onto `branch` instead. Both are ordinary Git operations Yavin's existing
   * conflict/abort/continue/skip machinery already handles once one leaves a conflict. */
  mergeBranch(branch: string): Promise<string> {
    return this.run(["merge", branch]);
  }

  /**
   * Applies one commit onto the current branch, or undoes one with a new commit.
   *
   * Both take a full hash, never a revision expression: the IPC boundary refuses anything
   * else, because `a..b` would quietly mean a whole range rather than the single commit the
   * UI offers. Either can stop on a conflict, which the panel's existing in-progress banner
   * already handles -- `cherry-pick` and `revert` were already among the operations it knows
   * how to continue, skip or abort; only *starting* one was missing.
   */
  // `async` so a rejected hash surfaces as a rejected promise like every other failure here,
  // rather than throwing synchronously past a caller's `.catch()`.
  async cherryPick(hash: string): Promise<string> {
    return this.run(["cherry-pick", requireHash(hash)]);
  }

  async revertCommit(hash: string): Promise<string> {
    return this.run(["revert", requireHash(hash)]);
  }
  rebaseOnto(branch: string): Promise<string> {
    return this.run(["rebase", branch]);
  }

  async abort(): Promise<string> {
    return this.abortOrContinue("--abort");
  }
  async continueOperation(): Promise<string> {
    return this.abortOrContinue("--continue");
  }
  /**
   * Advances past the current commit without applying it -- real, Git-supported for
   * rebase/cherry-pick/revert/am (each processes a sequence of commits). Merge has no
   * such sequence, so Git itself has no `merge --skip`; refused here with a specific
   * message rather than letting Git's own generic argument-error text through, since
   * (unlike every other refusal this codebase exposes as-is) that text wouldn't be
   * semantically clear about why. Bisect and a stopped sequencer have no single current
   * commit either, and are refused the same way (GIT-12.2).
   */
  async skip(): Promise<string> {
    const op = await this.state();
    if (!op) throw new Error(NOTHING_IN_PROGRESS);
    if (op === "merge")
      throw new Error("Merge has no commits to skip -- abort or continue instead.");
    if (op === "bisect") throw new Error("A bisect has no commits to skip -- reset it instead.");
    if (op === "sequencer")
      throw new Error(
        "There is no commit being applied to skip -- continue the sequence, or abandon it.",
      );
    if (op === "am") return this.run(["am", "--skip"]);
    return this.run([op, "--skip"]);
  }
  private async abortOrContinue(flag: "--abort" | "--continue"): Promise<string> {
    const op = await this.state();
    if (!op) throw new Error(NOTHING_IN_PROGRESS);
    // Leaving a bisect is `bisect reset`, not a flag: there is no `git bisect --abort`.
    if (op === "bisect") {
      if (flag === "--continue")
        throw new Error(
          "A bisect has no step to continue -- mark the current commit good or bad, or reset it.",
        );
      return this.run(["bisect", "reset"]);
    }
    // The gap between picks of a range: `sequencer/todo` still lists work, but no
    // `CHERRY_PICK_HEAD` says which verb is mid-flight. `cherry-pick` drives it, because abort
    // and continue are the *same* sequencer machinery for both verbs -- measured: `git revert
    // --abort` clears a sequence started by `git cherry-pick`, and Git's own refusal when
    // neither is running names the pair as one state ("no cherry-pick or revert in progress").
    // `--continue` then reads the todo, whose every line carries its own verb, so it resumes a
    // revert sequence as readily as a pick one.
    if (op === "sequencer") return this.run(["cherry-pick", flag]);
    // Spelled out rather than left to `[op, flag]` below: every new state of GIT-12.2 names its
    // subcommand here as a literal, so both the argv-parity check (which reads the types) and the
    // classification check (which reads the text) can see what this method actually runs.
    if (op === "am") return this.run(["am", flag]);
    return this.run([op, flag]);
  }

  /**
   * The commits a graph scope starts from, as commit ids (GIT-9).
   *
   * A page of history is `git log --skip N -n M`, and Git answers that by walking from the
   * scope's tips every time. If a ref moves between two pages -- a fetch lands, a commit is
   * made, a branch is deleted -- the second page is a window into a different walk than the
   * first, so commits are skipped or repeated. Naming the tips as ids pins the walk to the
   * commits the scope had when the first page was asked for, and the ids are also what tells
   * the loader that the history moved and the pages it has are no longer one list.
   *
   * Sorted, so the value does not depend on the order Git happened to list refs in.
   */
  async scopeTips(scope?: "all" | string): Promise<string[]> {
    if (scope && scope !== "all") {
      const tip = (await this.run(["rev-parse", "--verify", scope]).catch(() => "")).trim();
      return tip ? [tip] : [];
    }
    if (!scope) {
      // An unborn branch has no tip, and no history to page through either.
      const head = (await this.run(["rev-parse", "--verify", "HEAD"]).catch(() => "")).trim();
      return head ? [head] : [];
    }
    // Every ref `--all` would walk, and HEAD as well: a detached HEAD is history the user is
    // looking at, and `--all` on its own does not include it.
    const out = await this.run([
      "for-each-ref",
      "--format=%(objectname)",
      "refs/heads/",
      "refs/remotes/",
      "refs/tags/",
    ]);
    const tips = new Set(
      out
        .split(/\r?\n/)
        .map((line) => line.trim())
        .filter(Boolean),
    );
    const head = (await this.run(["rev-parse", "--verify", "HEAD"]).catch(() => "")).trim();
    if (head) tips.add(head);
    return [...tips].sort();
  }

  /**
   * One page of commit-graph history, newest-first, for `graph/incremental.ts`.
   *
   * `tips` are the commit ids the walk starts from, so every page is a window into one
   * history rather than into whatever the refs say at the time (GIT-9). The first page starts
   * from the scope's tips, as `scopeTips` resolved them; every page after it starts from the
   * frontier -- the commits the pages already loaded point at and have not themselves loaded
   * (GIT-9.2). There is deliberately no `--skip`: an offset makes Git re-walk and re-sort
   * everything already shown before it produces a single new row, so page ten cost ten times
   * what page one did, and a ref that moved underneath the offset shifted the window.
   *
   * When `tips` is empty -- there are too many of them to put on a command line, or resolving
   * them failed -- the walk falls back to the symbolic form `scope` describes: `--all` for
   * every ref, a branch name for that branch, and whatever HEAD reaches by default. That is
   * what Yavin did before the ids were resolved at all, so the fallback is the old behaviour
   * rather than a new one.
   */
  graphLog(limit: number, tips: readonly string[] = [], scope?: "all" | string): Promise<string> {
    // `--decorate=full` so `%D` spells out refs/heads vs refs/remotes: the short form cannot
    // tell a local `feature/login` from a remote branch (see `parseRefLabels`).
    const args = ["log", "--topo-order", "--decorate=full", "-n", String(limit)];
    if (tips.length === 0 && scope === "all") args.push("--all");
    args.push(
      "--pretty=format:%H\x1f%h\x1f%P\x1f%an\x1f%ae\x1f%ad\x1f%cr\x1f%s\x1f%D",
      "--date=format:%B %d, %Y at %I:%M %p",
    );
    if (tips.length > 0) args.push(...tips);
    else if (scope && scope !== "all") args.push(scope);
    return this.run(args);
  }

  /** The commit's full message, subject and body together -- `graphLog`'s own `%s` is the
   * subject alone. For the commit detail panel's body text (bullet lists included). */
  commitBody(hash: string): Promise<string> {
    if (!hash.trim()) throw new Error("Commit hash required");
    return this.run(["log", "-n", "1", "--pretty=format:%B", hash]);
  }

  commitDetails(hash: string): Promise<string> {
    if (!hash.trim()) throw new Error("Commit hash required");
    return this.run(["show", "--numstat", "-z", "-M", "--pretty=format:%H\x1f%s", hash]);
  }

  /**
   * The diff a single file underwent in one commit, against that commit's own
   * (first) parent -- the same "what changed here" question `diff()` answers for the
   * working tree/index, asked instead about a historical commit. `path` is already
   * repo-relative, exactly as `parseCommitDetails`'s own `CommitFileChange.path`
   * reports it (no `relativeToRoot` conversion needed, unlike `diff()`'s absolute-path
   * callers). Reuses the identical unified-diff format `diff()` produces -- the
   * output is parsed by the same `parseFileDiffs`/`DiffEditor` pipeline, no new
   * parser is introduced. Merge commits produce Git's own combined-diff format, which
   * this method does not special-case: the parser now refuses it and the view says the
   * merge cannot be shown line by line, instead of reading each parent's marker column
   * as file content (GIT-10).
   */
  commitFileDiff(hash: string, path: string, oldPath?: string): Promise<string> {
    if (!hash.trim()) throw new Error("Commit hash required");
    // A rename needs both sides as pathspecs, or Git sees only the new name and shows
    // the whole file as added.
    const paths = oldPath && oldPath !== path ? [oldPath, path] : [path];
    return this.run([
      "show",
      // The same pinned context as `diff()` (GIT-15.2): both feed `parseFileDiffs` and the same
      // viewer, so the hunks a commit shows and the hunks a working-tree change shows are
      // counted the same way whatever the repository configures.
      "-U3",
      "--no-ext-diff",
      "--no-textconv",
      "--no-color",
      "-M",
      "--pretty=format:",
      hash,
      "--",
      ...paths,
    ]);
  }

  /**
   * `untracked` is "Stash (Include Untracked)" (`-u`); `staged` is "Stash Staged" (`--staged`,
   * only what's already in the index -- everything else stays in the working tree). Plain
   * "Stash" passes neither, matching Git's own plain `stash push` (tracked changes only).
   */
  stash(
    options: { message?: string; untracked?: boolean; staged?: boolean } = {},
  ): Promise<string> {
    const args = ["stash", "push"];
    if (options.staged) args.push("--staged");
    else if (options.untracked) args.push("-u");
    if (options.message?.trim()) args.push("-m", options.message.trim());
    return this.run(args);
  }
  /**
   * `stash@{N}` is a position in the stash list, not a stash: a `git stash` in a terminal or
   * in a sibling worktree puts a new entry at 0 and moves every other one down. The index a
   * caller holds was read when the list was last refreshed, so `expected` -- the message the
   * stash was shown under -- is checked against the list as it is now and the stash's index
   * read again from it. Without that, Drop on the row the user read, confirmed by that row's
   * own message, deleted whichever stash had taken its place (GIT-7).
   *
   * Git offers no way to apply or drop a stash by commit id -- a reflog selector is its only
   * handle on an entry -- so this is a check immediately before the command rather than one
   * indivisible operation: a stash pushed in the moment between the two still slips through.
   */
  private async resolveStash(index: number, expected?: string): Promise<number> {
    if (expected === undefined) return index;
    const entries = parseStashList(await this.stashList());
    if (entries.find((entry) => entry.index === index)?.message === expected) return index;
    const moved = entries.filter((entry) => entry.message === expected);
    if (moved.length === 1) return moved[0].index;
    throw new Error(
      `The stash list has changed since it was shown, and "${expected}" is no longer where it was. Refresh and try again.`,
    );
  }
  async stashPop(index?: number, expected?: string): Promise<string> {
    if (index === undefined) return this.run(["stash", "pop"]);
    return this.run(["stash", "pop", `stash@{${await this.resolveStash(index, expected)}}`]);
  }
  async stashApply(index: number, expected?: string): Promise<string> {
    return this.run(["stash", "apply", `stash@{${await this.resolveStash(index, expected)}}`]);
  }
  async stashDrop(index: number, expected?: string): Promise<string> {
    return this.run(["stash", "drop", `stash@{${await this.resolveStash(index, expected)}}`]);
  }
  /** "Drop All Stashes": clears the entire stash list at once. */
  stashClear(): Promise<string> {
    return this.run(["stash", "clear"]);
  }
  /** "View Stash…": the stash's own unified diff against the commit it was taken from --
   * the same format `diff()`/`commitFileDiff()` already produce, so it reuses their viewer. */
  stashShow(index: number): Promise<string> {
    // EXT-33 E0.1: no external diff or textconv driver (named by .gitattributes), as every patch.
    return this.run([
      "stash",
      "show",
      "--no-ext-diff",
      "--no-textconv",
      "--no-color",
      "-p",
      `stash@{${index}}`,
    ]);
  }
  stashList(): Promise<string> {
    return this.run(["stash", "list"]);
  }

  async tags(): Promise<string[]> {
    const out = await this.run(["tag", "-l"]);
    return out.trim().split("\n").filter(Boolean);
  }

  /**
   * A lightweight tag at HEAD. `check-ref-format --branch` is reused to validate the name --
   * Git has no `--tag` mode for that command, and tag and branch short names follow the same
   * basic ref-component rules (no annotated tags/messages: not something the UI offers yet).
   */
  async createTag(name: string): Promise<string> {
    await this.run(["check-ref-format", "--branch", name]);
    return this.run(["tag", name]);
  }
  deleteTag(name: string): Promise<string> {
    return this.run(["tag", "-d", name]);
  }
}
