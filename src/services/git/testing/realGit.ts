import { spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import type { TestContext } from "node:test";
import { Repository } from "../repository.ts";

/**
 * The repository identity for a worktree, as `discover_common_dir` computes it natively
 * (GIT-12.1): `--git-common-dir` resolved against the queried directory and then canonicalised.
 *
 * `realpathSync.native` is what makes this a real test of the identity rather than of string
 * equality -- it resolves the drive-letter case and short names that are the whole reason the
 * frontend stopped deriving this from path text. A lookup that fails falls back to the worktree's
 * own root, exactly as the native side does.
 */
function commonDirOf(root: string): string {
  const out = spawnSync("git", ["rev-parse", "--git-common-dir"], {
    cwd: root,
    encoding: "utf8",
    env: gitEnv(),
  });
  if (out.status !== 0) return root;
  const printed = out.stdout.trim();
  if (!printed) return root;
  const absolute = /^([a-zA-Z]:[\\/]|[\\/])/.test(printed) ? printed : join(root, printed);
  try {
    return realpathSync.native(absolute);
  } catch {
    return absolute;
  }
}

/**
 * Test-only harness: a real `Repository` whose `git_exec` runs the real `git` binary in
 * a real temporary repository. Only the Tauri transport is replaced -- every argv is
 * built by production code and executed by Git itself, so what these tests assert is
 * what a user's repository would produce. (The Rust allow-list is covered separately by the
 * tests in `src-tauri/src/git.rs`, and by `argvParity.test.ts`, which holds it to exactly the
 * argv these builders produce.)
 */

interface Invoker {
  invoke: (command: string, args: Record<string, unknown>) => Promise<unknown>;
}

/**
 * REL-5.6: every temporary folder this harness makes, removed when the test ends rather than
 * when it passes.
 *
 * A fixture disposed on a test's last line is disposed only when the test passes, and anything
 * a test made beside the fixture was never disposed at all. Each fixture therefore gets a
 * folder of its own that holds everything, every folder is remembered here, and whatever is
 * left when the process ends is removed then -- so a test that throws before its `finally`,
 * or has none, leaves nothing behind.
 *
 * Set `YAVIN_KEEP_TEST_DIRS` to anything but `0` or the empty string to keep a run's folders
 * for inspection; each kept path is printed.
 */
const made = new Set<string>();
let sweepRegistered = false;

function keeping(): boolean {
  const value = process.env.YAVIN_KEEP_TEST_DIRS;
  return value !== undefined && value !== "" && value !== "0";
}

/** Removes a folder this harness made, unless the run asked for it to be kept. */
function discard(folder: string) {
  made.delete(folder);
  if (keeping()) {
    console.error(`YAVIN_KEEP_TEST_DIRS: keeping ${folder}`);
    return;
  }
  rmSync(folder, { recursive: true, force: true });
}

/** Remembers `folder`, and arranges for whatever is still remembered at exit to be removed. */
function remember(folder: string) {
  made.add(folder);
  if (sweepRegistered) return;
  sweepRegistered = true;
  process.once("exit", () => {
    for (const folder of [...made]) discard(folder);
  });
}

const roots = new Map<string, string>();
/** Open handles per worktree, as the native registry counts them (GIT-1). */
const holds = new Map<string, number>();
let installed = false;

/**
 * The environment every Git process in a test runs with: the machine's global and system
 * configuration are switched off, so a fixture behaves the same on a developer's machine as on
 * a CI runner. Without this a developer's global `user.name`, `core.autocrlf` or
 * `commit.gpgsign` leaked into the fixtures -- the identity test passed only where no global
 * identity existed.
 */
let isolated: NodeJS.ProcessEnv | undefined;
function gitEnv(): NodeJS.ProcessEnv {
  if (!isolated) {
    const home = mkdtempSync(join(tmpdir(), "yavin-git-home-"));
    const empty = join(home, "gitconfig");
    writeFileSync(empty, "");
    remember(home);
    isolated = {
      ...process.env,
      LC_ALL: "C",
      GIT_TERMINAL_PROMPT: "0",
      GIT_CONFIG_NOSYSTEM: "1",
      GIT_CONFIG_GLOBAL: empty,
    };
  }
  return isolated;
}

/**
 * Per-command replacements for tests that need a native command to misbehave (for
 * example `git_watch_repo` rejecting). Cleared with `resetNativeOverrides()`.
 */
const overrides = new Map<string, (args: Record<string, unknown>) => unknown>();
export function overrideNative(
  command: string,
  handler: (args: Record<string, unknown>) => unknown,
) {
  overrides.set(command, handler);
}
export function resetNativeOverrides() {
  overrides.clear();
}
/** Every native command the code under test issued, in order. */
export const nativeCalls: { command: string; args: Record<string, unknown> }[] = [];

function install() {
  if (installed) return;
  installed = true;
  const g = globalThis as unknown as Record<string, unknown>;
  g.isTauri = true;
  g.window = globalThis;
  const internals: Invoker = {
    invoke: async (command, args) => {
      nativeCalls.push({ command, args });
      const override = overrides.get(command);
      if (override) return override(args ?? {});
      const repoId = String(args?.repoId ?? "");
      const cwd = roots.get(repoId);
      switch (command) {
        case "git_open_repo": {
          // Like the Rust command: normalise to the work tree's top level.
          const path = String(args.path);
          const top = spawnSync("git", ["rev-parse", "--show-toplevel"], {
            cwd: path,
            encoding: "utf8",
            env: gitEnv(),
          });
          if (top.status !== 0) throw new Error(`Not a Git repository: ${path}`);
          const root = top.stdout.trim();
          roots.set(root, root);
          // As the Rust command does (GIT-1): opening a worktree that is already open hands
          // back the same handle and holds it too.
          holds.set(root, (holds.get(root) ?? 0) + 1);
          return { repoId: root, root, repositoryId: commonDirOf(root) };
        }
        case "git_repo_state":
          return cwd ? repoStateOf(cwd) : "";
        case "git_probe_worktree": {
          // Mirrors `probe_worktree` in git.rs.
          if (!cwd || !existsSync(cwd)) return "missing";
          const top = spawnSync("git", ["rev-parse", "--show-toplevel"], {
            cwd,
            encoding: "utf8",
            env: gitEnv(),
          });
          return top.status === 0 && top.stdout.trim().toLowerCase() === cwd.toLowerCase()
            ? "ready"
            : "invalid";
        }
        case "git_watch_repo":
        case "git_unwatch_repo":
          return undefined;
        case "git_exec": {
          if (!cwd) throw new Error(`Unknown repository ${repoId}`);
          // The real command fails to spawn when the folder is gone, it does not report a
          // Git exit code.
          if (!existsSync(cwd)) throw new Error(`Cannot run Git: ${cwd} does not exist`);
          const result = spawnSync("git", args.args as string[], {
            cwd,
            input: (args.input as string | undefined) ?? undefined,
            encoding: "utf8",
            env: gitEnv(),
          });
          return {
            stdout: result.stdout ?? "",
            stderr: result.stderr ?? "",
            code: result.status ?? -1,
            truncated: false,
          };
        }
        case "git_cancel_repo":
          return undefined;
        case "git_close_repo": {
          // One hold back, and the entry only with the last of them (GIT-1).
          const left = (holds.get(repoId) ?? 0) - 1;
          if (left > 0) holds.set(repoId, left);
          else {
            holds.delete(repoId);
            roots.delete(repoId);
          }
          return undefined;
        }
        default:
          throw new Error(`realGit harness does not implement ${command}`);
      }
    },
  };
  g.__TAURI_INTERNALS__ = internals;
}

/** Runs `git` directly (for building fixtures and for ground truth). */
/**
 * Mirrors `repo_state` in `git.rs`, in the same way the `git_probe_worktree` arm above mirrors
 * `probe_worktree`: the harness replaces the Tauri transport, so a command Rust answers from the
 * filesystem has to be answered from the filesystem here too.
 *
 * It used to return `""` unconditionally, which quietly made every state look idle. That is fine
 * for a suite that never asks, and wrong for one that does -- `Repository.abort()`, `continue()`
 * and `skip()` all branch on it.
 *
 * **This is a mirror, not the ladder itself.** The order of the checks is pinned by the Rust
 * tests in `git.rs`; what the real-git suites built on this get is the other half -- that real
 * Git leaves the files the ladder reads, in the situations the panel meets them, and that the
 * resolutions the panel offers for each state really work against Git (GIT-12.2).
 */
function repoStateOf(cwd: string): string {
  const gitDir = spawnSync("git", ["rev-parse", "--absolute-git-dir"], {
    cwd,
    encoding: "utf8",
    env: gitEnv(),
  });
  if (gitDir.status !== 0) return "";
  const dir = gitDir.stdout.trim();
  const has = (name: string) => existsSync(join(dir, name));
  if (has("rebase-apply/applying")) return "am";
  if (has("rebase-merge") || has("rebase-apply")) return "rebase";
  if (has("MERGE_HEAD")) return "merge";
  if (has("CHERRY_PICK_HEAD")) return "cherry-pick";
  if (has("REVERT_HEAD")) return "revert";
  if (has("BISECT_LOG")) return "bisect";
  if (sequencerRunning(dir)) return "sequencer";
  return "";
}

/** As `sequencer_running` in `git.rs`: a todo of comments and blanks has no work left. */
function sequencerRunning(gitDir: string): boolean {
  const todo = join(gitDir, "sequencer", "todo");
  if (!existsSync(todo)) return false;
  return readFileSync(todo, "utf8")
    .split(/\r?\n/)
    .some((line) => line.trim() !== "" && !line.trimStart().startsWith("#"));
}

export function git(cwd: string, ...args: string[]): string {
  const result = spawnSync("git", args, { cwd, encoding: "utf8", env: gitEnv() });
  if (result.status !== 0) throw new Error(`git ${args.join(" ")}: ${result.stderr}`);
  return result.stdout;
}

/**
 * Runs `git` with `input` on its standard input, in the same isolated environment `git()`
 * uses. For `fast-import`, which is the only practical way to build a fixture thousands of
 * commits deep: one `git commit` per commit is around fifty milliseconds of process startup
 * on Windows, which is minutes for a history deep enough to page through.
 */
export function gitStdin(cwd: string, input: string, ...args: string[]): string {
  const result = spawnSync("git", args, { cwd, input, encoding: "utf8", env: gitEnv() });
  if (result.status !== 0) throw new Error(`git ${args.join(" ")}: ${result.stderr}`);
  return result.stdout;
}

export interface RealRepoOptions {
  /**
   * `core.autocrlf` for this fixture, written into the fixture's own configuration -- never read
   * from the environment, which `gitEnv` above deliberately empties. `false` keeps a fixture
   * byte for byte deterministic, which is why it stays the default. `true` is what Git for
   * Windows installs, and it changes what `git diff`, `git status`, `restore` and `apply` report
   * for every text file, so the suites that read that output run under both (`forEachAutocrlf`).
   */
  autocrlf?: boolean;
}

export interface RealRepo {
  root: string;
  repository: Repository;
  /** Runs git in the fixture and returns stdout. */
  git: (...args: string[]) => string;
  /** Whether this fixture converts line endings as Git checks a text file out. */
  autocrlf: boolean;
  /** The line ending a text file has in this fixture's working tree. */
  eol: "\n" | "\r\n";
  /**
   * `text` with every line ending turned into the one this fixture's working tree holds, so a
   * suite writes and expects the bytes a developer with this configuration really has rather
   * than the ones that happen to be in the source.
   */
  text: (text: string) => string;
  dispose: () => void;
}

/** A fresh repository on `main` with one identity configured. */
export function realRepo({ autocrlf = false }: RealRepoOptions = {}): RealRepo {
  install();
  // Resolved to its final path, as the native side canonicalises a folder before Git sees it.
  // The temp directory can be spelled with an 8.3 short name (`C:\Users\RUNNER~1\...` on the
  // CI runner), which Git reports back in long form; a fixture that kept the short spelling
  // compared two names for one folder and failed only on machines that have one.
  //
  // The repository sits *inside* the fixture's folder rather than being it, so that a sibling
  // a test makes of it -- `${r.root}-linked`, as the worktree tests do -- is inside the folder
  // too and goes when the fixture does. Those siblings were never disposed: 554 of them had
  // collected in one temporary folder, eight more for every run (REL-5.6).
  const holder = realpathSync.native(mkdtempSync(join(tmpdir(), "yavin-real-")));
  remember(holder);
  const root = join(holder, "repo");
  mkdirSync(root);
  git(root, "init", "-q", "-b", "main");
  git(root, "config", "user.email", "t@example.com");
  git(root, "config", "user.name", "Tester");
  git(root, "config", "core.autocrlf", String(autocrlf));
  const repoId = root;
  const eol = autocrlf ? "\r\n" : "\n";
  roots.set(repoId, root);
  return {
    root,
    repository: new Repository(repoId, root, commonDirOf(root)),
    git: (...args) => git(root, ...args),
    autocrlf,
    eol,
    text: (text) => text.replace(/\r?\n/g, eol),
    dispose: () => {
      roots.delete(repoId);
      holds.delete(repoId);
      discard(holder);
    },
  };
}

/**
 * Declares the same test once per `core.autocrlf` configuration, with the configuration in its
 * name, over a fixture of its own that is removed however the test ends.
 *
 * For the suites whose subject is Git's own output -- conflict markers, status, a diff, what a
 * discard puts back on disk. Running them only with conversion off left the configuration most
 * Windows developers actually have untested, and the point is that the parsers survive either.
 */
export function forEachAutocrlf(
  name: string,
  body: (repo: RealRepo, t: TestContext) => Promise<void>,
): void {
  for (const autocrlf of [false, true])
    test(`${name} (core.autocrlf=${autocrlf})`, async (t) => {
      const repo = realRepo({ autocrlf });
      try {
        await body(repo, t);
      } finally {
        repo.dispose();
      }
    });
}
